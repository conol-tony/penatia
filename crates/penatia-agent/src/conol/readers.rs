use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Serialize, Serializer};

use super::snapshot::{Counts, History, Observation, Reading, State};
use super::{Binding, Config, Role};

const BUDGET: Duration = Duration::from_millis(50);

struct Worker {
    start: Sender<()>,
    results: Receiver<(Instant, Observation)>,
    busy: bool,
}

impl Worker {
    fn spawn(mut read: impl FnMut() -> Observation + Send + 'static) -> Result<Self> {
        let (start, jobs) = mpsc::channel();
        let (done, results) = mpsc::channel();
        thread::Builder::new()
            .name("conol-reader".into())
            .spawn(move || {
                while jobs.recv().is_ok() {
                    let observation = read();
                    if done.send((Instant::now(), observation)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            start,
            results,
            busy: false,
        })
    }

    fn begin(&mut self) -> bool {
        // Never queue a second job. Drop any late result without touching
        // sequence history, even if a reconnect spanned several intervals.
        if self.busy && self.results.try_recv().is_err() {
            return false;
        }
        self.busy = self.start.send(()).is_ok();
        self.busy
    }

    fn finish(&mut self, deadline: Instant) -> Option<Observation> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (completed, observation) = self.results.recv_timeout(remaining).ok()?;
        self.busy = false;
        (completed <= deadline).then_some(observation)
    }
}

struct Slot {
    binding: Binding,
    worker: Worker,
    history: History,
}

pub struct Readers([Option<Slot>; 3]);

impl Readers {
    pub fn load(home: &Path) -> Option<Self> {
        match Config::load(home)
            .and_then(|config| config.map(|map| Self::new(home, map)).transpose())
        {
            Ok(readers) => readers.filter(|r| r.0.iter().any(Option::is_some)),
            Err(e) => {
                eprintln!("Conol telemetry disabled: {e:#}");
                None
            }
        }
    }

    fn new(home: &Path, map: Config) -> Result<Self> {
        let mut slots = [None, None, None];
        for (index, binding) in map.slots.into_iter().enumerate() {
            if let Some(binding) = binding {
                let path = binding.path(home);
                slots[index] = Some(Slot {
                    binding,
                    worker: Worker::spawn(move || Observation::read(&path))?,
                    history: History::default(),
                });
            }
        }
        Ok(Self(slots))
    }

    pub fn sample(&mut self) -> Record {
        self.sample_with_budget(BUDGET)
    }

    fn sample_with_budget(&mut self, budget: Duration) -> Record {
        let deadline = Instant::now() + budget;
        let started = self
            .0
            .each_mut()
            .map(|slot| slot.as_mut().is_some_and(|s| s.worker.begin()));
        let observations: [_; 3] = std::array::from_fn(|i| {
            if started[i] {
                self.0[i].as_mut()?.worker.finish(deadline)
            } else {
                None
            }
        });
        let duplicates = duplicates(&observations);
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let now = Instant::now();
        let mut entries = [None; 3];
        for (i, observation) in observations.into_iter().enumerate() {
            let Some(slot) = &mut self.0[i] else { continue };
            let reading = match observation {
                None => Err(State::Stale),
                Some(_) if duplicates[i] => Err(State::Invalid),
                Some(data) => {
                    slot.history
                        .evaluate(data, slot.binding.profile.as_deref(), wall, now)
                }
            };
            entries[i] = Some(Entry(slot.binding.role, reading));
        }
        Record {
            conol: Report { v: 1, e: entries },
        }
    }
}

pub(super) fn duplicates(observations: &[Option<Observation>; 3]) -> [bool; 3] {
    std::array::from_fn(|i| {
        observations[i].as_ref().is_some_and(|a| {
            observations
                .iter()
                .enumerate()
                .any(|(j, b)| i != j && b.as_ref().is_some_and(|b| a.duplicates(b)))
        })
    })
}

#[derive(Serialize)]
pub struct Record {
    conol: Report,
}

#[derive(Serialize)]
struct Report {
    v: u8,
    e: [Option<Entry>; 3],
}

#[derive(Clone, Copy)]
struct Entry(Role, Reading);

impl Serialize for Entry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.1 {
            Ok(Counts {
                working,
                waiting,
                idle,
            }) => (self.0, "ok", working, waiting, idle).serialize(serializer),
            Err(state) => (self.0, state).serialize(serializer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conol::{
        setup,
        snapshot::tests::{fixture, write},
    };
    use serde_json::{Value, json};

    #[test]
    fn rfc_record_and_worst_case_fit_independently() {
        let record = |e| {
            serde_json::to_string(&Record {
                conol: Report { v: 1, e },
            })
            .unwrap()
        };
        let example = record([
            Some(Entry(
                Role::Prod,
                Ok(Counts {
                    working: [1, 2, 0, 0, 0, 0],
                    waiting: 1,
                    idle: 4,
                }),
            )),
            Some(Entry(Role::Staging, Err(State::Offline))),
            None,
        ]);
        assert_eq!(
            example,
            r#"{"conol":{"v":1,"e":[["prod","ok",[1,2,0,0,0,0],1,4],["staging","offline"],null]}}"#
        );
        assert_eq!(example.len(), 82);
        assert!(penatia_plugin_host_monitor::Report::parse(example.as_bytes()).is_none());
        let max = Ok(Counts {
            working: [9999; 6],
            waiting: 9999,
            idle: 9999,
        });
        let worst =
            record([Role::Default, Role::Staging, Role::Other].map(|role| Some(Entry(role, max))));
        assert_eq!(worst.len(), 198);
        assert!(worst.len() + 66 <= penatia_wire::MAX_LINE);
    }

    #[test]
    fn no_overlap_and_no_late_reply_on_a_later_tick() {
        let (release, wait) = mpsc::channel();
        let mut first = true;
        let mut worker = Worker::spawn(move || {
            if first {
                first = false;
                wait.recv().unwrap();
            }
            Observation::read(Path::new("/"))
        })
        .unwrap();
        assert!(worker.begin());
        assert!(worker.finish(Instant::now()).is_none());
        assert!(!worker.begin());
        release.send(()).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !worker.begin() {
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        assert!(worker.finish(end).is_some());
        assert!(worker.begin());
        assert!(
            worker
                .finish(Instant::now() - Duration::from_secs(1))
                .is_none()
        );
    }

    #[test]
    fn duplicate_workers_rejected_at_setup_and_during_sampling() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let staging = home.join("custom");
        let prod = home.join(".conol/engine");
        let mut data = fixture();
        data["writtenAt"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        write(&prod, data.to_string());
        data["profile"] = json!("staging");
        write(&staging, data.to_string());
        let bind = || {
            setup(
                &home,
                vec![
                    "0:prod:-".into(),
                    format!("2:staging:staging:{}", staging.display()),
                ],
            )
        };
        assert!(bind().is_err());
        assert!(Readers::load(&home).is_none());
        let copy = data.clone();
        data["instance"] = json!("88d726dd-072c-4d95-9e26-5bff9c09624a");
        write(&staging, data.to_string());
        bind().unwrap();
        let mut readers = Readers::load(&home).unwrap();
        let mut sample = || {
            serde_json::to_value(readers.sample_with_budget(Duration::from_secs(5))).unwrap()["conol"]["e"].clone()
        };
        let ok = json!(["prod", "ok", [1, 2, 0, 0, 0, 0], 1, 4]);
        assert_eq!(
            sample(),
            json!([ok, null, ["staging", "ok", [1, 2, 0, 0, 0, 0], 1, 4]])
        );
        write(&staging, copy.to_string());
        assert_eq!(
            sample(),
            json!([["prod", "invalid"], null, ["staging", "invalid"]])
        );
        std::fs::remove_file(staging.join("sessions.json")).unwrap();
        assert_eq!(sample(), json!([ok, null, ["staging", "unknown"]]));
        write(&staging, format!("{data} "));
        assert_eq!(sample(), json!([ok, null, ["staging", "invalid"]]));
    }

    // Receiver-side interpretation of the serialized entries. No combined
    // number belongs on the wire, even for complete coverage.
    fn totals(entries: &Value) -> Option<[u64; 3]> {
        let mut sum = [0; 3];
        for slot in entries.as_array()?.iter().filter(|v| !v.is_null()) {
            match slot[1].as_str()? {
                "offline" => continue,
                "ok" => {
                    for n in slot[2].as_array()? {
                        sum[0] += n.as_u64()?;
                    }
                    sum[1] += slot[3].as_u64()?;
                    sum[2] += slot[4].as_u64()?;
                }
                _ => return None,
            }
        }
        Some(sum)
    }

    #[test]
    fn gaps_keep_healthy_history_but_invalidate_combined_numbers() {
        let slots = |first, state| {
            serde_json::to_value([
                Some(Entry(Role::Prod, first)),
                None,
                Some(Entry(Role::Test, Err(state))),
            ])
            .unwrap()
        };
        let measured = Ok(Counts {
            working: [1, 2, 0, 0, 0, 0],
            waiting: 1,
            idle: 4,
        });
        assert_eq!(totals(&slots(measured, State::Offline)), Some([3, 1, 4]));
        assert_eq!(
            totals(&slots(Err(State::Offline), State::Offline)),
            Some([0; 3])
        );
        for state in [State::Unknown, State::Invalid, State::Stale, State::Missing] {
            let readings = slots(measured, state);
            assert_eq!(totals(&readings), None);
            assert_eq!(readings[0], json!(["prod", "ok", [1, 2, 0, 0, 0, 0], 1, 4]));
            assert_eq!(readings[2].as_array().unwrap().len(), 2);
        }
    }
}

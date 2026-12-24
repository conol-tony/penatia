use std::io::ErrorKind;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::{Uuid, Variant};

use super::files;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Offline,
    Missing,
    Unknown,
    Stale,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Counts {
    pub working: [u16; 6],
    pub waiting: u16,
    pub idle: u16,
}

pub(super) type Reading = Result<Counts, State>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    v: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    profile: Option<String>,
    instance: String,
    seq: NonZeroU64,
    written_at: u64,
    #[serde(rename = "pid")]
    _pid: NonZeroU32,
    running: bool,
    counts: Triples,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Triples {
    claude: [u16; 3],
    codex: [u16; 3],
    cursor: [u16; 3],
    opencode: [u16; 3],
    agy: [u16; 3],
    other: [u16; 3],
}

impl Triples {
    fn totals(self) -> Result<Counts, State> {
        let rows = [
            self.claude,
            self.codex,
            self.cursor,
            self.opencode,
            self.agy,
            self.other,
        ];
        if rows.iter().flatten().any(|&n| n > 9999) {
            return Err(State::Invalid);
        }
        // At most six 9999s per column fit in u16.
        let waiting = rows.iter().map(|row| row[1]).sum();
        let idle = rows.iter().map(|row| row[2]).sum();
        if waiting > 9999 || idle > 9999 {
            return Err(State::Invalid);
        }
        Ok(Counts {
            working: rows.map(|row| row[0]),
            waiting,
            idle,
        })
    }
}

pub(super) struct Observation {
    directory: Option<(u64, u64)>,
    snapshot: Result<(Snapshot, Uuid, Vec<u8>), State>,
}

impl Observation {
    pub fn read(path: &Path) -> Self {
        let mut directory = None;
        let snapshot = (|| {
            let dir = files::directory(path, false).map_err(|e| match e.kind() {
                ErrorKind::NotFound => State::Missing,
                _ => State::Invalid,
            })?;
            files::private(&dir, 0o700).map_err(|_| State::Invalid)?;
            let meta = dir.metadata().map_err(|_| State::Invalid)?;
            directory = Some((meta.dev(), meta.ino()));
            let bytes = files::read(&dir, "sessions.json").map_err(|e| match e.kind() {
                ErrorKind::NotFound => State::Unknown,
                _ => State::Invalid,
            })?;
            // Serde can decode a struct from a positional array. A map with
            // named harnesses is essential to fixing the order on the wire.
            let shape: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| State::Invalid)?;
            if !shape["counts"].is_object() {
                return Err(State::Invalid);
            }
            let data: Snapshot = serde_json::from_slice(&bytes).map_err(|_| State::Invalid)?;
            let id = Uuid::try_parse(&data.instance).map_err(|_| State::Invalid)?;
            if data.instance.len() != 36
                || id.get_version_num() != 4
                || id.get_variant() != Variant::RFC4122
            {
                return Err(State::Invalid);
            }
            Ok((data, id, bytes))
        })();
        Self {
            directory,
            snapshot,
        }
    }

    pub fn duplicates(&self, other: &Self) -> bool {
        self.directory.is_some() && self.directory == other.directory
            || matches!((&self.snapshot, &other.snapshot), (Ok((_, a, _)), Ok((_, b, _))) if a == b)
    }

    pub fn profile_mismatch(&self, profile: Option<&str>) -> bool {
        self.snapshot
            .as_ref()
            .is_ok_and(|(data, _, _)| data.profile.as_deref() != profile)
    }
}

struct Sequence {
    instance: Uuid,
    seq: NonZeroU64,
    bytes: Vec<u8>,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct History(Option<Sequence>);

impl History {
    pub fn evaluate(
        &mut self,
        observation: Observation,
        profile: Option<&str>,
        wall_ms: u128,
        now: Instant,
    ) -> Reading {
        let (data, instance, bytes) = observation.snapshot?;
        let written = u128::from(data.written_at);
        if data.v != 1 || data.profile.as_deref() != profile || written > wall_ms + 2000 {
            return Err(State::Invalid);
        }
        let counts = data.counts.totals()?;
        if !data.running && (counts.working != [0; 6] || counts.waiting != 0 || counts.idle != 0) {
            return Err(State::Invalid);
        }

        let age = wall_ms.saturating_sub(written);
        let expired = if let Some(previous) = &self.0
            && previous.instance == instance
            && data.seq <= previous.seq
        {
            if data.seq < previous.seq || bytes != previous.bytes {
                return Err(State::Invalid);
            }
            now > previous.expires
        } else {
            // A wall-clock rollback cannot extend the life of this sequence.
            let remaining = 30_000u128.saturating_sub(age);
            self.0 = Some(Sequence {
                instance,
                seq: data.seq,
                bytes,
                expires: now + Duration::from_millis(remaining as u64),
            });
            false
        };
        if !data.running {
            Err(State::Offline)
        } else if age > 30_000 || expired {
            Err(State::Stale)
        } else {
            Ok(counts)
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    pub fn fixture() -> Value {
        json!({
            "v":1, "profile":null, "instance":"630395d8-913a-4b1b-a5ae-b1dbeae49bc1",
            "seq":42, "writtenAt":100000, "pid":4242, "running":true,
            "counts":{"claude":[1,1,1],"codex":[2,0,3],"cursor":[0,0,0],
                "opencode":[0,0,0],"agy":[0,0,0],"other":[0,0,0]}
        })
    }

    pub fn write(dir: &Path, data: impl AsRef<[u8]>) -> Observation {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, Permissions::from_mode(0o700)).unwrap();
        let file = dir.join("sessions.json");
        fs::write(&file, data).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        Observation::read(dir)
    }

    #[test]
    fn age_skew_sequence_and_worker_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let start = Instant::now();
        let mut history = History::default();
        let mut read = |bytes: String, ms, elapsed| {
            history.evaluate(
                write(&dir, bytes),
                None,
                ms,
                start + Duration::from_millis(elapsed),
            )
        };
        let mut snapshot = fixture();
        let original = snapshot.to_string();
        assert_eq!(read(original.clone(), 97999, 0), Err(State::Invalid));
        assert_eq!(
            read(original.clone(), 98000, 0),
            Ok(Counts {
                working: [1, 2, 0, 0, 0, 0],
                waiting: 1,
                idle: 4
            })
        );
        assert_eq!(
            read(format!("{original}\n"), 100000, 1),
            Err(State::Invalid)
        );
        assert!(read(original.clone(), 130000, 30000).is_ok());
        assert_eq!(read(original.clone(), 100000, 30001), Err(State::Stale));
        snapshot["seq"] = json!(43);
        assert_eq!(read(snapshot.to_string(), 130001, 30002), Err(State::Stale));
        assert_eq!(read(original, 100000, 30003), Err(State::Invalid));
        snapshot["instance"] = json!("46f59a92-a4b3-4b37-a392-bc5fcc920496");
        snapshot["seq"] = json!(1);
        assert!(read(snapshot.to_string(), 100000, 31000).is_ok());
    }

    #[test]
    fn stop_must_be_empty_and_never_ages_out() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let mut data = fixture();
        data["running"] = json!(false);
        let mut history = History::default();
        let now = Instant::now();
        let mut read = |data: &Value, elapsed| {
            history.evaluate(
                write(&dir, data.to_string()),
                None,
                100000 + u128::from(elapsed) * 1000,
                now + Duration::from_secs(elapsed),
            )
        };
        assert_eq!(read(&data, 0), Err(State::Invalid));
        for triple in data["counts"].as_object_mut().unwrap().values_mut() {
            *triple = json!([0, 0, 0]);
        }
        assert_eq!(read(&data, 0), Err(State::Offline));
        assert_eq!(read(&data, 86400), Err(State::Offline));
        data["seq"] = json!(43);
        data["running"] = json!(true);
        data["writtenAt"] = json!(86500000);
        assert_eq!(
            read(&data, 86400),
            Ok(Counts {
                working: [0; 6],
                waiting: 0,
                idle: 0
            })
        );
    }

    #[test]
    fn rejects_incompatible_identity_shape_and_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let reject = |bytes: String| {
            assert_eq!(
                History::default().evaluate(write(&dir, bytes), None, 100000, Instant::now()),
                Err(State::Invalid)
            )
        };
        for (path, bad) in [
            ("/v", json!(2)),
            ("/seq", json!(0)),
            ("/pid", json!(0)),
            ("/profile", json!("default")),
            ("/instance", json!("bad")),
            ("/instance", json!("630395d8-913a-1b1b-a5ae-b1dbeae49bc1")),
            ("/instance", json!("630395d8-913a-4b1b-05ae-b1dbeae49bc1")),
            ("/counts/other", json!([0, 0])),
            ("/counts/agy", json!([0, 0, -1])),
            ("/counts/claude", json!([1.5, 0, 0])),
            ("/counts/cursor", json!([10000, 0, 0])),
            ("/counts/opencode", json!([0, 9999, 0])),
            ("/counts/other", json!([0, 0, 9996])),
        ] {
            let mut data = fixture();
            *data.pointer_mut(path).unwrap() = bad;
            reject(data.to_string());
        }
        let mut data = fixture();
        data.as_object_mut().unwrap().remove("profile");
        reject(data.to_string());
        let mut data = fixture();
        data["counts"] = json!([
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0]
        ]);
        reject(data.to_string());
        reject(
            fixture()
                .to_string()
                .replace("\"agy\":", "\"agy\":[0,0,0],\"agy\":"),
        );
        reject("{".into());
    }

    #[test]
    fn absent_unsafe_and_oversized_inputs_are_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let dir = home.join("engine");
        let path = dir.join("sessions.json");
        let check = |dir: &Path| {
            History::default().evaluate(Observation::read(dir), None, 100000, Instant::now())
        };
        assert_eq!(check(&dir), Err(State::Missing));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        assert_eq!(check(&dir), Err(State::Unknown));
        let padded = format!("{:4096}", fixture().to_string());
        write(&dir, &padded);
        assert!(check(&dir).is_ok());
        write(&dir, format!("{padded} "));
        assert_eq!(check(&dir), Err(State::Invalid));
        write(&dir, fixture().to_string());
        fs::set_permissions(&dir, Permissions::from_mode(0o750)).unwrap();
        assert_eq!(check(&dir), Err(State::Invalid));
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        assert_eq!(check(&dir), Err(State::Invalid));
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        symlink(&home, home.join("link")).unwrap();
        assert_eq!(check(&home.join("link/engine")), Err(State::Invalid));
        let target = dir.join("real");
        fs::rename(&path, &target).unwrap();
        symlink(target, &path).unwrap();
        assert_eq!(check(&dir), Err(State::Invalid));
        fs::remove_file(&path).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check(&dir), Err(State::Invalid));
    }
}

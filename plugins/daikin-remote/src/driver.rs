//! The actor: a pure state machine from events to outputs.
//!
//! The console is stop-and-wait: one line is outstanding at a time, and the
//! next is written only when the reply to the previous one arrived. A `set`
//! waits for an explicit `OK sent` and a read-back. On SF32 we also check
//! that the frame counter advanced exactly once during this command.
//! (`ac send` also clears the firmware's pending auto-send, so the frame is
//! transmitted once.)
//!
//! Nothing here blocks or loops: a wait is "return, and the host calls back
//! when bytes or a timer arrive" (RFC 0003 §1).

use std::collections::VecDeque;

use crate::model::{self, AC_ENDPOINT, Cap, Val};
use crate::protocol::{LineBuffer, Reply, parse_line};

/// Repeating: poll `ac json`.
pub const POLL_TIMER: u32 = 1;
/// One-shot, re-armed on every write: the board did not answer.
pub const WATCHDOG_TIMER: u32 = 2;

/// Commands waiting behind the one in flight.
const MAX_QUEUED: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// The serial port. Must be granted by the manifest.
    pub port: String,
    pub baud: u32,
    /// Declare the BME280 endpoint (the SF32 board has one, the ESP32 does not).
    pub with_sensor: bool,
    /// SF32 exposes a transmit counter in `ac json`.
    pub verify_sends: bool,
    pub poll_ms: u32,
    pub reply_timeout_ms: u32,
}

impl Settings {
    pub fn is_session(&self) -> bool {
        self.port == "session://device"
    }

    /// From the owner's install settings:
    ///
    /// * `port` — required, e.g. `/dev/ttyACM0`
    /// * `board` — `sf32` (default: 1 000 000 baud, room sensor) or `esp32`
    ///   (115 200 baud, no sensor)
    /// * `baud` — overrides the board's default
    /// * `poll_seconds` — 2..=3600, default 10 (the BME280 samples every 10 s)
    pub fn from_pairs(pairs: &[(String, String)]) -> Result<Self, String> {
        let get = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let port = get("port")
            .filter(|p| !p.is_empty())
            .ok_or("setting `port` is required")?;
        let (default_baud, sf32) = match get("board").unwrap_or("sf32") {
            "sf32" => (1_000_000, true),
            "esp32" => (115_200, false),
            other => {
                return Err(format!(
                    "setting `board` is `{other}`, expected sf32 or esp32"
                ));
            }
        };
        let baud = match get("baud") {
            Some(text) => text
                .parse()
                .map_err(|_| format!("setting `baud` is `{text}`"))?,
            None => default_baud,
        };
        let poll_seconds: u32 = match get("poll_seconds") {
            Some(text) => text
                .parse()
                .ok()
                .filter(|seconds| (2..=3600).contains(seconds))
                .ok_or_else(|| format!("setting `poll_seconds` is `{text}`, expected 2..=3600"))?,
            None => 10,
        };
        Ok(Self {
            port: port.to_owned(),
            baud,
            with_sensor: sf32,
            verify_sends: sf32,
            poll_ms: poll_seconds * 1000,
            // The SF32 can take a whole 3 s ESP-AT fallback poll to see a
            // command, then ~0.5 s of IR and a modem round trip to reply.
            // Never retry a set when its acknowledgement is late.
            reply_timeout_ms: if port == "session://device" {
                7000
            } else {
                3000
            },
        })
    }
}

/// What the driver asks its surroundings to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// Write one console line (newline included) to the serial port.
    Write(String),
    ArmTimer {
        id: u32,
        after_ms: u32,
        repeat: bool,
    },
    CancelTimer(u32),
    Observe {
        endpoint: u16,
        cap: Cap,
        value: Val,
    },
    CommandResult {
        id: u64,
        failure: Option<String>,
    },
    Availability(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SetCommand {
    pub id: u64,
    pub endpoint: u16,
    pub cap: Cap,
    pub value: Val,
    pub ttl_ms: u32,
}

#[derive(Debug)]
enum Step {
    Session(String),
    Baseline,
    Change(String),
    Send,
    ReadBack,
}

impl Step {
    fn line(&self) -> &str {
        match self {
            Self::Baseline | Self::ReadBack => "ac json",
            Self::Change(line) | Self::Session(line) => line,
            Self::Send => "ac send",
        }
    }
}

#[derive(Debug)]
enum Job {
    Poll,
    Set {
        id: u64,
        /// The lines still to be acknowledged; the front one is outstanding.
        steps: VecDeque<Step>,
        before: Option<u32>,
        deadline_ms: u64,
    },
}

#[derive(Debug)]
pub struct Driver {
    settings: Settings,
    buffer: LineBuffer,
    queue: VecDeque<Job>,
    in_flight: Option<Job>,
    available: Option<bool>,
}

impl Driver {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            buffer: LineBuffer::default(),
            queue: VecDeque::new(),
            in_flight: None,
            available: None,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Device sessions wait for reports. Legacy consoles need a poll.
    pub fn start(&mut self, now_ms: u64) -> Vec<Out> {
        if self.settings.is_session() {
            return Vec::new();
        }
        let mut out = vec![Out::ArmTimer {
            id: POLL_TIMER,
            after_ms: self.settings.poll_ms,
            repeat: true,
        }];
        self.queue.push_back(Job::Poll);
        self.pump(now_ms, &mut out);
        out
    }

    pub fn on_timer(&mut self, id: u32, now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        match id {
            POLL_TIMER if !self.settings.is_session() => {
                let polling = matches!(self.in_flight, Some(Job::Poll))
                    || self.queue.iter().any(|job| matches!(job, Job::Poll));
                if !polling {
                    self.queue.push_back(Job::Poll);
                }
            }
            WATCHDOG_TIMER => {
                if let Some(job) = self.in_flight.take() {
                    if let Job::Set { id, .. } = job {
                        let failure = Some("no reply from the board".to_owned());
                        out.push(Out::CommandResult { id, failure });
                    }
                    self.set_available(false, &mut out);
                }
            }
            _ => {}
        }
        self.pump(now_ms, &mut out);
        out
    }

    pub fn on_bytes(&mut self, bytes: &[u8], now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        for line in self.buffer.push(bytes) {
            if self.settings.is_session() {
                self.session_line(&line, &mut out);
                continue;
            }
            // A line already in this batch cannot answer a write we are
            // about to make. Advance at most one step per serial read.
            if let Some(reply) = parse_line(&line)
                && self.on_reply(reply, now_ms, &mut out)
            {
                break;
            }
        }
        self.pump(now_ms, &mut out);
        out
    }

    // An unsolicited snapshot is always telemetry, even while a set is
    // outstanding. Only the matching ID and one new frame complete a set.
    fn session_line(&mut self, line: &str, out: &mut Vec<Out>) {
        if line.starts_with('{') {
            if let Ok(status) = serde_json::from_str(line) {
                self.observe(&status, out);
            }
            return;
        }
        let Some(Job::Set { id, .. }) = self.in_flight.as_ref() else {
            return;
        };
        let id = *id;
        let mut parts = line.splitn(4, ' ');
        let kind = parts.next();
        if parts.next().and_then(|v| v.parse::<u64>().ok()) != Some(id) {
            return;
        }
        let failure = match kind {
            Some("fail") => Some("board could not send the IR frame".to_owned()),
            Some("done") => {
                let Some(before) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
                    return;
                };
                let Some(status) = parts
                    .next()
                    .and_then(|json| serde_json::from_str::<crate::protocol::Status>(json).ok())
                else {
                    return;
                };
                self.observe(&status, out);
                (status.sends != Some(before.wrapping_add(1)))
                    .then(|| "expected one IR send".to_owned())
            }
            _ => return,
        };
        self.in_flight = None;
        out.push(Out::CommandResult { id, failure });
    }

    /// The port went away.
    pub fn on_closed(&mut self) -> Vec<Out> {
        self.buffer = LineBuffer::default();
        let mut out = Vec::new();
        let jobs = self
            .in_flight
            .take()
            .into_iter()
            .chain(self.queue.drain(..));
        for job in jobs {
            if let Job::Set { id, .. } = job {
                let failure = Some("the serial port closed".to_owned());
                out.push(Out::CommandResult { id, failure });
            }
        }
        out.push(Out::CancelTimer(WATCHDOG_TIMER));
        self.set_available(false, &mut out);
        out
    }

    /// A `set` from the core. `Err` rejects it on the spot; `Ok` means it is
    /// queued and a `CommandResult` will follow.
    pub fn on_command(&mut self, command: &SetCommand, now_ms: u64) -> Result<Vec<Out>, String> {
        if command.endpoint != AC_ENDPOINT {
            return Err(format!("endpoint {} takes no commands", command.endpoint));
        }
        if command.ttl_ms == 0 {
            return Err("the command has already expired".to_owned());
        }
        if self.settings.is_session() && self.available != Some(true) {
            return Err("waiting for a device report".to_owned());
        }
        let lines = model::command_lines(command.cap, &command.value)?;
        let queued = self
            .queue
            .iter()
            .filter(|job| matches!(job, Job::Set { .. }))
            .count();
        if queued >= MAX_QUEUED {
            return Err(format!("busy: {queued} commands are already queued"));
        }
        let mut steps = VecDeque::new();
        if self.settings.is_session() {
            steps.push_back(Step::Session(format!(
                "set {} {}",
                command.id,
                lines.join(";")
            )));
        } else {
            if self.settings.verify_sends {
                // A keypad send since the last periodic poll must not count.
                steps.push_back(Step::Baseline);
            }
            steps.extend(lines.into_iter().map(Step::Change));
            steps.extend([Step::Send, Step::ReadBack]);
        }
        self.queue.push_back(Job::Set {
            id: command.id,
            steps,
            before: None,
            deadline_ms: now_ms + u64::from(command.ttl_ms),
        });
        let mut out = Vec::new();
        self.pump(now_ms, &mut out);
        Ok(out)
    }

    fn observe(&mut self, status: &crate::protocol::Status, out: &mut Vec<Out>) {
        self.set_available(true, out);
        let observed = model::observations(status, self.settings.with_sensor);
        out.extend(
            observed
                .into_iter()
                .map(|(endpoint, cap, value)| Out::Observe {
                    endpoint,
                    cap,
                    value,
                }),
        );
    }

    /// Returns true if the outstanding line was answered.
    fn on_reply(&mut self, reply: Reply, now_ms: u64, out: &mut Vec<Out>) -> bool {
        if let Reply::Status(status) = &reply {
            self.observe(status, out);
        } else {
            self.set_available(true, out);
        }
        let Some(Job::Set {
            id,
            steps,
            before,
            deadline_ms,
        }) = self.in_flight.as_mut()
        else {
            if matches!(reply, Reply::Status(_)) {
                return self.in_flight.take().is_some();
            }
            return false;
        };

        let failure = match (&steps[0], reply) {
            (_, Reply::Failed(reason)) => Some(reason),
            (Step::Baseline, Reply::Status(status)) => {
                *before = status.sends;
                if now_ms >= *deadline_ms {
                    Some("expired before it could be sent".to_owned())
                } else if before.is_none() {
                    Some("missing IR send counter before command".to_owned())
                } else {
                    None
                }
            }
            (Step::Change(_), Reply::Ok) | (Step::Send, Reply::Sent) => None,
            (Step::ReadBack, Reply::Status(status)) => match (*before, status.sends) {
                (Some(n), Some(m)) if m != n.wrapping_add(1) => Some(format!(
                    "expected one IR send, counter went from {n} to {m}"
                )),
                (Some(_), None) => Some("missing IR send counter after command".to_owned()),
                _ => None,
            },
            _ => return false,
        };

        steps.pop_front();
        if failure.is_some() || steps.is_empty() {
            out.push(Out::CommandResult { id: *id, failure });
            self.in_flight = None;
        } else {
            self.buffer.before_write();
            out.push(Out::Write(format!("{}\n", steps[0].line())));
            out.push(self.watchdog());
        }
        true
    }

    /// Start the next job if the line is idle.
    fn pump(&mut self, now_ms: u64, out: &mut Vec<Out>) {
        while self.in_flight.is_none() {
            let Some(job) = self.queue.pop_front() else {
                out.push(Out::CancelTimer(WATCHDOG_TIMER));
                return;
            };
            match &job {
                Job::Set {
                    id, deadline_ms, ..
                } if now_ms >= *deadline_ms => {
                    let failure = Some("expired before it could be sent".to_owned());
                    out.push(Out::CommandResult { id: *id, failure });
                    continue;
                }
                Job::Set { steps, .. } => out.push(Out::Write(format!("{}\n", steps[0].line()))),
                Job::Poll => out.push(Out::Write("ac json\n".to_owned())),
            }
            self.buffer.before_write();
            out.push(self.watchdog());
            self.in_flight = Some(job);
        }
    }

    fn watchdog(&self) -> Out {
        Out::ArmTimer {
            id: WATCHDOG_TIMER,
            after_ms: self.settings.reply_timeout_ms,
            repeat: false,
        }
    }

    fn set_available(&mut self, available: bool, out: &mut Vec<Out>) {
        if self.available != Some(available) {
            self.available = Some(available);
            out.push(Out::Availability(available));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{COOLING_SETPOINT, ON_OFF, ROCK_SETTING, SYSTEM_MODE, TEMPERATURE};
    use crate::protocol::tests::SF32_JSON;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Settings::from_pairs(&owned)
    }

    fn driver() -> Driver {
        Driver::new(settings(&[("port", "/dev/ttyACM0")]).unwrap())
    }

    /// A driver that has started and received its first status.
    fn idle_driver() -> Driver {
        let mut driver = driver();
        driver.start(0);
        driver.on_bytes(format!("{SF32_JSON}\r\n").as_bytes(), 10);
        driver
    }

    fn writes(out: &[Out]) -> Vec<&str> {
        out.iter()
            .filter_map(|o| match o {
                Out::Write(line) => Some(line.as_str()),
                _ => None,
            })
            .collect()
    }

    fn results(out: &[Out]) -> Vec<(u64, Option<&str>)> {
        out.iter()
            .filter_map(|o| match o {
                Out::CommandResult { id, failure } => Some((*id, failure.as_deref())),
                _ => None,
            })
            .collect()
    }

    fn set(id: u64, cap: Cap, value: Val) -> SetCommand {
        SetCommand {
            id,
            endpoint: AC_ENDPOINT,
            cap,
            value,
            ttl_ms: 5_000,
        }
    }

    #[test]
    fn settings_pick_the_baud_rate_from_the_board() {
        let sf32 = settings(&[("port", "/dev/ttyACM0")]).unwrap();
        assert_eq!(
            (sf32.baud, sf32.with_sensor, sf32.poll_ms),
            (1_000_000, true, 10_000)
        );
        let esp32 = settings(&[("port", "/dev/ttyUSB0"), ("board", "esp32")]).unwrap();
        assert_eq!((esp32.baud, esp32.with_sensor), (115_200, false));
        let custom = settings(&[("port", "p"), ("baud", "9600"), ("poll_seconds", "30")]).unwrap();
        assert_eq!((custom.baud, custom.poll_ms), (9600, 30_000));

        assert!(settings(&[]).is_err());
        assert!(settings(&[("port", "p"), ("board", "uno")]).is_err());
        assert!(settings(&[("port", "p"), ("poll_seconds", "0")]).is_err());
    }

    #[test]
    fn start_arms_the_poll_timer_and_asks_for_the_state() {
        let out = driver().start(0);
        assert_eq!(
            out[0],
            Out::ArmTimer {
                id: POLL_TIMER,
                after_ms: 10_000,
                repeat: true
            }
        );
        assert_eq!(writes(&out), ["ac json\n"]);
        assert!(out.contains(&Out::ArmTimer {
            id: WATCHDOG_TIMER,
            after_ms: 3000,
            repeat: false
        }));
    }

    #[test]
    fn the_first_status_makes_the_device_available_and_observed() {
        let mut driver = driver();
        driver.start(0);
        // The shell echoes the command and prints a prompt around the reply.
        let console = format!("msh />ac json\r\n{SF32_JSON}\r\nmsh />");
        let out = driver.on_bytes(console.as_bytes(), 10);

        assert_eq!(out[0], Out::Availability(true));
        assert!(out.contains(&Out::Observe {
            endpoint: 1,
            cap: COOLING_SETPOINT,
            value: Val::Num(24.5)
        }));
        assert!(out.contains(&Out::Observe {
            endpoint: 2,
            cap: TEMPERATURE,
            value: Val::Num(24.6)
        }));
        assert_eq!(out.last(), Some(&Out::CancelTimer(WATCHDOG_TIMER)));
        assert!(writes(&out).is_empty(), "idle after the reply");
    }

    fn status(driver: &mut Driver, sends: u32, now: u64) -> Vec<Out> {
        let json = SF32_JSON.replace(r#""sends":12"#, &format!(r#""sends":{sends}"#));
        driver.on_bytes(format!("{json}\n").as_bytes(), now)
    }

    #[test]
    fn device_session_pushes_without_polling_and_correlates_ir_results() {
        let mut d = Driver::new(settings(&[("port", "session://device")]).unwrap());
        assert_eq!(d.settings().reply_timeout_ms, 7000);
        let command = set(9, COOLING_SETPOINT, Val::Num(25.5));
        assert!(d.start(0).is_empty());
        assert!(writes(&d.on_timer(POLL_TIMER, 2)).is_empty());
        assert!(d.on_command(&command, 3).is_err());
        let first = status(&mut d, 12, 4);
        assert!(first.contains(&Out::Availability(true)) && writes(&first).is_empty());
        assert_eq!(
            writes(&d.on_command(&command, 5).unwrap()),
            ["set 9 ac temp 25.5
"]
        );
        assert!(results(&status(&mut d, 13, 6)).is_empty());
        assert!(
            results(&d.on_bytes(
                b"fail 8
", 7
            ))
            .is_empty()
        );
        let done = format!(
            "done 9 11 {SF32_JSON}
"
        );
        assert_eq!(results(&d.on_bytes(done.as_bytes(), 8)), [(9, None)]);
        d.on_command(&command, 9).unwrap();
        let wrong = format!(
            "done 9 12 {SF32_JSON}
"
        );
        assert!(results(&d.on_bytes(wrong.as_bytes(), 10))[0].1.is_some());
        d.on_command(&command, 11).unwrap();
        assert!(results(&d.on_closed())[0].1.is_some());
        assert!(d.start(12).is_empty());
        assert!(writes(&status(&mut d, 13, 13)).is_empty());
    }

    fn begin_set(driver: &mut Driver, command: &SetCommand) -> Vec<Out> {
        let out = driver.on_command(command, 100).unwrap();
        assert_eq!(writes(&out), ["ac json\n"]);
        assert!(results(&out).is_empty());
        status(driver, 12, 100)
    }

    #[test]
    fn a_set_is_change_then_send_then_read_back() {
        let mut driver = idle_driver();

        let out = begin_set(&mut driver, &set(7, COOLING_SETPOINT, Val::Num(23.0)));
        assert_eq!(writes(&out), ["ac temp 23.0\n"]);
        assert!(results(&out).is_empty());

        let out = driver.on_bytes(b"OK | power=on mode=COOL temp=23.0\r\n", 150);
        assert_eq!(
            writes(&out),
            ["ac send\n"],
            "only after the change was acknowledged"
        );
        assert!(
            results(&out).is_empty(),
            "not done until the frame went out"
        );

        let console = b"FRAME 11 DA 27\r\nTX ok: 11 DA 27\r\nOK sent | power=on temp=23.0\r\n";
        let out = driver.on_bytes(console, 700);
        assert!(results(&out).is_empty());
        assert_eq!(writes(&out), ["ac json\n"], "read the state back");
        let out = status(&mut driver, 13, 720);
        assert_eq!(results(&out), [(7, None)]);
    }

    #[test]
    fn a_duplicate_change_ack_cannot_confirm_transmission() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(8, ON_OFF, Val::Bool(true)));
        let out = driver.on_bytes(b"OK | power=on\nOK | power=on\nOK sent | power=on\n", 120);
        assert_eq!(writes(&out), ["ac send\n"]);
        assert!(results(&out).is_empty());
        let out = driver.on_bytes(b"OK | power=on\n", 140);
        assert!(results(&out).is_empty());
        let out = driver.on_timer(WATCHDOG_TIMER, 3_120);
        assert_eq!(results(&out), [(8, Some("no reply from the board"))]);
    }

    #[test]
    fn a_partial_reply_from_before_the_write_cannot_advance_the_script() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(1, ON_OFF, Val::Bool(true)));
        let out = driver.on_bytes(b"OK | power=on\nOK se", 120);
        assert_eq!(writes(&out), ["ac send\n"]);
        let out = driver.on_bytes(b"nt | stale\n", 130);
        assert!(writes(&out).is_empty());
        let out = driver.on_bytes(b"OK sent | power=on\nmsh /", 600);
        assert_eq!(writes(&out), ["ac json\n"]);
        let out = driver.on_bytes(b">", 605);
        assert!(results(&out).is_empty());
        let out = status(&mut driver, 13, 620);
        assert_eq!(results(&out), [(1, None)]);
    }

    #[test]
    fn sf32_requires_exactly_one_send_since_the_fresh_baseline() {
        for after in [12, 13, 14, 15] {
            let mut driver = idle_driver(); // Last periodic poll saw 12.
            driver
                .on_command(&set(1, ON_OFF, Val::Bool(true)), 100)
                .unwrap();
            status(&mut driver, 13, 105); // A keypad send since the poll.
            driver.on_bytes(b"OK | power=on\n", 110);
            let out = driver.on_bytes(b"OK sent | power=on\n", 600);
            assert!(results(&out).is_empty());
            let out = status(&mut driver, after, 620);
            assert_eq!(results(&out).len(), 1);
            assert_eq!(results(&out)[0].1.is_none(), after == 14);
        }
    }

    #[test]
    fn sf32_rejects_a_missing_counter_before_or_after_sending() {
        let no_count = SF32_JSON.replace(r#""sends":12,"#, "") + "\n";
        let mut driver = idle_driver();
        driver
            .on_command(&set(1, ON_OFF, Val::Bool(true)), 100)
            .unwrap();
        let out = driver.on_bytes(no_count.as_bytes(), 105);
        assert_eq!(
            results(&out),
            [(1, Some("missing IR send counter before command"))]
        );
        assert!(writes(&out).is_empty());

        begin_set(&mut driver, &set(2, ON_OFF, Val::Bool(true)));
        driver.on_bytes(b"OK\n", 110);
        driver.on_bytes(b"OK sent\n", 610);
        let out = driver.on_bytes(no_count.as_bytes(), 620);
        assert_eq!(
            results(&out),
            [(2, Some("missing IR send counter after command"))]
        );
    }

    #[test]
    fn esp32_can_send_without_a_counter() {
        let mut driver = Driver::new(settings(&[("port", "p"), ("board", "esp32")]).unwrap());
        let out = driver
            .on_command(&set(1, ON_OFF, Val::Bool(true)), 100)
            .unwrap();
        assert_eq!(writes(&out), ["ac on\n"]);
        let out = driver.on_bytes(b"OK power | power=on\n", 110);
        assert_eq!(writes(&out), ["ac send\n"]);
        let out = driver.on_bytes(b"OK sent | power=on\n", 600);
        assert_eq!(writes(&out), ["ac json\n"]);
        let no_count = SF32_JSON.replace(r#""sends":12,"#, "") + "\n";
        let out = driver.on_bytes(no_count.as_bytes(), 620);
        assert_eq!(results(&out), [(1, None)]);
    }

    #[test]
    fn expired_during_baseline_does_not_change_the_board() {
        let mut driver = idle_driver();
        driver
            .on_command(&set(1, ON_OFF, Val::Bool(true)), 100)
            .unwrap();
        let out = status(&mut driver, 12, 5_100);
        assert_eq!(
            results(&out),
            [(1, Some("expired before it could be sent"))]
        );
        assert!(writes(&out).is_empty());
    }

    #[test]
    fn a_refused_change_fails_the_command_and_sends_nothing() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(8, SYSTEM_MODE, Val::Int(8)));
        let out = driver.on_bytes(b"ERR mode dry|cool|fan\r\n", 120);
        assert_eq!(results(&out), [(8, Some("mode dry|cool|fan"))]);
        assert!(
            writes(&out).is_empty(),
            "no `ac send` after a refused change"
        );
    }

    #[test]
    fn a_frame_sent_without_led_power_is_a_failure() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(9, ON_OFF, Val::Bool(true)));
        driver.on_bytes(b"OK | power=on\r\n", 120);
        let out = driver.on_bytes(b"WARN sent, IR LED power not ok | power=on\r\n", 700);
        assert_eq!(results(&out), [(9, Some("IR LED power not ok"))]);
    }

    #[test]
    fn swing_takes_two_changes_before_the_send() {
        let mut driver = idle_driver();
        let out = begin_set(&mut driver, &set(10, ROCK_SETTING, Val::Int(3)));
        assert_eq!(writes(&out), ["ac swing h on\n"]);
        let out = driver.on_bytes(b"OK | swingH=on\nOK | swingV=on\n", 110);
        assert_eq!(writes(&out), ["ac swing v on\n"]);
        let out = driver.on_bytes(b"OK | swingV=on\n", 120);
        assert_eq!(writes(&out), ["ac send\n"]);
        let out = driver.on_bytes(b"OK sent | swingV=on\n", 600);
        assert!(results(&out).is_empty());
        let out = status(&mut driver, 13, 620);
        assert_eq!(results(&out), [(10, None)]);
    }

    #[test]
    fn commands_queue_behind_each_other() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(1, ON_OFF, Val::Bool(true)));
        let out = driver
            .on_command(&set(2, COOLING_SETPOINT, Val::Num(26.0)), 101)
            .unwrap();
        assert!(writes(&out).is_empty(), "the line is busy");

        driver.on_bytes(b"OK | power=on\n", 110);
        let out = driver.on_bytes(b"OK sent | power=on\n", 600);
        assert!(results(&out).is_empty());
        assert_eq!(writes(&out), ["ac json\n"]);

        let out = status(&mut driver, 13, 620);
        assert_eq!(results(&out), [(1, None)]);
        assert_eq!(
            writes(&out),
            ["ac json\n"],
            "fresh baseline for the second set"
        );
        let out = status(&mut driver, 13, 630);
        assert_eq!(writes(&out), ["ac temp 26.0\n"]);
    }

    #[test]
    fn a_silent_board_fails_the_command_and_goes_unavailable() {
        let mut driver = idle_driver();
        driver
            .on_command(&set(3, ON_OFF, Val::Bool(false)), 100)
            .unwrap();
        let out = driver.on_timer(WATCHDOG_TIMER, 3_100);
        assert_eq!(results(&out), [(3, Some("no reply from the board"))]);
        assert!(out.contains(&Out::Availability(false)));

        // The next poll tries again; an answer brings it back.
        let out = driver.on_timer(POLL_TIMER, 10_000);
        assert_eq!(writes(&out), ["ac json\n"]);
        let out = driver.on_bytes(format!("{SF32_JSON}\n").as_bytes(), 10_020);
        assert_eq!(out[0], Out::Availability(true));
    }

    #[test]
    fn a_command_that_waited_past_its_ttl_is_never_sent() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(1, ON_OFF, Val::Bool(true)));
        let late = SetCommand {
            ttl_ms: 200,
            ..set(2, COOLING_SETPOINT, Val::Num(20.0))
        };
        driver.on_command(&late, 100).unwrap();

        driver.on_bytes(b"OK | power=on\n", 150);
        driver.on_bytes(b"OK sent | power=on\n", 650);
        let out = status(&mut driver, 13, 700);
        assert_eq!(
            results(&out),
            [(1, None), (2, Some("expired before it could be sent"))]
        );
        assert!(writes(&out).is_empty());
    }

    #[test]
    fn bad_commands_are_rejected_on_the_spot() {
        let mut driver = idle_driver();
        assert!(
            driver
                .on_command(&set(1, COOLING_SETPOINT, Val::Num(40.0)), 0)
                .is_err()
        );
        assert!(
            driver
                .on_command(&set(1, TEMPERATURE, Val::Num(20.0)), 0)
                .is_err()
        );
        let sensor = SetCommand {
            endpoint: 2,
            ..set(1, ON_OFF, Val::Bool(true))
        };
        assert!(driver.on_command(&sensor, 0).is_err());
        let expired = SetCommand {
            ttl_ms: 0,
            ..set(1, ON_OFF, Val::Bool(true))
        };
        assert!(driver.on_command(&expired, 0).is_err());
    }

    #[test]
    fn a_stray_acknowledgement_does_not_complete_anything() {
        let mut driver = idle_driver();
        // Someone pressed a key on the board: an unsolicited OK, nothing in flight.
        let out = driver.on_bytes(b"OK | power=off\n", 50);
        assert!(results(&out).is_empty());
        // A poll in flight is not satisfied by an OK either.
        driver.on_timer(POLL_TIMER, 10_000);
        let out = driver.on_bytes(b"OK | power=off\n", 10_010);
        assert!(out.iter().all(|o| !matches!(o, Out::Observe { .. })));
        let out = driver.on_bytes(format!("{SF32_JSON}\n").as_bytes(), 10_020);
        assert!(out.iter().any(|o| matches!(o, Out::Observe { .. })));
    }

    #[test]
    fn a_closed_port_fails_everything_in_flight() {
        let mut driver = idle_driver();
        begin_set(&mut driver, &set(1, ON_OFF, Val::Bool(true)));
        driver
            .on_command(&set(2, ON_OFF, Val::Bool(false)), 100)
            .unwrap();
        let out = driver.on_closed();
        assert_eq!(
            results(&out),
            [
                (1, Some("the serial port closed")),
                (2, Some("the serial port closed"))
            ]
        );
        assert!(out.contains(&Out::Availability(false)));
    }
}

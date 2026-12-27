//! The plugin runner and the real serial backend, without hardware: the
//! daikin-remote component driving a simulated board over a TCP serial bridge
//! (the path a container uses), a pseudo-terminal standing in for a local
//! device, and a plugin that keeps crashing.

mod common;

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use penatia_core::Core;
use penatia_core::events::Event;
use penatia_core::grants::Scope;
use penatia_core::model::{CapabilityId, CapabilityRef, Principal, Privilege, Value};
use penatia_core::state::Availability;
use penatia_plugin_host::PluginRuntime;
use penatia_plugin_host::bridge::{self, CoreSink, unix_now};
use penatia_plugin_host::io::{PortInput, SerialBackend};
use penatia_plugin_host::runner::{self, PluginHandle, RestartPolicy, RunnerConfig, Sink, Status};
use penatia_plugin_host::serial::SystemSerial;
use penatia_plugin_host::types::{DeviceDecl, Effect, Observation};

const OWNER: Principal = Principal::User(1);
const SETPOINT: CapabilityId = CapabilityId::matter(0x0201, 0x0011);
const ROOM_TEMPERATURE: CapabilityId = CapabilityId::matter(0x0402, 0x0000);
const WAIT: Duration = Duration::from_secs(20);

/// A board that speaks the daikin-remote console, RT-Thread prompt and all.
fn simulated_board(stream: TcpStream, lines: &Sender<String>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    let mut temp = 24.5;
    let mut sends = 12;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let command = line.trim().to_owned();
        let _ = lines.send(command.clone());
        let status = format!("power=on mode=COOL temp={temp:.1} fan=AUTO ir=ok");
        let reply = if command == "ac json" {
            format!(
                r#"{{"power":true,"mode":"COOL","temp":{temp:.1},"fan":"AUTO","swingV":true,"swingH":false,"powerful":false,"econo":false,"quiet":false,"sensor":false,"comfort":false,"onTimer":null,"offTimer":null,"clock":null,"day":0,"autosend":true,"sends":{sends},"irPower":"ok","vbatMv":4012,"charger":"charging","tempC":24.6,"rh":55.2,"hPa":1008.3,"envStatus":"ok","envAgeS":3}}"#
            )
        } else if let Some(value) = command.strip_prefix("ac temp ") {
            temp = value.parse().unwrap();
            format!("OK | {status}")
        } else if command == "ac send" {
            sends += 1;
            // The firmware logs around the answer; the plugin must skip it.
            format!(
                "FRAME 11 DA 27 00\r\n[1234] I/irpwr tshell: IR LED power ok\r\nOK sent | {status}"
            )
        } else {
            format!("ERR unknown command: {command}")
        };
        if stream
            .write_all(format!("{reply}\r\nmsh />").as_bytes())
            .is_err()
        {
            return;
        }
    }
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn daikin(endpoint: &str, core: &Arc<Mutex<Core>>) -> PluginHandle {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let built = common::build(&xtask::DAIKIN_REMOTE);
    let component = common::compile(&runtime, &built);
    let mut manifest = built.manifest;
    // The owner's grant: this endpoint and nothing else.
    manifest.permissions.serial = vec![endpoint.to_owned()];
    runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: "daikin".to_owned(),
            manifest,
            settings: vec![("port".to_owned(), endpoint.to_owned())],
            serial: Box::new(|| Box::new(SystemSerial)),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(CoreSink::new(core.clone(), "daikin", true)),
    )
    .unwrap()
}

#[test]
fn daikin_remote_runs_over_a_tcp_serial_bridge() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let (lines_tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            simulated_board(stream, &lines_tx);
        }
    });

    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let finished = core.bus_mut().subscribe(1024);
    let core = Arc::new(Mutex::new(core));
    let handle = daikin(&endpoint, &core);

    // Read-only first: the poll fills in the sensor and the assumed AC state.
    let read = |capability: &CapabilityId, endpoint: u16| {
        let core = core.lock().unwrap();
        let device = core.registry().devices().next()?.id;
        let target = CapabilityRef {
            device,
            endpoint,
            capability: capability.clone(),
        };
        let state = core.read(&OWNER, &target, unix_now()).ok()?;
        Some((target, state.effective()?.clone()))
    };
    let (_, room) = wait_for("the room temperature", || read(&ROOM_TEMPERATURE, 2));
    assert_eq!(room, Value::Float(24.6));
    let (target, setpoint) = wait_for("the set-point", || read(&SETPOINT, 1));
    assert_eq!(setpoint, Value::Float(24.5));
    assert_eq!(lines.recv_timeout(WAIT).unwrap(), "ac json");

    // One set: grant → audit → ticket → plugin → change line, then `ac send`.
    let now = unix_now();
    let ticket = core
        .lock()
        .unwrap()
        .request_set(&OWNER, &target, Value::Float(26.0), now, 10_000)
        .unwrap();
    core.lock()
        .unwrap()
        .begin_delivery(ticket.command, now)
        .unwrap();
    handle.command(bridge::command(&ticket, now));
    let failure = loop {
        match finished
            .recv_timeout(WAIT)
            .expect("the command never finished")
        {
            Event::CommandFinished {
                command, failure, ..
            } if command == ticket.command => {
                break failure;
            }
            _ => {}
        }
    };
    assert_eq!(failure, None);
    assert_eq!(lines.recv_timeout(WAIT).unwrap(), "ac json");
    assert_eq!(lines.recv_timeout(WAIT).unwrap(), "ac temp 26.0");
    assert_eq!(lines.recv_timeout(WAIT).unwrap(), "ac send");
    // …and the read-back that confirms what the remote now holds.
    assert_eq!(lines.recv_timeout(WAIT).unwrap(), "ac json");
    wait_for("the new set-point", || {
        read(&SETPOINT, 1).filter(|(_, value)| *value == Value::Float(26.0))
    });

    handle.shutdown();
    let core = core.lock().unwrap();
    assert_eq!(core.audit().records().len(), 2);
}

#[test]
fn daikin_recovers_from_offline_start_silent_peer_and_eof() {
    // Start before the board is listening. The guest must stay up and
    // declare the same device even when connecting fails.
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let core = Arc::new(Mutex::new(core));
    let handle = daikin(&format!("tcp://{addr}"), &core);
    let id = wait_for("device declaration while offline", || {
        let core = core.lock().unwrap();
        let id = core.registry().devices().next()?.id;
        (core.availability(id) == Availability::Unavailable).then_some(id)
    });
    let listener = TcpListener::bind(addr).unwrap();
    listener.set_nonblocking(true).unwrap();
    let accept = || {
        let stream = wait_for("a fresh TCP connection", || listener.accept().ok()).0;
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream
    };
    let next_poll = || {
        let mut stream = accept();
        let mut buf = [0; 8];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ac json\n");
        stream
    };
    let mut silent = next_poll();
    // Hold the socket open without replying, just like a power loss.
    let mut rebooting = next_poll();
    assert_eq!(silent.read(&mut [0]).unwrap(), 0);
    rebooting.write_all(b"{\"power\":").unwrap();
    drop(rebooting);
    let stream = accept();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || simulated_board(stream, &tx));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), "ac json");
    wait_for("a reading on the original device", || {
        let core = core.lock().unwrap();
        if core.availability(id) != Availability::Available {
            return None;
        }
        let target = CapabilityRef {
            device: id,
            endpoint: 1,
            capability: SETPOINT,
        };
        core.read(&OWNER, &target, unix_now())
            .ok()?
            .effective()
            .cloned()
    });
    handle.shutdown();
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Status>>>);

impl Sink for Recorder {
    fn declared(&mut self, _: &[DeviceDecl]) {}
    fn applied(&mut self, _: &[Effect], _: &[Observation]) {}
    fn command_finished(&mut self, _: u64, _: Option<String>) {}
    fn status(&mut self, status: &Status) {
        self.0.lock().unwrap().push(status.clone());
    }
}

fn fixture(arm: &str, recorder: &Recorder) -> PluginHandle {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let built = common::build(&xtask::TEST_FIXTURE);
    let component = common::compile(&runtime, &built);
    runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: "fixture".to_owned(),
            manifest: built.manifest,
            settings: vec![("arm".to_owned(), arm.to_owned())],
            serial: Box::new(|| Box::new(SystemSerial)),
            kv: runner::memory_kv(),
            restart: RestartPolicy {
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(20),
                max_failures: 3,
                healthy_after: Duration::from_secs(60),
            },
        },
        Box::new(recorder.clone()),
    )
    .unwrap()
}

/// Statuses with the reasons dropped: R(unning), F(ailed), D(isabled), S(topped).
fn shape(recorder: &Recorder) -> String {
    let statuses = recorder.0.lock().unwrap();
    statuses
        .iter()
        .map(|status| match status {
            Status::Running => 'R',
            Status::Failed { .. } => 'F',
            Status::Disabled { .. } => 'D',
            Status::Stopped => 'S',
        })
        .collect()
}

#[test]
fn a_crashing_plugin_restarts_with_backoff_and_is_then_disabled() {
    let recorder = Recorder::default();
    // Timer 5 panics inside the guest, 20 ms after every start.
    let handle = fixture("5", &recorder);
    wait_for("the plugin to be disabled", || {
        shape(&recorder).contains('D').then_some(())
    });
    assert_eq!(shape(&recorder), "RFRFRD");
    let backoffs: Vec<Duration> = recorder
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|status| match status {
            Status::Failed { restart_in, .. } => Some(*restart_in),
            _ => None,
        })
        .collect();
    assert_eq!(
        backoffs,
        [Duration::from_millis(10), Duration::from_millis(20)]
    );
    handle.shutdown();
    assert_eq!(shape(&recorder), "RFRFRDS");
}

#[test]
fn a_plugin_that_never_returns_is_interrupted_and_restarted() {
    let recorder = Recorder::default();
    // Timer 1 spins forever; the epoch deadline has to end the call.
    let handle = fixture("1", &recorder);
    wait_for("the first restart", || {
        shape(&recorder).starts_with("RFR").then_some(())
    });
    let first = recorder.0.lock().unwrap()[1].clone();
    let Status::Failed { reason, .. } = first else {
        panic!("expected a failure: {first:?}")
    };
    assert!(reason.contains("deadline"), "{reason}");
    handle.shutdown();
    assert!(shape(&recorder).ends_with('S'));
}

#[test]
fn a_healthy_plugin_runs_teardown_on_shutdown() {
    let recorder = Recorder::default();
    let handle = fixture("none", &recorder);
    wait_for("the plugin to start", || {
        shape(&recorder).starts_with('R').then_some(())
    });
    handle.shutdown();
    assert_eq!(shape(&recorder), "RS");
}

/// The local-device path — open, termios raw mode, line speed, reader thread,
/// write — against a pseudo-terminal, so it runs in CI with no board attached.
#[test]
fn a_local_serial_device_is_opened_raw_and_carries_bytes_both_ways() {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let path = ptsname(&master, Vec::new()).unwrap().into_string().unwrap();
    let mut master = File::from(master);

    let (received_tx, received): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::channel();
    let mut port = SystemSerial
        .open(
            &path,
            115_200,
            Box::new(move |input| {
                if let PortInput::Data(data) = input {
                    let _ = received_tx.send(data);
                }
            }),
        )
        .unwrap();

    // Device → plugin. Raw mode: CR and LF arrive untouched, nothing is echoed.
    master.write_all(b"OK | power=on\r\n").unwrap();
    let mut got = Vec::new();
    while got.len() < 15 {
        got.extend(received.recv_timeout(WAIT).unwrap());
    }
    assert_eq!(got, b"OK | power=on\r\n");

    // Plugin → device, also untranslated.
    assert_eq!(port.write(b"ac json\n").unwrap(), 8);
    let mut sent = [0u8; 8];
    master.read_exact(&mut sent).unwrap();
    assert_eq!(&sent, b"ac json\n");
}

#[test]
fn an_endpoint_that_is_neither_a_path_nor_tcp_is_refused() {
    assert!(
        SystemSerial
            .open("ttyACM0", 115_200, Box::new(|_| {}))
            .is_err()
    );
    assert!(
        SystemSerial
            .open("udp://host:1", 115_200, Box::new(|_| {}))
            .is_err()
    );
    assert!(
        SystemSerial
            .open("/dev/does-not-exist", 115_200, Box::new(|_| {}))
            .is_err()
    );
}

#[test]
fn extend_adds_only_manifest_permitted_read_only_capabilities() {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let built = common::build(&xtask::TEST_FIXTURE);
    let component = common::compile(&runtime, &built);
    let mut manifest = built.manifest;
    manifest.provides.extensions = vec!["x.fixture.*".to_owned()];

    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let core = Arc::new(Mutex::new(core));

    let handle = runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: "fixture-extend".to_owned(),
            manifest,
            settings: vec![("arm".to_owned(), "6".to_owned())],
            serial: Box::new(|| Box::new(SystemSerial)),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(CoreSink::new(core.clone(), "fixture-extend", true)),
    )
    .unwrap();

    let allowed = CapabilityId::extension("x.fixture.ok").unwrap();
    let value = wait_for("extended capability observation", || {
        let core = core.lock().unwrap();
        let device = core.registry().devices().next()?.id;
        let target = CapabilityRef {
            device,
            endpoint: 1,
            capability: allowed.clone(),
        };
        core.read(&OWNER, &target, unix_now())
            .ok()?
            .effective()
            .cloned()
    });
    assert_eq!(value, Value::Int(7));

    {
        let core = core.lock().unwrap();
        let device = core.registry().devices().next().unwrap();
        assert_eq!(device.endpoints.len(), 1);
        let ids: Vec<&CapabilityId> = device.endpoints[0]
            .capabilities
            .iter()
            .map(|c| &c.schema.id)
            .collect();
        assert!(ids.contains(&&allowed));
        for forbidden in [
            "x.fixture.writable",
            "x.other.denied",
            "x.fixture.bad-ep",
            "x.fixture.bad-dev",
        ] {
            let cap = CapabilityId::extension(forbidden).unwrap();
            assert!(!ids.contains(&&cap), "unexpected capability {forbidden}");
        }
        let ok_cap = device.endpoints[0]
            .capabilities
            .iter()
            .find(|c| c.schema.id == allowed)
            .unwrap();
        assert!(!ok_cap.schema.access.writable);
    }

    handle.shutdown();
}

/// The real board. Skipped unless PENATIA_TEST_SERIAL names its port, e.g.
/// `PENATIA_TEST_SERIAL=/dev/cu.usbmodemXXXX cargo test -p penatia-plugin-host
/// --test runner real_board`. Read-only: it polls and never transmits IR.
#[test]
fn real_board_reports_state_and_room_climate() {
    let Ok(endpoint) = std::env::var("PENATIA_TEST_SERIAL") else {
        eprintln!("skipped: PENATIA_TEST_SERIAL is not set");
        return;
    };
    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let core = Arc::new(Mutex::new(core));
    let handle = daikin(&endpoint, &core);
    let setpoint = wait_for("the set-point from the real board", || {
        let core = core.lock().unwrap();
        let device = core.registry().devices().next()?.id;
        let target = CapabilityRef {
            device,
            endpoint: 1,
            capability: SETPOINT,
        };
        core.read(&OWNER, &target, unix_now())
            .ok()?
            .effective()
            .cloned()
    });
    eprintln!("real board: set-point {setpoint:?}");
    handle.shutdown();
}

#[test]
fn extend_drops_writable_denied_and_matter_capabilities() {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let built = common::build(&xtask::TEST_FIXTURE);
    let component = common::compile(&runtime, &built);
    let mut manifest = built.manifest;
    manifest.provides.extensions = vec!["x.allowed.*".to_owned()];

    let mut core = Core::in_memory();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let core = Arc::new(Mutex::new(core));
    let handle = runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: "fixture-extend".to_owned(),
            manifest,
            settings: vec![("arm".to_owned(), "7".to_owned())],
            serial: Box::new(|| Box::new(SystemSerial)),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(CoreSink::new(core.clone(), "fixture-extend", true)),
    )
    .unwrap();

    let allowed = CapabilityId::extension("x.allowed.ro").unwrap();
    wait_for("permitted read-only extension capability", || {
        let core = core.lock().unwrap();
        let dev = core.registry().devices().next()?;
        dev.endpoints[0]
            .capabilities
            .iter()
            .any(|c| c.schema.id == allowed)
            .then_some(())
    });

    let core_guard = core.lock().unwrap();
    let dev = core_guard.registry().devices().next().unwrap();
    let ids: Vec<&CapabilityId> = dev.endpoints[0]
        .capabilities
        .iter()
        .map(|c| &c.schema.id)
        .collect();
    assert!(ids.contains(&&allowed));
    assert!(!ids.contains(&&CapabilityId::extension("x.allowed.rw").unwrap()));
    assert!(!ids.contains(&&CapabilityId::extension("x.denied.ro").unwrap()));
    assert!(!ids.contains(&&ROOM_TEMPERATURE));
    drop(core_guard);
    handle.shutdown();
}

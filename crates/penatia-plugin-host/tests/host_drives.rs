//! Wasm guest and runner integration tests for per-drive SMART health (Penatia #12).

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use penatia_core::grants::Scope;
use penatia_core::model::{CapabilityRef, Principal, Privilege};
use penatia_core::{Core, DeviceId};
use penatia_plugin_host::bridge::CoreSink;
use penatia_plugin_host::io::{IoError, PortInput, PortSink, SerialBackend, SerialPort};
use penatia_plugin_host::runner::{self, RestartPolicy, RunnerConfig};
use penatia_plugin_host::{
    Applied, HostConfig, PluginInstance, PluginRuntime, bridge,
    types::{Access, BytesIn, CapabilityId, DeviceDecl, Effect, Event, Value},
};

const PLUGIN: &str = "dev.conol.host@test";
const HOST: &str = r#"{"cpu":9,"memory":[3,4],"swap":[0,0],"root":[5,8],"network":[100,200],"disk":[1,2],"load":[1,2,3],"agents":[1,2,0,0,1,0,0,0]}"#;

fn start() -> (PluginInstance, DeviceDecl, Core, DeviceId) {
    let runtime = PluginRuntime::new().unwrap();
    let built = common::build(&xtask::HOST);
    let config = HostConfig {
        serial: Box::new(common::Wire::default()),
        ..HostConfig::new(PLUGIN)
    };
    let mut instance = runtime
        .instantiate(&common::compile(&runtime, &built), &built.manifest, config)
        .unwrap();
    let mut init = instance.init(vec![]).unwrap();
    let host = init.value.devices.remove(0);
    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(PLUGIN, &host).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    (instance, host, core, id)
}

fn line(handle: u32, data: &str) -> Event {
    Event::SerialRx(BytesIn {
        handle,
        data: data.as_bytes().to_vec(),
    })
}

fn apply_all(
    core: &mut Core,
    host: &DeviceDecl,
    applied: &Applied<Vec<Effect>>,
    now_ms: i64,
) -> usize {
    for (dev_key, ep_num, caps) in &applied.extensions {
        if *dev_key != host.key {
            continue;
        }
        if let Some(ep) = host.endpoints.iter().find(|e| e.number == *ep_num) {
            let mut delta = ep.clone();
            delta.capabilities = caps.clone();
            let decl = DeviceDecl {
                endpoints: vec![delta],
                ..host.clone()
            };
            core.declare(bridge::device_spec(PLUGIN, &decl).unwrap())
                .unwrap();
        }
    }
    bridge::apply_effects(core, PLUGIN, &applied.value, now_ms)
}

fn drive_json(id: &str, g: u32, node: &str, temp: f64) -> String {
    format!(
        r#"{{"drive":{{"v":1,"g":{g},"id":"{id}","node":"{node}","model":"Example SSD 1TB","sn":"4B81","bus":"nvme","kind":"ssd","cap":1000204886016,"state":"ok","src":"smartctl","age":2,"root":true,"mounts":["/boot"],"m":{{"pass":true,"temp":{temp},"wear":7,"media":0,"crit":0,"hours":7800,"written":18432000000000}}}}}}"#
    )
}

fn summary_json(g: u32, n: u8) -> String {
    format!(r#"{{"drives":{{"v":1,"g":{g},"n":{n},"state":"ok"}}}}"#)
}

#[test]
fn drive_lines_extend_endpoint_four_before_observing() {
    let (mut instance, host, mut core, device_id) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    let drive = instance
        .on_event(&line(1, &drive_json("76d4f8102b90", 1, "nvme0n1", 42.0)))
        .unwrap();
    assert_eq!(drive.extensions.len(), 1);
    assert_eq!(drive.extensions[0].0, "host");
    assert_eq!(drive.extensions[0].1, 4);
    assert_eq!(drive.extensions[0].2.len(), 11);
    assert_eq!(apply_all(&mut core, &host, &drive, 2000), 0);

    let dev = core.registry().device(device_id).unwrap();
    let ep4 = dev.endpoints.iter().find(|e| e.number == 4).unwrap();
    assert!(ep4.capabilities.iter().any(|c| {
        c.schema.id
            == penatia_core::model::CapabilityId::extension("x.host.drive-76d4f8102b90-temperature")
                .unwrap()
    }));
    let drive2 = instance
        .on_event(&line(1, &drive_json("76d4f8102b90", 2, "nvme0n1", 43.0)))
        .unwrap();
    assert!(drive2.extensions.is_empty());
    assert_eq!(apply_all(&mut core, &host, &drive2, 3000), 0);
}

#[test]
fn drive_capabilities_are_read_only_and_nullable() {
    let (mut instance, host, _, _) = start();
    let ep4 = host.endpoints.iter().find(|e| e.number == 4).unwrap();
    let scan = ep4
        .capabilities
        .iter()
        .find(|c| matches!(&c.id, CapabilityId::Extension(s) if s == "x.host.drive-scan"))
        .expect("drive-scan declared at init");
    assert!(!scan.access.contains(Access::WRITABLE));
    assert!(
        scan.access
            .contains(Access::READABLE | Access::REPORTABLE | Access::NULLABLE)
    );

    instance.on_event(&line(1, HOST)).unwrap();
    let drive = instance
        .on_event(&line(1, &drive_json("76d4f8102b90", 1, "nvme0n1", 42.0)))
        .unwrap();
    for cap in &drive.extensions[0].2 {
        assert!(!cap.access.contains(Access::WRITABLE), "{:?}", cap.id);
        assert!(
            cap.access
                .contains(Access::READABLE | Access::REPORTABLE | Access::NULLABLE),
            "{:?}",
            cap.id
        );
    }
}

#[test]
fn no_effect_is_rejected_by_core_validation() {
    let (mut instance, host, mut core, _) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    let edge = r#"{"drive":{"v":1,"g":1,"id":"0123456789ab","node":"nvme0n1","bus":"nvme","kind":"ssd","state":"ok","src":"smartctl","age":1,"m":{"pass":true,"temp":-10.5,"wear":135,"realloc":0,"pending":0,"uncorr":0,"media":0,"crit":255,"hours":10,"written":0}}}"#;
    let d1 = instance.on_event(&line(1, edge)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d1, 2000), 0);

    let sum = instance.on_event(&line(1, &summary_json(1, 1))).unwrap();
    assert_eq!(apply_all(&mut core, &host, &sum, 3000), 0);

    let asleep = r#"{"drive":{"v":1,"g":2,"id":"0123456789ab","node":"nvme0n1","bus":"sata","kind":"hdd","state":"asleep","src":"smartctl","age":1}}"#;
    let d2 = instance.on_event(&line(1, asleep)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d2, 4000), 0);

    let disabled = r#"{"drives":{"v":1,"g":0,"n":0,"state":"disabled"}}"#;
    let d3 = instance.on_event(&line(1, disabled)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d3, 5000), 0);
}

#[test]
fn malformed_drive_lines_never_retire_or_refresh_host_liveness() {
    let (mut instance, host, mut core, _) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    // Register one live drive on generation 1.
    let d1 = instance
        .on_event(&line(1, &drive_json("76d4f8102b90", 1, "nvme0n1", 42.0)))
        .unwrap();
    assert_eq!(apply_all(&mut core, &host, &d1, 2000), 0);

    // Malformed payloads that previously retired drives or fell through to Report::parse.
    let base_sum = r#"{"drives":{"v":1,"g":2,"n":0,"state":"ok"}}"#;
    let padded_959 = format!("{}{}\n", " ".repeat(959 - base_sum.len()), base_sum);
    let hostile_host = format!(
        r#"{{"drive":{{"x":1e400}},{}}}"#,
        HOST.trim_start_matches('{')
    );
    for bad in [
        r#"{"drive":null,"drives":{"v":1,"g":2,"n":0,"state":"ok"}}"#,
        r#"{"drives":{"v":1,"g":2,"n":0,"state":{"ok":null}}}"#,
        r#"{"drives":{"v":1,"g":0,"n":0,"state":{"disabled":null}}}"#,
        r#"{"drive":{"v":1,"g":2,"id":"76d4f8102b90","node":"nvme0n1","bus":{"nvme":null},"kind":"ssd","state":{"ok":null},"src":{"smartctl":null},"age":1}}"#,
        r#"{"drives":[1,2,0,"ok",null,null]}"#,
        padded_959.as_str(),
        hostile_host.as_str(),
    ] {
        let res = instance.on_event(&line(1, bad)).unwrap();
        assert!(res.value.is_empty(), "bad line produced effects: {bad}");
        assert!(res.extensions.is_empty(), "bad line extended: {bad}");
        assert!(res.timers.is_empty(), "bad line armed timers: {bad}");
    }

    // Exact 958-byte summary + LF is valid and retires the missing drive cleanly.
    let padded_958 = format!("{}{}\n", " ".repeat(958 - base_sum.len()), base_sum);
    let ok = instance.on_event(&line(1, &padded_958)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &ok, 3000), 0);
    let nulled = ok
        .value
        .iter()
        .filter(|e| {
            matches!(
                e,
                Effect::Observe(o)
                    if matches!(&o.capability, CapabilityId::Extension(id) if id.starts_with("x.host.drive-76d4f8102b90-"))
                        && matches!(o.value, Value::Null)
            )
        })
        .count();
    assert_eq!(nulled, 11);
}

#[test]
fn summary_retires_missing_drive() {
    let (mut instance, host, mut core, _) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    let a = instance
        .on_event(&line(1, &drive_json("aaaaaaaaaaaa", 1, "nvme0n1", 40.0)))
        .unwrap();
    assert_eq!(apply_all(&mut core, &host, &a, 2000), 0);
    let b = instance
        .on_event(&line(1, &drive_json("bbbbbbbbbbbb", 1, "sda", 35.0)))
        .unwrap();
    assert_eq!(apply_all(&mut core, &host, &b, 2500), 0);
    let s1 = instance.on_event(&line(1, &summary_json(1, 2))).unwrap();
    assert_eq!(apply_all(&mut core, &host, &s1, 3000), 0);

    let a2 = instance
        .on_event(&line(1, &drive_json("aaaaaaaaaaaa", 2, "nvme0n1", 41.0)))
        .unwrap();
    assert_eq!(apply_all(&mut core, &host, &a2, 4000), 0);
    let s2 = instance.on_event(&line(1, &summary_json(2, 1))).unwrap();
    assert_eq!(apply_all(&mut core, &host, &s2, 5000), 0);

    let nulled_b = s2
        .value
        .iter()
        .filter(|e| matches!(e, Effect::Observe(o) if matches!(&o.capability, CapabilityId::Extension(id) if id.starts_with("x.host.drive-bbbbbbbbbbbb-")) && matches!(o.value, Value::Null)))
        .count();
    assert_eq!(nulled_b, 11);
}

#[test]
fn disconnect_clears_drives() {
    let (mut instance, host, mut core, _) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    let a = instance
        .on_event(&line(1, &drive_json("aaaaaaaaaaaa", 1, "nvme0n1", 40.0)))
        .unwrap();
    assert_eq!(apply_all(&mut core, &host, &a, 2000), 0);

    let closed = instance.on_event(&Event::SerialClosed(1)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &closed, 3000), 0);
    let nulled = closed
        .value
        .iter()
        .filter(|e| matches!(e, Effect::Observe(o) if matches!(&o.capability, CapabilityId::Extension(id) if id.starts_with("x.host.drive-")) && matches!(o.value, Value::Null)))
        .count();
    assert_eq!(nulled, 12);
}

#[test]
fn old_agent_declares_no_drive_capabilities() {
    let (mut instance, host, mut core, device_id) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert!(host_res.extensions.is_empty());
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    let dev = core.registry().device(device_id).unwrap();
    let ep4 = dev.endpoints.iter().find(|e| e.number == 4).unwrap();
    assert_eq!(
        ep4.capabilities
            .iter()
            .filter(|c| c.schema.id.to_string().starts_with("x.host.drive-"))
            .count(),
        1,
        "only static x.host.drive-scan should exist"
    );
}

#[test]
fn sixteen_drives_stay_within_plugin_limits() {
    let (mut instance, host, mut core, _) = start();
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &host_res, 1000), 0);

    for i in 0..16u8 {
        let id = format!("{i:012x}");
        let node = format!("sd{}", (b'a' + i) as char);
        let payload = drive_json(&id, 1, &node, 38.0 + f64::from(i));
        let started = Instant::now();
        let res = instance.on_event(&line(1, &payload)).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "drive {i} exceeded 200 ms budget"
        );
        assert_eq!(res.extensions.len(), 1);
        assert_eq!(
            apply_all(&mut core, &host, &res, 2000 + i64::from(i) * 100),
            0
        );
    }

    let started = Instant::now();
    let sum = instance.on_event(&line(1, &summary_json(1, 16))).unwrap();
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(apply_all(&mut core, &host, &sum, 5000), 0);
}

#[derive(Clone, Default)]
struct PushSerial {
    sink: Arc<Mutex<Option<PortSink>>>,
}

impl PushSerial {
    fn push(&self, line: &str) {
        let mut guard = self.sink.lock().unwrap();
        let sink = guard.as_mut().expect("serial port not opened");
        sink(PortInput::Data(format!("{line}\n").into_bytes()));
    }
}

struct NullPort;
impl SerialPort for NullPort {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError> {
        Ok(data.len())
    }
}

impl SerialBackend for PushSerial {
    fn open(&mut self, _: &str, _: u32, sink: PortSink) -> Result<Box<dyn SerialPort>, IoError> {
        *self.sink.lock().unwrap() = Some(sink);
        Ok(Box::new(NullPort))
    }
}

/// Real `Runner::after_call` applying `emit::extend` from the packaged host guest
/// through `CoreSink`, followed by a runner restart re-extending the same drive ID
/// while preserving its `SeriesId`s (Fable §8.4 finding 3).
#[test]
fn runner_applies_guest_drive_extensions_and_survives_restart() {
    let runtime = Arc::new(PluginRuntime::new().unwrap());
    let built = common::build(&xtask::HOST);
    let component = common::compile(&runtime, &built);

    let mut core = Core::in_memory();
    let owner = Principal::User(1);
    core.grants_mut()
        .grant(owner.clone(), Scope::All, Privilege::Admin, None);
    let core = Arc::new(Mutex::new(core));

    let temp_cap =
        penatia_core::model::CapabilityId::extension("x.host.drive-76d4f8102b90-temperature")
            .unwrap();

    let wait_temp = |expected: f64| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = {
                let c = core.lock().unwrap();
                c.registry().devices().next().and_then(|dev| {
                    let target = CapabilityRef {
                        device: dev.id,
                        endpoint: 4,
                        capability: temp_cap.clone(),
                    };
                    c.read(&owner, &target, bridge::unix_now())
                        .ok()?
                        .effective()
                        .cloned()
                })
            };
            if found == Some(penatia_core::model::Value::Float(expected)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for temp {expected}, got {found:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // First runner instance.
    let serial1 = PushSerial::default();
    let serial1_factory = serial1.clone();
    let handle1 = runner::spawn(
        runtime.clone(),
        component.clone(),
        RunnerConfig {
            instance: PLUGIN.to_owned(),
            manifest: built.manifest.clone(),
            settings: vec![],
            serial: Box::new(move || Box::new(serial1_factory.clone())),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(CoreSink::new(core.clone(), PLUGIN, true)),
    )
    .unwrap();

    // Wait for port open, then feed host + drive + summary lines.
    let deadline = Instant::now() + Duration::from_secs(10);
    while serial1.sink.lock().unwrap().is_none() {
        assert!(Instant::now() < deadline, "serial port never opened");
        std::thread::sleep(Duration::from_millis(10));
    }
    serial1.push(HOST);
    serial1.push(&drive_json("76d4f8102b90", 1, "nvme0n1", 42.5));
    serial1.push(&summary_json(1, 1));
    wait_temp(42.5);

    let series_before: Vec<_> = {
        let c = core.lock().unwrap();
        let dev = c.registry().devices().next().unwrap();
        dev.endpoints
            .iter()
            .find(|e| e.number == 4)
            .unwrap()
            .capabilities
            .iter()
            .map(|cap| (cap.schema.id.clone(), cap.series))
            .collect()
    };
    handle1.shutdown();

    // Second runner instance (simulates guest restart): re-extends same ID on existing Core.
    let serial2 = PushSerial::default();
    let serial2_factory = serial2.clone();
    let handle2 = runner::spawn(
        runtime,
        component,
        RunnerConfig {
            instance: PLUGIN.to_owned(),
            manifest: built.manifest,
            settings: vec![],
            serial: Box::new(move || Box::new(serial2_factory.clone())),
            kv: runner::memory_kv(),
            restart: RestartPolicy::default(),
        },
        Box::new(CoreSink::new(core.clone(), PLUGIN, true)),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while serial2.sink.lock().unwrap().is_none() {
        assert!(Instant::now() < deadline, "serial port 2 never opened");
        std::thread::sleep(Duration::from_millis(10));
    }
    serial2.push(HOST);
    serial2.push(&drive_json("76d4f8102b90", 1, "nvme0n1", 44.0));
    serial2.push(&summary_json(1, 1));
    wait_temp(44.0);

    let series_after: Vec<_> = {
        let c = core.lock().unwrap();
        let dev = c.registry().devices().next().unwrap();
        dev.endpoints
            .iter()
            .find(|e| e.number == 4)
            .unwrap()
            .capabilities
            .iter()
            .map(|cap| (cap.schema.id.clone(), cap.series))
            .collect()
    };
    assert_eq!(
        series_before, series_after,
        "guest restart must preserve SeriesIds"
    );
    handle2.shutdown();
}

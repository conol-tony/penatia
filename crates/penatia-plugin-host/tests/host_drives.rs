//! Wasm guest integration tests for per-drive SMART health (Penatia #12).

mod common;

use std::time::{Duration, Instant};

use penatia_core::{Core, DeviceId};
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
    // Second frame for same ID does not re-extend.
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

    // Wear > 100% (up to 255) and negative temperature (-10 C) must both pass validation.
    let edge = r#"{"drive":{"v":1,"g":1,"id":"0123456789ab","node":"nvme0n1","bus":"nvme","kind":"ssd","state":"ok","src":"smartctl","age":1,"m":{"pass":true,"temp":-10.5,"wear":135,"realloc":0,"pending":0,"uncorr":0,"media":0,"crit":255,"hours":10,"written":0}}}"#;
    let d1 = instance.on_event(&line(1, edge)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d1, 2000), 0);

    let sum = instance.on_event(&line(1, &summary_json(1, 1))).unwrap();
    assert_eq!(apply_all(&mut core, &host, &sum, 3000), 0);

    // Partial, asleep, unavailable, disabled all validate cleanly.
    let asleep = r#"{"drive":{"v":1,"g":2,"id":"0123456789ab","node":"nvme0n1","bus":"sata","kind":"hdd","state":"asleep","src":"smartctl","age":1}}"#;
    let d2 = instance.on_event(&line(1, asleep)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d2, 4000), 0);

    let disabled = r#"{"drives":{"v":1,"g":0,"n":0,"state":"disabled"}}"#;
    let d3 = instance.on_event(&line(1, disabled)).unwrap();
    assert_eq!(apply_all(&mut core, &host, &d3, 5000), 0);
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

    // Sweep 2 has only A; summary n=1 retires B.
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
    assert!(
        ep4.capabilities
            .iter()
            .filter(|c| c.schema.id.to_string().starts_with("x.host.drive-"))
            .count()
            == 1,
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

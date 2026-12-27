//! The packaged guest, manifest and core must agree on every series.
mod common;
use penatia_core::{Core, DeviceId};
use penatia_plugin_host::{
    HostConfig, PluginInstance, PluginRuntime, TimerRequest, bridge,
    types::{Access, BytesIn, CapabilityId, DeviceDecl, Effect, Event, Value, ValueType},
};
use std::collections::BTreeMap;

#[test]
fn host_session_declares_read_only_metrics_and_recovers() {
    let runtime = PluginRuntime::new().unwrap();
    let built = common::build(&xtask::HOST);
    let wire = common::Wire::default();
    let plugin = "dev.conol.host@test";
    let config = HostConfig {
        serial: Box::new(wire.clone()),
        ..HostConfig::new(plugin)
    };
    let mut instance = runtime
        .instantiate(&common::compile(&runtime, &built), &built.manifest, config)
        .unwrap();
    let init = instance.init(vec![]).unwrap();
    let [host] = init.value.devices.as_slice() else {
        panic!("expected one host")
    };
    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(plugin, host).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    for c in host.endpoints.iter().flat_map(|e| &e.capabilities) {
        let CapabilityId::Extension(name) = &c.id else {
            panic!()
        };
        assert!(built.manifest.capabilities.contains_key(name));
        assert!(!c.access.contains(Access::WRITABLE));
    }
    let input = |handle, data: &str| {
        Event::SerialRx(BytesIn {
            handle,
            data: data.as_bytes().to_vec(),
        })
    };
    assert!(instance.on_event(&input(1, "{}")).unwrap().value.is_empty());
    let legacy = r#"{"cpu":9,"memory":[3,4],"swap":[0,0],"root":[5,8],"network":[100,200],"disk":[1,2],"load":[1,2,3],"agents":[1,2,0,0,1,0,0,0]}"#;
    let old = instance.on_event(&input(1, legacy)).unwrap().value;
    assert_eq!(bridge::apply_effects(&mut core, plugin, &old, 1000), 0);
    assert_eq!(core.telemetry_mut().drain(100).len(), 25);
    let processor = host.endpoints.iter().find(|e| e.number == 1).unwrap();
    let count = processor
        .capabilities
        .iter()
        .find(|c| matches!(&c.id, CapabilityId::Extension(id) if id == "x.host.cpu-count"))
        .unwrap();
    assert!(matches!(count.value_type, ValueType::Integer));
    assert!(count.access.contains(Access::NULLABLE));
    assert_eq!(count.unit, None);
    assert_eq!(count.min, Some(1.0));
    let report = legacy.replace(
        r#""cpu":9"#,
        r#""cpu":9,"cpu_count":8,"cpu_model":"Example CPU","os_version":"Linux 1""#,
    );
    let effects = instance.on_event(&input(1, &report)).unwrap().value;
    assert_eq!(bridge::apply_effects(&mut core, plugin, &effects, 1000), 0);
    assert_eq!(core.telemetry_mut().len(), 26);
    let reading = |id: &str| {
        effects.iter().find_map(|effect| match effect {
            Effect::Observe(o) if matches!(&o.capability, CapabilityId::Extension(name) if name == id) => {
                Some(&o.value)
            }
            _ => None,
        })
    };
    assert!(matches!(
        reading("x.host.cpu-count"),
        Some(Value::Integer(8))
    ));
    assert!(matches!(reading("x.host.cpu-model"), Some(Value::Text(s)) if s == "Example CPU"));
    assert!(matches!(reading("x.host.os-version"), Some(Value::Text(s)) if s == "Linux 1"));
    assert!(matches!(reading("x.host.agents"), Some(Value::Integer(4))));
    assert!(matches!(
        reading("x.host.memory-percent"),
        Some(Value::Number(75.0))
    ));
    let lost = instance.on_event(&Event::SerialClosed(1)).unwrap().value;
    assert!(matches!(&lost[..], [Effect::Availability(a)] if !a.available));
    assert_eq!(wire.opened().len(), 2);
    assert!(
        !instance
            .on_event(&input(2, &report))
            .unwrap()
            .value
            .is_empty()
    );
}

const PLUGIN: &str = "dev.conol.host@test";
const HOST: &str = r#"{"cpu":9,"memory":[3,4],"swap":[0,0],"root":[5,8],"network":[100,200],"disk":[1,2],"load":[1,2,3],"agents":[1,2,0,0,1,0,0,0]}"#;
const CONOL: &str =
    r#"{"conol":{"v":1,"e":[["prod","ok",[1,2,0,0,0,0],1,4],["staging","offline"],null]}}"#;
const WATCHDOG: u32 = 1;
const CONOL_WATCHDOG: u32 = 2;

fn start() -> (PluginInstance, DeviceDecl, Vec<TimerRequest>) {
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
    (instance, init.value.devices.remove(0), init.timers)
}

fn line(handle: u32, data: &str) -> Event {
    Event::SerialRx(BytesIn {
        handle,
        data: data.as_bytes().to_vec(),
    })
}

/// Observed values by capability id, as text.
fn observed(effects: &[Effect]) -> BTreeMap<String, String> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Observe(o) => {
                let CapabilityId::Extension(id) = &o.capability else {
                    panic!()
                };
                assert!(!id.starts_with("x.conol.") || o.endpoint == 5);
                let value = match &o.value {
                    Value::Null => "null".into(),
                    Value::Integer(n) => n.to_string(),
                    Value::Text(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Boolean(b) => b.to_string(),
                };
                Some((id.clone(), value))
            }
            _ => None,
        })
        .collect()
}

fn cleared(effects: &[Effect]) -> bool {
    let values = observed(effects);
    values.len() == 27
        && values
            .iter()
            .all(|(id, v)| id.starts_with("x.conol.") && v == "null")
}

fn sets(timers: &[TimerRequest], wanted: u32) -> bool {
    timers.iter().any(
        |t| matches!(t, TimerRequest::Set { id, after_ms: 25_000, repeat: false } if *id == wanted),
    )
}

#[test]
fn conol_and_host_records_update_only_their_own_values() {
    let (mut instance, _, timers) = start();
    assert!(sets(&timers, CONOL_WATCHDOG));

    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert!(sets(&host.timers, WATCHDOG) && !sets(&host.timers, CONOL_WATCHDOG));
    let before = observed(&host.value);
    assert!(before.keys().all(|id| id.starts_with("x.host.")));

    let conol = instance.on_event(&line(1, CONOL)).unwrap();
    assert!(sets(&conol.timers, CONOL_WATCHDOG) && !sets(&conol.timers, WATCHDOG));
    assert!(
        conol.value.iter().all(|e| matches!(e, Effect::Observe(_))),
        "a Conol record does not vouch for the computer"
    );
    let values = observed(&conol.value);
    assert_eq!(values.len(), 27);
    for (id, value) in [
        ("working", "3"),
        ("waiting", "1"),
        ("idle", "4"),
        ("working-claude", "1"),
        ("working-codex", "2"),
        ("working-other", "0"),
        ("env0-role", "prod"),
        ("env0-state", "ok"),
        ("env0-working", "3"),
        ("env0-by-agent", "1,2,0,0,0,0"),
        ("env1-role", "staging"),
        ("env1-state", "offline"),
        ("env1-working", "null"),
        ("env1-by-agent", "null"),
        ("env2-role", "null"),
        ("env2-state", "null"),
    ] {
        assert_eq!(values[&format!("x.conol.{id}")], value, "{id}");
    }

    let again = instance.on_event(&line(1, HOST)).unwrap().value;
    assert_eq!(observed(&again), before, "host → Conol → host");
}

#[test]
fn conol_values_clear_on_invalid_records_timeouts_and_disconnects() {
    let (mut instance, _, _) = start();
    let mut send = |event: &Event| instance.on_event(event).unwrap();

    // An invalid envelope clears Conol alone, even beside host fields.
    for bad in [
        r#"{"conol":{"v":2,"e":[null,null,null]}}"#.to_owned(),
        HOST.replacen('{', r#"{"conol":null,"#, 1),
    ] {
        assert!(!cleared(&send(&line(1, CONOL)).value));
        let bad = send(&line(1, &bad));
        assert!(cleared(&bad.value) && bad.value.len() == 27);
        assert!(!sets(&bad.timers, WATCHDOG));
    }

    // Its own timer.
    send(&line(1, CONOL));
    let expired = send(&Event::Timer(CONOL_WATCHDOG)).value;
    assert!(cleared(&expired) && expired.len() == 27);

    // Host expiry and disconnects take the counts along, once.
    let offline =
        |effects: &[Effect]| matches!(&effects[0], Effect::Availability(a) if !a.available);
    send(&line(1, CONOL));
    let lost = send(&Event::Timer(WATCHDOG)).value;
    assert!(offline(&lost) && cleared(&lost));
    assert_eq!(send(&Event::Timer(WATCHDOG)).value.len(), 1);

    send(&line(1, CONOL));
    let closed = send(&Event::SerialClosed(1));
    assert!(offline(&closed.value) && cleared(&closed.value));
    for id in [WATCHDOG, CONOL_WATCHDOG] {
        let cancels = |t: &TimerRequest| matches!(t, TimerRequest::Cancel { id: i } if *i == id);
        assert!(closed.timers.iter().any(cancels), "timer {id}");
    }
    assert!(!observed(&send(&line(2, CONOL)).value).is_empty());

    instance.teardown().unwrap();
}

#[test]
fn a_paired_computer_gains_conol_and_keeps_its_ids() {
    let (mut instance, decl, _) = start();
    let is_conol =
        |id: &CapabilityId| matches!(id, CapabilityId::Extension(s) if s.starts_with("x.conol."));
    let mut old = decl.clone();
    for endpoint in &mut old.endpoints {
        endpoint.capabilities.retain(|c| !is_conol(&c.id));
    }
    let added: Vec<_> = decl.endpoints[4]
        .capabilities
        .iter()
        .filter(|c| is_conol(&c.id))
        .collect();
    assert_eq!(added.len(), 27);
    let numeric = added
        .iter()
        .filter(|c| matches!(c.value_type, ValueType::Integer));
    assert_eq!(numeric.count(), 18);
    assert!(added.iter().all(|c| {
        c.access.contains(Access::NULLABLE | Access::READABLE)
            && !c.access.contains(Access::WRITABLE)
    }));

    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(PLUGIN, &old).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    let series = |core: &Core, id: DeviceId| -> Vec<_> {
        let device = core.registry().device(id).unwrap();
        let all = device.endpoints.iter().flat_map(|e| &e.capabilities);
        all.map(|c| (c.series, c.schema.id.clone())).collect()
    };
    let before = series(&core, id);
    let upgraded = core.declare(bridge::device_spec(PLUGIN, &decl).unwrap());
    assert_eq!(upgraded.unwrap(), id);
    let after = series(&core, id);
    assert_eq!(after.len(), before.len() + 27);
    assert!(before.iter().all(|s| after.contains(s)));

    // Nulls and text have no history: 9 totals and one running slot.
    for (record, samples) in [(HOST, 25), (CONOL, 12), (HOST, 25)] {
        let effects = instance.on_event(&line(1, record)).unwrap().value;
        assert_eq!(bridge::apply_effects(&mut core, PLUGIN, &effects, 1000), 0);
        assert_eq!(core.telemetry_mut().drain(100).len(), samples);
    }
}

#[test]
fn paired_host_adds_mounts_without_replacing_root_or_reusing_history() {
    let (mut instance, mut device, _) = start();
    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(PLUGIN, &device).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    let root = core.registry().device(id).unwrap().endpoints[3].capabilities[0].series;
    let report = HOST.replace(r#""cpu":9"#, r#""cpu":9,"volumes":[{"mount":"/data","free":3,"total":10},{"mount":"/Data","free":1,"total":2}]"#);
    let call = instance.on_event(&line(1, &report)).unwrap();
    let [(key, endpoint, added)] = call.extensions.as_slice() else {
        panic!("expected storage extension")
    };
    assert_eq!((key.as_str(), *endpoint, added.len()), ("host", 4, 8));
    assert!(
        added
            .iter()
            .all(|c| c.access.contains(Access::NULLABLE | Access::READABLE)
                && !c.access.contains(Access::WRITABLE))
    );
    device.endpoints.retain(|e| e.number == *endpoint);
    device.endpoints[0].capabilities.clone_from(added);
    assert_eq!(
        id,
        core.declare(bridge::device_spec(PLUGIN, &device).unwrap())
            .unwrap()
    );
    let storage = &core.registry().device(id).unwrap().endpoints[3];
    assert_eq!(storage.capabilities[0].series, root);
    // Three root readings, the drive scan and four readings for each mount.
    assert_eq!(storage.capabilities.len(), 12);
    assert_eq!(
        bridge::apply_effects(&mut core, PLUGIN, &call.value, 1000),
        0
    );
    let values = observed(&call.value);
    assert_eq!(values["x.host.disk-free"], "5");
    assert_eq!(values["x.host.disk-data-used"], "7");
    assert_eq!(values["x.host.disk-_44ata-mount"], "/Data");
    assert!(
        instance
            .on_event(&line(1, &report))
            .unwrap()
            .extensions
            .is_empty()
    );
    let removed = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(
        bridge::apply_effects(&mut core, PLUGIN, &removed.value, 2000),
        0
    );
    assert_eq!(observed(&removed.value)["x.host.disk-data-free"], "null");
}

const AGENT: &str = r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"012345abcdef","mode":"auto","state":"downloading","to":"0.2.1","code":null}}"#;

#[test]
fn agent_record_isolated_from_host_and_conol() {
    let (mut instance, _, _) = start();

    // Valid agent record emits 7 observations on endpoint 1, no availability, no timers.
    let res = instance.on_event(&line(1, AGENT)).unwrap();
    assert!(
        res.timers.is_empty(),
        "agent record must not touch watchdogs"
    );
    assert!(
        res.value
            .iter()
            .all(|e| matches!(e, Effect::Observe(o) if o.endpoint == 1)),
        "agent record must only observe endpoint 1"
    );
    let values = observed(&res.value);
    assert_eq!(values.len(), 7);
    assert_eq!(values["x.host.agent-version"], "0.2.0");
    assert_eq!(values["x.host.agent-platform"], "linux-x86_64");
    assert_eq!(values["x.host.agent-build"], "012345abcdef");
    assert_eq!(values["x.host.agent-update-mode"], "auto");
    assert_eq!(values["x.host.agent-update"], "downloading");
    assert_eq!(values["x.host.agent-update-version"], "0.2.1");
    assert_eq!(values["x.host.agent-update-code"], "null");

    // Invalid or mixed agent frames are ignored completely (no availability, no timers, no nulls).
    for bad in [
        r#"{"agent":null}"#.to_owned(),
        r#"{"agent":{"v":2,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle","to":null,"code":null}}"#.to_owned(),
        HOST.replacen('{', r#"{"agent":null,"#, 1),
    ] {
        let bad_res = instance.on_event(&line(1, &bad)).unwrap();
        assert!(bad_res.value.is_empty(), "bad frame emitted effects: {bad}");
        assert!(bad_res.timers.is_empty(), "bad frame set timers: {bad}");
    }

    // Ordinary host report does NOT overwrite agent capabilities with nulls.
    let host_res = instance.on_event(&line(1, HOST)).unwrap();
    let host_obs = observed(&host_res.value);
    assert!(
        !host_obs.keys().any(|k| k.starts_with("x.host.agent-")),
        "ordinary host report must not emit x.host.agent-*"
    );

    // SerialClosed does NOT clear last-known agent fields.
    let closed = instance.on_event(&Event::SerialClosed(1)).unwrap();
    let closed_obs = observed(&closed.value);
    assert!(!closed_obs.keys().any(|k| k.starts_with("x.host.agent-")));
    instance.teardown().unwrap();
}

#[test]
fn paired_host_gains_agent_fields_without_series_churn() {
    let (mut instance, decl, _) = start();
    let is_agent = |id: &CapabilityId| matches!(id, CapabilityId::Extension(s) if s.starts_with("x.host.agent-"));
    let mut old = decl.clone();
    for endpoint in &mut old.endpoints {
        endpoint.capabilities.retain(|c| !is_agent(&c.id));
    }
    let added: Vec<_> = decl.endpoints[0]
        .capabilities
        .iter()
        .filter(|c| is_agent(&c.id))
        .collect();
    assert_eq!(added.len(), 7);
    assert!(added.iter().all(|c| {
        matches!(c.value_type, ValueType::Text)
            && c.access.contains(Access::NULLABLE | Access::READABLE)
            && !c.access.contains(Access::WRITABLE)
    }));

    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(PLUGIN, &old).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    let series = |core: &Core, id: DeviceId| -> Vec<_> {
        let device = core.registry().device(id).unwrap();
        device
            .endpoints
            .iter()
            .flat_map(|e| &e.capabilities)
            .map(|c| (c.series, c.schema.id.clone()))
            .collect()
    };
    let before = series(&core, id);
    let upgraded = core.declare(bridge::device_spec(PLUGIN, &decl).unwrap());
    assert_eq!(upgraded.unwrap(), id);
    let after = series(&core, id);
    assert_eq!(after.len(), before.len() + 7);
    assert!(before.iter().all(|s| after.contains(s)));

    // Agent text observations generate 0 numeric telemetry samples; host keeps 25.
    for (record, samples) in [(HOST, 25), (AGENT, 0), (HOST, 25)] {
        let effects = instance.on_event(&line(1, record)).unwrap().value;
        assert_eq!(bridge::apply_effects(&mut core, PLUGIN, &effects, 1000), 0);
        assert_eq!(core.telemetry_mut().drain(100).len(), samples);
    }
}

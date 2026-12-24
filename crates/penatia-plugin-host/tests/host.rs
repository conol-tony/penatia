//! The packaged guest, manifest and core must agree on every series.
mod common;
use penatia_core::Core;
use penatia_plugin_host::{
    HostConfig, PluginRuntime, bridge,
    types::{Access, BytesIn, CapabilityId, Effect, Event, Value, ValueType},
};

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

//! Wasm guest integration tests for GPU monitoring (Penatia #13).
mod common;

use penatia_core::{Core, DeviceId};
use penatia_plugin_host::{
    HostConfig, PluginInstance, PluginRuntime, TimerRequest, bridge,
    types::{Access, BytesIn, CapabilityId, DeviceDecl, Effect, Event, Value, ValueType},
};
use std::collections::BTreeMap;
use std::sync::OnceLock;

const PLUGIN: &str = "dev.conol.host@gpu-test";
const HOST: &str = r#"{"cpu":12,"memory":[3,4],"swap":[0,0],"root":[5,8],"network":[100,200],"disk":[1,2],"load":[1,2,3],"agents":[0,0,0,0,0,0,0,0]}"#;
const MALI_GPU: &str = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","drv":"mali","kind":"integrated","mem":"shared","st":"ok","src":"mali-devfreq","util":25,"temp":47.8,"clock":[200,800]}]}}"#;
const EMPTY_GPU: &str = r#"{"gpu":{"v":1,"g":[]}}"#;
const WATCHDOG: u32 = 1;
const GPU_WATCHDOG: u32 = 4;

fn host_plugin() -> &'static common::Built {
    static BUILT: OnceLock<common::Built> = OnceLock::new();
    BUILT.get_or_init(|| common::build(&xtask::HOST))
}

fn start() -> (
    PluginInstance,
    DeviceDecl,
    Vec<TimerRequest>,
    Core,
    DeviceId,
) {
    let runtime = PluginRuntime::new().unwrap();
    let built = host_plugin();
    let config = HostConfig {
        serial: Box::new(common::Wire::default()),
        ..HostConfig::new(PLUGIN)
    };
    let mut instance = runtime
        .instantiate(&common::compile(&runtime, built), &built.manifest, config)
        .unwrap();
    let mut init = instance.init(vec![]).unwrap();
    let decl = init.value.devices.remove(0);
    let mut core = Core::in_memory();
    let id = core
        .declare(bridge::device_spec(PLUGIN, &decl).unwrap())
        .unwrap();
    core.adopt(id).unwrap();
    (instance, decl, init.timers, core, id)
}

fn line(handle: u32, data: &str) -> Event {
    Event::SerialRx(BytesIn {
        handle,
        data: data.as_bytes().to_vec(),
    })
}

fn apply_all(
    core: &mut Core,
    decl: &DeviceDecl,
    applied: &penatia_plugin_host::Applied<Vec<Effect>>,
    now: i64,
) -> usize {
    for (key, number, caps) in &applied.extensions {
        if *key == decl.key
            && let Some(ep) = decl.endpoints.iter().find(|e| e.number == *number)
        {
            let mut delta = ep.clone();
            delta.capabilities.clone_from(caps);
            let spec = bridge::device_spec(
                PLUGIN,
                &DeviceDecl {
                    endpoints: vec![delta],
                    ..decl.clone()
                },
            )
            .unwrap();
            core.declare(spec).unwrap();
        }
    }
    bridge::apply_effects(core, PLUGIN, &applied.value, now)
}

fn observed(effects: &[Effect]) -> BTreeMap<String, Value> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Observe(o) => {
                let CapabilityId::Extension(id) = &o.capability else {
                    panic!()
                };
                Some((id.clone(), o.value.clone()))
            }
            _ => None,
        })
        .collect()
}

fn series_map(core: &Core, id: DeviceId) -> BTreeMap<String, i64> {
    core.registry()
        .device(id)
        .unwrap()
        .endpoints
        .iter()
        .flat_map(|e| &e.capabilities)
        .map(|c| (c.schema.id.to_string(), c.series.0))
        .collect()
}

#[test]
fn gpu_record_extends_endpoint_one_before_observing() {
    let (mut instance, decl, timers, mut core, id) = start();
    assert!(
        timers.iter().any(|t| matches!(
            t,
            TimerRequest::Set {
                id: GPU_WATCHDOG,
                after_ms: 25_000,
                repeat: false
            }
        )),
        "open() arms timer 4"
    );

    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);

    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert_eq!(gpu.extensions.len(), 1);
    assert_eq!(gpu.extensions[0].1, 1);
    assert_eq!(gpu.extensions[0].2.len(), 8);
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);

    let series = series_map(&core, id);
    assert!(series.contains_key("x.host.gpu-scan"));
    assert!(series.contains_key("x.host.gpu-3f9c0a17b2e4-info"));
    assert!(series.contains_key("x.host.gpu-3f9c0a17b2e4-utilization"));
    assert!(series.contains_key("x.host.gpu-3f9c0a17b2e4-temperature"));
}

#[test]
fn gpu_capabilities_are_read_only_and_nullable() {
    let (mut instance, decl, _, mut core, _) = start();
    let _ = instance.on_event(&line(1, HOST)).unwrap();
    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    for cap in &gpu.extensions[0].2 {
        assert!(cap.access.contains(Access::READABLE));
        assert!(cap.access.contains(Access::REPORTABLE));
        assert!(cap.access.contains(Access::NULLABLE));
        assert!(!cap.access.contains(Access::WRITABLE));
    }
    let temp = gpu.extensions[0]
        .2
        .iter()
        .find(|c| matches!(&c.id, CapabilityId::Extension(s) if s.ends_with("-temperature")))
        .unwrap();
    assert_eq!(temp.min, Some(-50.0));
    assert_eq!(temp.max, Some(200.0));
    assert!(matches!(temp.value_type, ValueType::Number));
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);
}

#[test]
fn existing_series_ids_are_unchanged() {
    let (mut instance, decl, _, mut core, id) = start();
    let before = series_map(&core, id);
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);
    let after = series_map(&core, id);
    for (k, v) in before {
        assert_eq!(after.get(&k), Some(&v), "series ID changed for {k}");
    }
}

#[test]
fn no_effect_is_rejected_by_core_validation() {
    let (mut instance, decl, _, mut core, _) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    // Negative temperature (-10.5 °C) and 0 MHz clock must both pass core validation!
    let record = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"Cryo GPU","vendor":"nvidia","drv":"nvidia 560","kind":"discrete","mem":"dedicated","st":"ok","src":"nvidia-smi","util":0,"vram":[0,8589934592],"temp":-10.5,"power":[0,450],"clock":[0,2500]}]}}"#;
    let gpu = instance.on_event(&line(1, record)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);
}

#[test]
fn removed_gpu_is_nulled_and_returns_with_the_same_series() {
    let (mut instance, decl, _, mut core, id) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);

    let g1 = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &g1, 2000), 0);
    let series1 = series_map(&core, id);

    // GPU removed -> empty record nulls all 8 capabilities and cancels timer 4.
    let g2 = instance.on_event(&line(1, EMPTY_GPU)).unwrap();
    assert!(g2.extensions.is_empty());
    assert!(
        g2.timers
            .iter()
            .any(|t| matches!(t, TimerRequest::Cancel { id: GPU_WATCHDOG }))
    );
    assert_eq!(apply_all(&mut core, &decl, &g2, 3000), 0);
    let obs2 = observed(&g2.value);
    assert!(matches!(
        obs2.get("x.host.gpu-3f9c0a17b2e4-info"),
        Some(Value::Null)
    ));
    assert!(matches!(
        obs2.get("x.host.gpu-3f9c0a17b2e4-utilization"),
        Some(Value::Null)
    ));

    // GPU returns -> no re-declare, exact same series IDs.
    let g3 = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert!(g3.extensions.is_empty());
    assert_eq!(apply_all(&mut core, &decl, &g3, 4000), 0);
    assert_eq!(series_map(&core, id), series1);
}

#[test]
fn disconnect_clears_gpus() {
    let (mut instance, decl, _, mut core, _) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);

    let closed = instance.on_event(&Event::SerialClosed(1)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &closed, 3000), 0);
    let obs = observed(&closed.value);
    assert!(matches!(obs.get("x.host.gpu-scan"), Some(Value::Null)));
    assert!(matches!(
        obs.get("x.host.gpu-3f9c0a17b2e4-info"),
        Some(Value::Null)
    ));
    assert!(matches!(
        obs.get("x.host.gpu-3f9c0a17b2e4-utilization"),
        Some(Value::Null)
    ));
}

#[test]
fn old_agent_leaves_gpu_scan_null() {
    let (mut instance, decl, _, mut core, _) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    let obs = observed(&host.value);
    assert!(!obs.contains_key("x.host.gpu-scan"));

    // Watchdog 4 firing on an old agent clears gpu-scan to null.
    let expired = instance.on_event(&Event::Timer(GPU_WATCHDOG)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &expired, 26_000), 0);
    let exp_obs = observed(&expired.value);
    assert!(matches!(exp_obs.get("x.host.gpu-scan"), Some(Value::Null)));
}

#[test]
fn gpu_record_does_not_extend_host_liveness() {
    let (mut instance, _, _, _, _) = start();
    // Before a host report: GPU record is completely ignored.
    let early = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert!(early.value.is_empty());
    assert!(early.extensions.is_empty());
    assert!(early.timers.is_empty());

    // After a host report: GPU record never sets Availability or WATCHDOG (timer 1).
    let _ = instance.on_event(&line(1, HOST)).unwrap();
    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert!(gpu.value.iter().all(|e| matches!(e, Effect::Observe(_))));
    assert!(
        !gpu.timers
            .iter()
            .any(|t| matches!(t, TimerRequest::Set { id: WATCHDOG, .. }))
    );
}

#[test]
fn four_gpus_stay_within_plugin_limits() {
    let (mut instance, decl, _, mut core, _) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    let four = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"RTX 4090","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"ok","src":"nvidia-smi","util":41,"vram":[4096,24576],"temp":62,"power":[220,450],"clock":[2100,2520]},{"id":"000000000002","model":"RTX 4090","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"ok","src":"nvidia-smi","util":55,"vram":[8192,24576],"temp":66,"power":[280,450],"clock":[2200,2520]},{"id":"000000000003","model":"Mali-G52","vendor":"arm","kind":"integrated","mem":"shared","st":"ok","src":"mali-devfreq","util":12,"temp":47,"clock":[200,800]},{"id":"000000000004","model":"Intel UHD","vendor":"intel","kind":"integrated","mem":"shared","st":"partial","src":"none","awake":8.5,"clock":[300,1400]}]}}"#;
    let started = std::time::Instant::now();
    let gpu = instance.on_event(&line(1, four)).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_millis(200));
    assert_eq!(gpu.extensions[0].2.len(), 32);
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);
}

#[test]
fn malformed_gpu_envelope_does_not_refresh_host_or_retire_gpus() {
    let (mut instance, decl, _, mut core, _) = start();
    let host = instance.on_event(&line(1, HOST)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &host, 1000), 0);
    let gpu = instance.on_event(&line(1, MALI_GPU)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &gpu, 2000), 0);

    // Unrepresentable `"gpu":1e999` prepended to an otherwise valid HOST object must
    // be intercepted by the GPU envelope and produce zero effects and zero timers.
    let hostile_host = HOST.replacen('{', r#"{"gpu":1e999,"#, 1);
    let positional = r#"{"gpu":[1,[],null]}"#;
    let null_more = r#"{"gpu":{"v":1,"g":[],"more":null}}"#;
    let arm_awake = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","awake":50}]}}"#;
    let obj_vendor = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":{"arm":null},"kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#;
    let obj_kind = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","kind":{"integrated":null},"mem":"shared","st":"unavailable","src":"none"}]}}"#;
    let obj_mem = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","kind":"integrated","mem":{"shared":null},"st":"unavailable","src":"none"}]}}"#;
    let obj_st = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","kind":"integrated","mem":"shared","st":{"unavailable":null},"src":"none"}]}}"#;
    let obj_src = r#"{"gpu":{"v":1,"g":[{"id":"3f9c0a17b2e4","model":"Mali-G52","vendor":"arm","kind":"integrated","mem":"shared","st":"ok","src":{"mali-devfreq":null},"util":10}]}}"#;

    for bad in [
        hostile_host.as_str(),
        positional,
        null_more,
        arm_awake,
        obj_vendor,
        obj_kind,
        obj_mem,
        obj_st,
        obj_src,
    ] {
        let res = instance.on_event(&line(1, bad)).unwrap();
        assert!(res.value.is_empty(), "bad input produced effects: {bad}");
        assert!(
            res.extensions.is_empty(),
            "bad input produced extensions: {bad}"
        );
        assert!(res.timers.is_empty(), "bad input touched timers: {bad}");
    }
}

#[test]
fn restart_and_early_disconnect_still_clears_inherited_scan_on_watchdog() {
    // Fresh instance after a prior crash (no GPU record seen yet).
    let (mut instance, decl, init_timers, mut core, _) = start();
    assert!(init_timers.iter().any(|t| matches!(
        t,
        TimerRequest::Set {
            id: GPU_WATCHDOG,
            after_ms: 25_000,
            repeat: false
        }
    )));
    // Repeated SerialClosed events before any GPU record must preserve the
    // original 25 s deadline rather than resetting after_ms to 25_000 each time.
    let mut prev_remaining = 25_000u32;
    for handle in 1u32..=3 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        let closed = instance.on_event(&Event::SerialClosed(handle)).unwrap();
        let gpu_timer_ops: Vec<TimerRequest> = closed
            .timers
            .iter()
            .copied()
            .filter(|t| {
                matches!(
                    t,
                    TimerRequest::Set {
                        id: GPU_WATCHDOG,
                        ..
                    } | TimerRequest::Cancel { id: GPU_WATCHDOG }
                )
            })
            .collect();
        match gpu_timer_ops.last() {
            Some(TimerRequest::Set {
                id: GPU_WATCHDOG,
                after_ms,
                repeat: false,
            }) => {
                assert!(
                    *after_ms < prev_remaining,
                    "disconnect {handle} postponed deadline: {after_ms} >= {prev_remaining}"
                );
                prev_remaining = *after_ms;
            }
            other => panic!("timer 4 must remain armed with shrinking deadline, got {other:?}"),
        }
    }
    // When timer 4 fires later, it nulls x.host.gpu-scan so inherited state clears.
    let expired = instance.on_event(&Event::Timer(GPU_WATCHDOG)).unwrap();
    assert_eq!(apply_all(&mut core, &decl, &expired, 26_000), 0);
    let obs = observed(&expired.value);
    assert!(matches!(obs.get("x.host.gpu-scan"), Some(Value::Null)));
}

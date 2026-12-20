//! The host survives a misbehaving plugin. These tests load a real Wasm
//! component (`plugins/test-fixture`) through the real runtime.

mod common;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use penatia_plugin_host::artifact::ArtifactError;
use penatia_plugin_host::runtime::LoadError;
use penatia_plugin_host::types::{Effect, Event, Value};
use penatia_plugin_host::{CallError, HostConfig, PluginInstance, PluginRuntime};

fn fixture() -> &'static common::Built {
    static BUILT: OnceLock<common::Built> = OnceLock::new();
    BUILT.get_or_init(|| common::build(&xtask::TEST_FIXTURE))
}

fn instance(runtime: &PluginRuntime) -> PluginInstance {
    let built = fixture();
    let component = common::compile(runtime, built);
    let mut instance = runtime
        .instantiate(&component, &built.manifest, HostConfig::new("fixture"))
        .unwrap();
    let init = instance.init(Vec::new()).unwrap();
    assert_eq!(init.value.devices.len(), 1);
    instance
}

/// The single text observation the fixture answers with.
fn text_effect(instance: &mut PluginInstance, timer: u32) -> String {
    let applied = instance.on_event(&Event::Timer(timer)).unwrap();
    match applied.value.as_slice() {
        [Effect::Observe(observation)] => match &observation.value {
            Value::Text(text) => text.clone(),
            other => panic!("unexpected value {other:?}"),
        },
        other => panic!("unexpected effects {other:?}"),
    }
}

#[test]
fn an_endless_loop_is_cut_off_at_the_deadline() {
    let runtime = PluginRuntime::new().unwrap();
    let mut instance = instance(&runtime);

    let started = Instant::now();
    let result = instance.on_event(&Event::Timer(1));
    let elapsed = started.elapsed();

    assert!(matches!(result, Err(CallError::Deadline)), "{result:?}");
    // The fixture's manifest says 100 ms.
    assert!(
        elapsed >= Duration::from_millis(90),
        "cut off early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cut off late: {elapsed:?}"
    );

    // A trapped instance is not reused.
    assert!(instance.has_failed());
    assert!(matches!(
        instance.on_event(&Event::Timer(0)),
        Err(CallError::Failed)
    ));
}

#[test]
fn unbounded_allocation_hits_the_store_limit() {
    let runtime = PluginRuntime::new().unwrap();
    let mut instance = instance(&runtime);
    // The fixture's manifest says 8 MB; it allocates 1 MB at a time, forever.
    let result = instance.on_event(&Event::Timer(2));
    assert!(matches!(result, Err(CallError::Trap(_))), "{result:?}");
    assert!(instance.has_failed());
}

#[test]
fn one_plugin_failing_does_not_touch_another() {
    let runtime = PluginRuntime::new().unwrap();
    let mut bad = instance(&runtime);
    let mut good = instance(&runtime);
    assert!(bad.on_event(&Event::Timer(1)).is_err());
    assert_eq!(good.on_event(&Event::Timer(0)).unwrap().value.len(), 1);
    good.teardown().unwrap();
}

#[test]
fn a_port_the_manifest_does_not_grant_is_denied_at_call_time() {
    let runtime = PluginRuntime::new().unwrap();
    let mut instance = instance(&runtime);
    assert_eq!(text_effect(&mut instance, 3), "ErrorCode::Denied");
}

#[test]
fn kv_works_when_granted_and_is_denied_when_not() {
    let runtime = PluginRuntime::new().unwrap();
    let mut granted = instance(&runtime);
    assert_eq!(text_effect(&mut granted, 4), "42");

    let built = fixture();
    let mut manifest = built.manifest.clone();
    manifest.permissions.kv = false;
    let component = common::compile(&runtime, built);
    let mut denied = runtime
        .instantiate(&component, &manifest, HostConfig::new("f"))
        .unwrap();
    denied.init(Vec::new()).unwrap();
    let result = denied.on_event(&Event::Timer(4));
    // The fixture passes the host's error straight back.
    assert!(matches!(result, Err(CallError::Plugin(_))), "{result:?}");
    assert!(!denied.has_failed(), "an error is not a trap");
}

#[test]
fn a_trap_before_return_means_no_effect() {
    let runtime = PluginRuntime::new().unwrap();
    let mut instance = instance(&runtime);
    // The fixture emits an observation through host.emit, then panics.
    let result = instance.on_event(&Event::Timer(5));
    assert!(matches!(result, Err(CallError::Trap(_))), "{result:?}");
}

#[test]
fn only_components_are_compiled() {
    let runtime = PluginRuntime::new().unwrap();
    let elf = b"\x7fELF\x02\x01\x01\x00 a precompiled artifact";
    assert!(matches!(
        runtime.compile(elf),
        Err(LoadError::Artifact(ArtifactError::NotWasm))
    ));
    let core_module = b"\0asm\x01\0\0\0";
    assert!(matches!(
        runtime.compile(core_module),
        Err(LoadError::Artifact(ArtifactError::NotAComponent))
    ));
}

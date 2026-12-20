//! End to end: the real daikin-remote component, loaded by the real runtime,
//! talking to a scripted serial console, wired into the core.
//!
//! This is the RFC 0003 proof for `host.serial`: declare over WIT, wake only on
//! events, command → audited ticket → serial lines → acknowledged result.

mod common;

use ed25519_dalek::{Signer, SigningKey};
use penatia_core::Core;
use penatia_core::audit::AuditKind;
use penatia_core::grants::Scope;
use penatia_core::model::{CapabilityId, CapabilityRef, Fidelity, Principal, Privilege, Value};
use penatia_plugin_host::artifact::{self, TrustedKeys};
use penatia_plugin_host::types::{BytesIn, ErrorCode, Event, Outcome};
use penatia_plugin_host::{CallError, HostConfig, PluginInstance, PluginRuntime, TimerRequest};
use penatia_plugin_host::{bridge, types};

const PLUGIN: &str = "daikin-remote/living-room";
const OWNER: Principal = Principal::User(1);
const SETPOINT: CapabilityId = CapabilityId::matter(0x0201, 0x0011);
const ROOM_TEMPERATURE: CapabilityId = CapabilityId::matter(0x0402, 0x0000);

const STATUS: &str = r#"{"power":true,"mode":"COOL","temp":24.5,"fan":"AUTO","swingV":true,"swingH":false,"powerful":false,"econo":false,"quiet":false,"sensor":false,"comfort":false,"onTimer":null,"offTimer":null,"clock":"13:45","day":6,"autosend":true,"sends":12,"irPower":"ok","vbatMv":4012,"batteryPercent":81,"chargeState":"charging","charger":"charging","tempC":24.6,"rh":55.2,"hPa":1008.3,"envStatus":"ok","envAgeS":3}"#;

fn settings(port: &str) -> Vec<(String, String)> {
    vec![("port".to_owned(), port.to_owned())]
}

fn start(runtime: &PluginRuntime, wire: &common::Wire) -> PluginInstance {
    let built = common::build(&xtask::DAIKIN_REMOTE);
    let component = common::compile(runtime, &built);
    let config = HostConfig {
        serial: Box::new(wire.clone()),
        ..HostConfig::new(PLUGIN)
    };
    runtime
        .instantiate(&component, &built.manifest, config)
        .unwrap()
}

/// Bytes arriving on the plugin's serial port, applied to the core.
fn receive(instance: &mut PluginInstance, core: &mut Core, text: &str, now: i64) {
    let event = Event::SerialRx(BytesIn {
        handle: 1,
        data: text.as_bytes().to_vec(),
    });
    let applied = instance.on_event(&event).unwrap();
    assert_eq!(bridge::apply_effects(core, PLUGIN, &applied.value, now), 0);
}

#[test]
fn the_packaged_component_passes_the_install_checks() {
    let built = common::build(&xtask::DAIKIN_REMOTE);
    let signer = SigningKey::from_bytes(&[7; 32]);
    let signature = signer.sign(&built.wasm).to_bytes();
    let trusted = TrustedKeys::new(vec![signer.verifying_key()]);
    assert_eq!(
        artifact::verify(&built.wasm, &built.manifest, &signature, &trusted),
        Ok(())
    );
}

#[test]
fn declares_observes_and_executes_a_set_over_serial() {
    let runtime = PluginRuntime::new().unwrap();
    let wire = common::Wire::default();
    let mut instance = start(&runtime, &wire);
    let mut core = Core::in_memory();

    // init: open the granted port at the SF32 baud rate, declare the device,
    // arm the poll timer, ask for the state.
    let init = instance.init(settings("/dev/ttyACM0")).unwrap();
    assert_eq!(wire.opened(), [("/dev/ttyACM0".to_owned(), 1_000_000)]);
    assert_eq!(wire.take_lines(), ["ac json"]);
    assert!(init.timers.contains(&TimerRequest::Set {
        id: 1,
        after_ms: 10_000,
        repeat: true
    }));

    let [declared] = init.value.devices.as_slice() else {
        panic!("one device expected")
    };
    assert_eq!(declared.endpoints.len(), 2);
    let device = core
        .declare(bridge::device_spec(PLUGIN, declared).unwrap())
        .unwrap();
    core.adopt(device).unwrap();
    core.grants_mut()
        .grant(OWNER, Scope::All, Privilege::Admin, None);
    let setpoint = CapabilityRef {
        device,
        endpoint: 1,
        capability: SETPOINT,
    };
    let room = CapabilityRef {
        device,
        endpoint: 2,
        capability: ROOM_TEMPERATURE,
    };

    // Nothing is known until the board answers.
    assert_eq!(core.read(&OWNER, &setpoint, 0).unwrap().effective(), None);

    // The shell echoes, answers, and prompts.
    receive(
        &mut instance,
        &mut core,
        &format!("msh />ac json\r\n{STATUS}\r\nmsh />"),
        1_000,
    );
    let state = core.read(&OWNER, &setpoint, 1_000).unwrap();
    assert_eq!(state.effective(), Some(&Value::Float(24.5)));
    assert_eq!(
        state.fidelity,
        Fidelity::Assumed,
        "infrared never reports back"
    );
    let room_state = core.read(&OWNER, &room, 1_000).unwrap();
    assert_eq!(room_state.effective(), Some(&Value::Float(24.6)));
    assert_eq!(room_state.fidelity, Fidelity::Reported);

    for (name, expected) in [
        ("battery-percent", Value::Float(81.0)),
        ("battery-mv", Value::Float(4012.0)),
        ("charge-state", Value::Text("charging".into())),
    ] {
        let battery = CapabilityRef {
            device,
            endpoint: 2,
            capability: CapabilityId::Extension(format!("x.daikin.{name}")),
        };
        let state = core.read(&OWNER, &battery, 1_000).unwrap();
        assert_eq!(state.effective(), Some(&expected));
        assert_eq!(state.fidelity, Fidelity::Reported);
    }

    // A set: grant → audit → ticket → plugin.
    let ticket = core
        .request_set(&OWNER, &setpoint, Value::Float(23.0), 2_000, 5_000)
        .unwrap();
    core.begin_delivery(ticket.command, 2_001).unwrap();
    let outcome = instance
        .on_command(&bridge::command(&ticket, 2_001))
        .unwrap();
    assert!(matches!(outcome.value, Outcome::Accepted));
    assert_eq!(wire.take_lines(), ["ac json"], "fresh send counter");
    receive(&mut instance, &mut core, &format!("{STATUS}\r\n"), 2_010);
    assert_eq!(wire.take_lines(), ["ac temp 23.0"]);

    receive(
        &mut instance,
        &mut core,
        "OK | power=on mode=COOL temp=23.0\r\nOK sent | stale\r\n",
        2_050,
    );
    assert_eq!(wire.take_lines(), ["ac send"]);
    let kinds = |core: &Core| -> Vec<AuditKind> {
        core.audit()
            .records()
            .iter()
            .map(|r| r.entry.kind)
            .collect()
    };
    assert_eq!(
        kinds(&core),
        [AuditKind::ActionRequested],
        "not done until the frame is sent"
    );

    receive(
        &mut instance,
        &mut core,
        "FRAME 11 DA\r\nTX ok: 11 DA\r\nOK sent | temp=23.0\r\n",
        2_600,
    );
    assert_eq!(kinds(&core), [AuditKind::ActionRequested]);
    assert_eq!(wire.take_lines(), ["ac json"], "reads the state back");
    let after = STATUS
        .replace("24.5", "23.0")
        .replace(r#""sends":12"#, r#""sends":13"#);
    receive(&mut instance, &mut core, &format!("{after}\r\n"), 2_610);
    assert_eq!(
        kinds(&core),
        [AuditKind::ActionRequested, AuditKind::ActionSucceeded]
    );
    let state = core.read(&OWNER, &setpoint, 2_610).unwrap();
    assert_eq!(state.effective(), Some(&Value::Float(23.0)));
    assert_eq!(state.desired, None);

    // Another set gets "OK sent" but the counter stays at 13.
    let ticket = core
        .request_set(&OWNER, &setpoint, Value::Float(24.0), 3_000, 5_000)
        .unwrap();
    core.begin_delivery(ticket.command, 3_001).unwrap();
    instance
        .on_command(&bridge::command(&ticket, 3_001))
        .unwrap();
    assert_eq!(wire.take_lines(), ["ac json"]);
    receive(&mut instance, &mut core, &format!("{after}\r\n"), 3_010);
    assert_eq!(wire.take_lines(), ["ac temp 24.0"]);
    receive(&mut instance, &mut core, "OK\r\n", 3_020);
    assert_eq!(wire.take_lines(), ["ac send"]);
    receive(&mut instance, &mut core, "OK sent\r\n", 3_600);
    assert_eq!(wire.take_lines(), ["ac json"]);
    receive(&mut instance, &mut core, &format!("{after}\r\n"), 3_610);
    assert_eq!(
        kinds(&core)[2..],
        [AuditKind::ActionRequested, AuditKind::ActionFailed]
    );
    assert_eq!(
        core.read(&OWNER, &setpoint, 3_610).unwrap().effective(),
        Some(&Value::Float(23.0))
    );

    // The watchdog: no answer to the next poll means the board is gone.
    instance.on_event(&Event::Timer(1)).unwrap();
    assert_eq!(wire.take_lines(), ["ac json"]);
    let applied = instance.on_event(&Event::Timer(2)).unwrap();
    bridge::apply_effects(&mut core, PLUGIN, &applied.value, 6_000);
    let unavailable = applied
        .value
        .iter()
        .any(|effect| matches!(effect, types::Effect::Availability(a) if !a.available));
    assert!(unavailable);

    instance.teardown().unwrap();
}

#[test]
fn a_value_the_remote_cannot_send_is_rejected_by_the_plugin() {
    let runtime = PluginRuntime::new().unwrap();
    let wire = common::Wire::default();
    let mut instance = start(&runtime, &wire);
    instance.init(settings("/dev/ttyACM0")).unwrap();
    wire.take_lines();

    let command = types::Command {
        id: 1,
        device: "remote".to_owned(),
        endpoint: 1,
        capability: bridge::wit_capability_id(&SETPOINT),
        kind: types::CommandKind::Set(types::Value::Number(24.3)),
        ttl_ms: 1_000,
    };
    let outcome = instance.on_command(&command).unwrap();
    assert!(
        matches!(outcome.value, Outcome::Rejected(_)),
        "{:?}",
        outcome.value
    );
    assert!(wire.take_lines().is_empty(), "nothing was written");
}

#[test]
fn a_port_outside_the_manifest_cannot_be_opened() {
    let runtime = PluginRuntime::new().unwrap();
    let wire = common::Wire::default();
    let mut instance = start(&runtime, &wire);
    // The manifest grants /dev/ttyACM0 only.
    let result = instance.init(settings("/dev/ttyUSB9"));
    let Err(CallError::Plugin(error)) = result else {
        panic!("{result:?}")
    };
    assert!(matches!(error.code, ErrorCode::Denied));
    assert!(wire.opened().is_empty(), "the backend was never asked");
}

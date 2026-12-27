//! A deliberately misbehaving plugin. The plugin-host tests load it to prove
//! that the host survives what a plugin can do wrong.
//!
//! `on-event(timer(n))` picks the behaviour:
//!
//! | n | behaviour |
//! |---|-----------|
//! | 1 | loop forever (the epoch deadline must trap it) |
//! | 2 | allocate without bound (the store limit must trap it) |
//! | 3 | open a serial port the manifest does not grant |
//! | 4 | write and read back a `host.kv` key |
//! | 5 | emit an observation through `host.emit`, then trap |
//! | 6 | call `host.emit.extend` with mixed valid/invalid capabilities and observe |
//! | _ | return one observation as an effect |

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod guest {
    use std::hint::black_box;

    wit_bindgen::generate!({ world: "device-plugin", path: "../../wit" });

    use exports::penatia::plugin::plugin::Guest;
    use penatia::plugin::types::{
        Access, CapabilityDecl, CapabilityId, Command, DeviceDecl, Effect, EndpointDecl, Error,
        Event, Fidelity, InitResult, MatterId, Observation, Outcome, PluginConfig, Value,
        ValueType,
    };
    use penatia::plugin::{emit, kv, serial, timer};

    const DEVICE: &str = "fixture";
    const ON_OFF: MatterId = MatterId {
        cluster: 0x0006,
        attribute: 0x0000,
    };

    fn observation(value: Value) -> Observation {
        Observation {
            device: DEVICE.to_owned(),
            endpoint: 1,
            capability: CapabilityId::Matter(ON_OFF),
            value,
            at_unix_ms: None,
        }
    }

    struct Fixture;

    impl Guest for Fixture {
        fn init(config: PluginConfig) -> Result<InitResult, Error> {
            // `arm = n` arms timer n, so a runner test can make the instance
            // misbehave shortly after it starts.
            let arm = config.settings.iter().find(|(key, _)| key == "arm");
            if let Some(n) = arm.and_then(|(_, value)| value.parse().ok()) {
                timer::set(n, 20, false);
            }
            Ok(InitResult {
                devices: vec![DeviceDecl {
                    key: DEVICE.to_owned(),
                    name: "Test fixture".to_owned(),
                    vendor: None,
                    model: None,
                    endpoints: vec![EndpointDecl {
                        number: 1,
                        device_type: None,
                        label: "fixture".to_owned(),
                        capabilities: vec![CapabilityDecl {
                            id: CapabilityId::Matter(ON_OFF),
                            value_type: ValueType::Boolean,
                            access: Access::READABLE | Access::WRITABLE,
                            unit: None,
                            min: None,
                            max: None,
                            fidelity: Fidelity::Reported,
                        }],
                    }],
                }],
            })
        }

        fn on_event(event: Event) -> Result<Vec<Effect>, Error> {
            let Event::Timer(n) = event else {
                return Ok(Vec::new());
            };
            match n {
                1 => {
                    let mut spins = 0u64;
                    loop {
                        spins = black_box(spins.wrapping_add(1));
                    }
                }
                2 => {
                    let mut hoard: Vec<Vec<u8>> = Vec::new();
                    loop {
                        hoard.push(black_box(vec![0xA5; 1 << 20]));
                    }
                }
                3 => {
                    let text = match serial::open("/dev/ttyNOTGRANTED", 115_200) {
                        Ok(_) => "opened".to_owned(),
                        Err(error) => format!("{:?}", error.code),
                    };
                    Ok(vec![Effect::Observe(observation(Value::Text(text)))])
                }
                4 => {
                    kv::set("cursor", b"42")?;
                    let stored = kv::get("cursor")?.unwrap_or_default();
                    let text = String::from_utf8_lossy(&stored).into_owned();
                    Ok(vec![Effect::Observe(observation(Value::Text(text)))])
                }
                5 => {
                    emit::observations(&[observation(Value::Boolean(true))]);
                    panic!("trap after emit");
                }
                6 => {
                    let cap = |id, access| CapabilityDecl {
                        id,
                        value_type: ValueType::Integer,
                        access,
                        unit: None,
                        min: Some(0.0),
                        max: None,
                        fidelity: Fidelity::Reported,
                    };
                    let ro = Access::READABLE | Access::REPORTABLE | Access::NULLABLE;
                    let rw = ro | Access::WRITABLE;
                    let allowed = CapabilityId::Extension("x.fixture.ok".to_owned());
                    emit::extend(
                        DEVICE,
                        1,
                        &[
                            cap(allowed.clone(), ro),
                            cap(CapabilityId::Extension("x.fixture.writable".to_owned()), rw),
                            cap(CapabilityId::Extension("x.other.denied".to_owned()), ro),
                            cap(CapabilityId::Matter(ON_OFF), ro),
                        ],
                    );
                    emit::extend(
                        DEVICE,
                        99,
                        &[cap(
                            CapabilityId::Extension("x.fixture.bad-ep".to_owned()),
                            ro,
                        )],
                    );
                    emit::extend(
                        "other",
                        1,
                        &[cap(
                            CapabilityId::Extension("x.fixture.bad-dev".to_owned()),
                            ro,
                        )],
                    );
                    emit::observations(&[Observation {
                        device: DEVICE.to_owned(),
                        endpoint: 1,
                        capability: allowed,
                        value: Value::Integer(7),
                        at_unix_ms: None,
                    }]);
                    Ok(Vec::new())
                }
                7 => {
                    let ro = Access::READABLE | Access::REPORTABLE | Access::NULLABLE;
                    let rw = ro | Access::WRITABLE;
                    emit::extend(
                        DEVICE,
                        1,
                        &[
                            CapabilityDecl {
                                id: CapabilityId::Extension("x.allowed.ro".into()),
                                value_type: ValueType::Number,
                                access: ro,
                                unit: Some("%".into()),
                                min: Some(0.0),
                                max: Some(100.0),
                                fidelity: Fidelity::Reported,
                            },
                            CapabilityDecl {
                                id: CapabilityId::Extension("x.allowed.rw".into()),
                                value_type: ValueType::Number,
                                access: rw,
                                unit: None,
                                min: None,
                                max: None,
                                fidelity: Fidelity::Reported,
                            },
                            CapabilityDecl {
                                id: CapabilityId::Extension("x.denied.ro".into()),
                                value_type: ValueType::Number,
                                access: ro,
                                unit: None,
                                min: None,
                                max: None,
                                fidelity: Fidelity::Reported,
                            },
                            CapabilityDecl {
                                id: CapabilityId::Matter(MatterId {
                                    cluster: 0x0402,
                                    attribute: 0x0000,
                                }),
                                value_type: ValueType::Number,
                                access: ro,
                                unit: Some("°C".into()),
                                min: None,
                                max: None,
                                fidelity: Fidelity::Reported,
                            },
                        ],
                    );
                    Ok(Vec::new())
                }
                _ => Ok(vec![Effect::Observe(observation(Value::Boolean(true)))]),
            }
        }

        fn on_command(command: Command) -> Result<Outcome, Error> {
            Ok(if command.endpoint == 1 {
                Outcome::Done
            } else {
                Outcome::Rejected("no such endpoint".to_owned())
            })
        }

        fn teardown() -> Result<(), Error> {
            Ok(())
        }
    }

    export!(Fixture);
}

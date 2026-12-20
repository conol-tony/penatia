//! Device → Endpoint → Capability for the daikin-remote board, and the map
//! between capabilities and console commands.
//!
//! | Endpoint | Capability | Matter | Console |
//! |----------|------------|--------|---------|
//! | 1 air conditioner | power | `0x0006/0x0000` On/Off · OnOff | `ac on` / `ac off` |
//! | 1 | cooling set-point, °C | `0x0201/0x0011` Thermostat · OccupiedCoolingSetpoint | `ac temp <18.0–32.0>` |
//! | 1 | mode | `0x0201/0x001C` Thermostat · SystemMode | `ac mode cool\|fan\|dry` |
//! | 1 | fan mode | `0x0202/0x0000` Fan Control · FanMode | `ac fan auto\|1\|3\|5` |
//! | 1 | fan speed 1–5 | `0x0202/0x0006` Fan Control · SpeedSetting | `ac fan <1–5>` |
//! | 1 | swing | `0x0202/0x0008` Fan Control · RockSetting | `ac swing h on\|off`, `ac swing v on\|off` |
//! | 1 | quiet fan | `x.daikin.fan-quiet` | `ac fan quiet` / `ac fan auto` |
//! | 1 | Powerful | `x.daikin.powerful` | `ac powerful on\|off` |
//! | 1 | Econo | `x.daikin.econo` | `ac econo on\|off` |
//! | 1 | outdoor-unit quiet | `x.daikin.outdoor-quiet` | `ac quiet on\|off` |
//! | 1 | Intelligent Eye | `x.daikin.intelligent-eye` | `ac sensor on\|off` |
//! | 1 | Comfort airflow | `x.daikin.comfort-airflow` | `ac comfort on\|off` |
//! | 2 room sensor | temperature, °C | `0x0402/0x0000` Temperature Measurement · MeasuredValue | `ac json` → `tempC` |
//! | 2 | humidity, % | `0x0405/0x0000` Relative Humidity Measurement · MeasuredValue | `ac json` → `rh` |
//! | 2 | pressure, hPa | `0x0403/0x0000` Pressure Measurement · MeasuredValue | `ac json` → `hPa` |
//! | 2 | battery estimate, % | `x.daikin.battery-percent` | `batteryPercent` |
//! | 2 | battery voltage, mV | `x.daikin.battery-mv` | `vbatMv` |
//! | 2 | charger state | `x.daikin.charge-state` | `chargeState` |
//!
//! Endpoint 1 is **assumed** state: infrared is one-way, the air conditioner
//! never answers, and `ac json` returns what the remote last set — not what
//! the unit is doing. Someone using the original remote makes it wrong.
//! Endpoint 2 is **reported**: the BME280 really measures (the board, not the
//! room — it reads a few degrees warm; see the firmware README).

use crate::protocol::Status;

/// A capability type: Matter cluster + attribute, or an `x.daikin.*` extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cap {
    Matter { cluster: u32, attribute: u32 },
    Extension(&'static str),
}

const fn matter(cluster: u32, attribute: u32) -> Cap {
    Cap::Matter { cluster, attribute }
}

pub const ON_OFF: Cap = matter(0x0006, 0x0000);
pub const COOLING_SETPOINT: Cap = matter(0x0201, 0x0011);
pub const SYSTEM_MODE: Cap = matter(0x0201, 0x001C);
pub const FAN_MODE: Cap = matter(0x0202, 0x0000);
pub const FAN_SPEED: Cap = matter(0x0202, 0x0006);
pub const ROCK_SETTING: Cap = matter(0x0202, 0x0008);
pub const TEMPERATURE: Cap = matter(0x0402, 0x0000);
pub const PRESSURE: Cap = matter(0x0403, 0x0000);
pub const HUMIDITY: Cap = matter(0x0405, 0x0000);
pub const BATTERY_PERCENT: Cap = Cap::Extension("x.daikin.battery-percent");
pub const BATTERY_MV: Cap = Cap::Extension("x.daikin.battery-mv");
pub const CHARGE_STATE: Cap = Cap::Extension("x.daikin.charge-state");
pub const FAN_QUIET: Cap = Cap::Extension("x.daikin.fan-quiet");
pub const POWERFUL: Cap = Cap::Extension("x.daikin.powerful");
pub const ECONO: Cap = Cap::Extension("x.daikin.econo");
pub const OUTDOOR_QUIET: Cap = Cap::Extension("x.daikin.outdoor-quiet");
pub const INTELLIGENT_EYE: Cap = Cap::Extension("x.daikin.intelligent-eye");
pub const COMFORT_AIRFLOW: Cap = Cap::Extension("x.daikin.comfort-airflow");

/// The `x.daikin.*` on/off features and their console words.
const FEATURES: [(Cap, &str); 5] = [
    (POWERFUL, "powerful"),
    (ECONO, "econo"),
    (OUTDOOR_QUIET, "quiet"),
    (INTELLIGENT_EYE, "sensor"),
    (COMFORT_AIRFLOW, "comfort"),
];

/// Matter Thermostat SystemMode values this remote can send.
pub mod system_mode {
    pub const COOL: i64 = 3;
    pub const FAN_ONLY: i64 = 7;
    pub const DRY: i64 = 8;
}

/// Matter Fan Control FanMode values.
pub mod fan_mode {
    pub const LOW: i64 = 1;
    pub const MEDIUM: i64 = 2;
    pub const HIGH: i64 = 3;
    pub const AUTO: i64 = 5;
}

/// Matter Fan Control RockSetting bits.
pub mod rock {
    pub const LEFT_RIGHT: i64 = 0b01;
    pub const UP_DOWN: i64 = 0b10;
}

pub const AC_ENDPOINT: u16 = 1;
pub const SENSOR_ENDPOINT: u16 = 2;
/// Matter Device Type ids, used as UI profiles.
pub const ROOM_AIR_CONDITIONER: u32 = 0x0072;
pub const TEMPERATURE_SENSOR: u32 = 0x0302;

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Int,
    Num,
    Text,
}

/// One declared capability.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decl {
    pub cap: Cap,
    pub kind: Kind,
    pub writable: bool,
    pub nullable: bool,
    pub unit: Option<&'static str>,
    pub range: Option<(f64, f64)>,
    /// `false`: assumed, nothing reports back.
    pub reported: bool,
}

const fn control(cap: Cap, kind: Kind, range: Option<(f64, f64)>) -> Decl {
    Decl {
        cap,
        kind,
        writable: true,
        nullable: false,
        unit: None,
        range,
        reported: false,
    }
}

const fn measurement(cap: Cap, unit: &'static str, range: (f64, f64)) -> Decl {
    Decl {
        cap,
        kind: Kind::Num,
        writable: false,
        nullable: true,
        unit: Some(unit),
        range: Some(range),
        reported: true,
    }
}

/// Endpoint 1: the air conditioner, as the remote believes it to be.
pub fn air_conditioner() -> Vec<Decl> {
    let mut decls = vec![
        control(ON_OFF, Kind::Bool, None),
        Decl {
            unit: Some("°C"),
            ..control(COOLING_SETPOINT, Kind::Num, Some((18.0, 32.0)))
        },
        control(SYSTEM_MODE, Kind::Int, Some((3.0, 8.0))),
        control(FAN_MODE, Kind::Int, Some((1.0, 5.0))),
        // Null while the fan is on auto or quiet.
        Decl {
            nullable: true,
            ..control(FAN_SPEED, Kind::Int, Some((1.0, 5.0)))
        },
        control(ROCK_SETTING, Kind::Int, Some((0.0, 3.0))),
        control(FAN_QUIET, Kind::Bool, None),
    ];
    decls.extend(
        FEATURES
            .iter()
            .map(|(cap, _)| control(*cap, Kind::Bool, None)),
    );
    decls
}

/// Endpoint 2 reports BME280 readings and the SF32 remote battery.
pub fn room_sensor() -> Vec<Decl> {
    vec![
        measurement(TEMPERATURE, "°C", (-40.0, 85.0)),
        measurement(HUMIDITY, "%", (0.0, 100.0)),
        measurement(PRESSURE, "hPa", (300.0, 1100.0)),
        measurement(BATTERY_PERCENT, "%", (0.0, 100.0)),
        measurement(BATTERY_MV, "mV", (0.0, 5000.0)),
        Decl {
            cap: CHARGE_STATE,
            kind: Kind::Text,
            writable: false,
            nullable: true,
            unit: None,
            range: None,
            reported: true,
        },
    ]
}

/// The console lines that make `cap` hold `value`, without the trailing
/// `ac send`. `Err` explains a value the remote cannot express.
pub fn command_lines(cap: Cap, value: &Val) -> Result<Vec<String>, String> {
    let on_off = |flag: bool| if flag { "on" } else { "off" };
    let line = |text: String| Ok(vec![text]);
    match (cap, value) {
        (ON_OFF, Val::Bool(on)) => line(format!("ac {}", on_off(*on))),
        (COOLING_SETPOINT, Val::Num(_) | Val::Int(_)) => {
            let celsius = match value {
                Val::Num(n) => *n,
                #[allow(clippy::cast_precision_loss)]
                Val::Int(i) => *i as f64,
                Val::Null | Val::Bool(_) | Val::Text(_) => f64::NAN,
            };
            let halves = celsius * 2.0;
            if !(18.0..=32.0).contains(&celsius) || halves.fract() != 0.0 {
                return Err(format!(
                    "set-point {celsius} is not 18.0–32.0 °C in 0.5 °C steps"
                ));
            }
            line(format!("ac temp {celsius:.1}"))
        }
        (SYSTEM_MODE, Val::Int(mode)) => match *mode {
            system_mode::COOL => line("ac mode cool".into()),
            system_mode::FAN_ONLY => line("ac mode fan".into()),
            system_mode::DRY => line("ac mode dry".into()),
            0 => Err("SystemMode Off is the On/Off capability on this device".into()),
            other => Err(format!(
                "this cooling-only remote has no SystemMode {other}"
            )),
        },
        (FAN_MODE, Val::Int(mode)) => match *mode {
            fan_mode::LOW => line("ac fan 1".into()),
            fan_mode::MEDIUM => line("ac fan 3".into()),
            fan_mode::HIGH => line("ac fan 5".into()),
            fan_mode::AUTO => line("ac fan auto".into()),
            other => Err(format!("FanMode {other} is not Low, Medium, High or Auto")),
        },
        (FAN_SPEED, Val::Int(speed @ 1..=5)) => line(format!("ac fan {speed}")),
        (FAN_SPEED, Val::Null) => line("ac fan auto".into()),
        (ROCK_SETTING, Val::Int(bits @ 0..=3)) => Ok(vec![
            format!("ac swing h {}", on_off(bits & rock::LEFT_RIGHT != 0)),
            format!("ac swing v {}", on_off(bits & rock::UP_DOWN != 0)),
        ]),
        (FAN_QUIET, Val::Bool(quiet)) => {
            line(format!("ac fan {}", if *quiet { "quiet" } else { "auto" }))
        }
        (cap, Val::Bool(on)) => match FEATURES.iter().find(|(feature, _)| *feature == cap) {
            Some((_, word)) => line(format!("ac {word} {}", on_off(*on))),
            None => Err("not a writable capability of this device".into()),
        },
        _ => Err("wrong value type or range for this capability".into()),
    }
}

/// Every capability value a status object carries: `(endpoint, cap, value)`.
/// A field the remote reports in a form this map does not know (a heat-pump
/// build's `HEAT`) is left out rather than guessed.
pub fn observations(status: &Status, with_sensor: bool) -> Vec<(u16, Cap, Val)> {
    let mut out = vec![
        (AC_ENDPOINT, ON_OFF, Val::Bool(status.power)),
        (AC_ENDPOINT, COOLING_SETPOINT, Val::Num(status.temp)),
    ];
    let mode = match status.mode.to_ascii_uppercase().as_str() {
        "COOL" => Some(system_mode::COOL),
        "FAN" => Some(system_mode::FAN_ONLY),
        "DRY" => Some(system_mode::DRY),
        _ => None,
    };
    if let Some(mode) = mode {
        out.push((AC_ENDPOINT, SYSTEM_MODE, Val::Int(mode)));
    }

    let fan = status.fan.to_ascii_uppercase();
    let speed = fan
        .parse::<i64>()
        .ok()
        .filter(|speed| (1..=5).contains(speed));
    if speed.is_some() || fan == "AUTO" || fan == "QUIET" {
        let fan_mode = match speed {
            Some(1 | 2) => fan_mode::LOW,
            Some(3) => fan_mode::MEDIUM,
            Some(_) => fan_mode::HIGH,
            // The quiet fan is the indoor unit's lowest speed.
            None if fan == "QUIET" => fan_mode::LOW,
            None => fan_mode::AUTO,
        };
        out.push((AC_ENDPOINT, FAN_MODE, Val::Int(fan_mode)));
        out.push((AC_ENDPOINT, FAN_SPEED, speed.map_or(Val::Null, Val::Int)));
        out.push((AC_ENDPOINT, FAN_QUIET, Val::Bool(fan == "QUIET")));
    }

    let rock_bits =
        i64::from(status.swing_h) * rock::LEFT_RIGHT + i64::from(status.swing_v) * rock::UP_DOWN;
    out.push((AC_ENDPOINT, ROCK_SETTING, Val::Int(rock_bits)));
    for (cap, flag) in [
        (POWERFUL, status.powerful),
        (ECONO, status.econo),
        (OUTDOOR_QUIET, status.quiet),
        (INTELLIGENT_EYE, status.sensor),
        (COMFORT_AIRFLOW, status.comfort),
    ] {
        out.push((AC_ENDPOINT, cap, Val::Bool(flag)));
    }

    if with_sensor {
        let reading = |value: Option<f64>| value.map_or(Val::Null, Val::Num);
        out.push((SENSOR_ENDPOINT, TEMPERATURE, reading(status.temp_c)));
        out.push((SENSOR_ENDPOINT, HUMIDITY, reading(status.rh)));
        out.push((SENSOR_ENDPOINT, PRESSURE, reading(status.hpa)));
        let percent = status.battery_percent.filter(|p| *p <= 100);
        let voltage = status.vbat_mv.filter(|mv| (0..=5000).contains(mv));
        out.push((
            SENSOR_ENDPOINT,
            BATTERY_PERCENT,
            reading(percent.map(f64::from)),
        ));
        out.push((SENSOR_ENDPOINT, BATTERY_MV, reading(voltage.map(f64::from))));
        out.push((
            SENSOR_ENDPOINT,
            CHARGE_STATE,
            status.charge_state.clone().map_or(Val::Null, Val::Text),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Reply, parse_line};

    fn lines(cap: Cap, value: Val) -> Vec<String> {
        command_lines(cap, &value).unwrap()
    }

    #[test]
    fn capabilities_map_to_console_commands() {
        assert_eq!(lines(ON_OFF, Val::Bool(true)), ["ac on"]);
        assert_eq!(lines(ON_OFF, Val::Bool(false)), ["ac off"]);
        assert_eq!(lines(COOLING_SETPOINT, Val::Num(24.5)), ["ac temp 24.5"]);
        assert_eq!(lines(COOLING_SETPOINT, Val::Int(18)), ["ac temp 18.0"]);
        assert_eq!(
            lines(SYSTEM_MODE, Val::Int(system_mode::DRY)),
            ["ac mode dry"]
        );
        assert_eq!(
            lines(SYSTEM_MODE, Val::Int(system_mode::FAN_ONLY)),
            ["ac mode fan"]
        );
        assert_eq!(lines(FAN_MODE, Val::Int(fan_mode::AUTO)), ["ac fan auto"]);
        assert_eq!(lines(FAN_MODE, Val::Int(fan_mode::MEDIUM)), ["ac fan 3"]);
        assert_eq!(lines(FAN_SPEED, Val::Int(4)), ["ac fan 4"]);
        assert_eq!(lines(FAN_QUIET, Val::Bool(true)), ["ac fan quiet"]);
        assert_eq!(
            lines(ROCK_SETTING, Val::Int(2)),
            ["ac swing h off", "ac swing v on"]
        );
        assert_eq!(
            lines(ROCK_SETTING, Val::Int(3)),
            ["ac swing h on", "ac swing v on"]
        );
        assert_eq!(lines(POWERFUL, Val::Bool(true)), ["ac powerful on"]);
        assert_eq!(lines(OUTDOOR_QUIET, Val::Bool(false)), ["ac quiet off"]);
        assert_eq!(lines(INTELLIGENT_EYE, Val::Bool(true)), ["ac sensor on"]);
    }

    #[test]
    fn values_the_remote_cannot_express_are_refused() {
        for (cap, value) in [
            (COOLING_SETPOINT, Val::Num(17.5)),
            (COOLING_SETPOINT, Val::Num(32.5)),
            (COOLING_SETPOINT, Val::Num(24.3)),
            (SYSTEM_MODE, Val::Int(4)), // Heat: this is the cooling-only remote
            (SYSTEM_MODE, Val::Int(0)),
            (FAN_MODE, Val::Int(4)),
            (FAN_SPEED, Val::Int(6)),
            (ROCK_SETTING, Val::Int(4)),
            (ON_OFF, Val::Int(1)),
            (TEMPERATURE, Val::Num(20.0)), // read-only
        ] {
            assert!(command_lines(cap, &value).is_err(), "{cap:?} {value:?}");
        }
    }

    #[test]
    fn a_status_object_becomes_observations() {
        let Some(Reply::Status(status)) = parse_line(crate::protocol::tests::SF32_JSON) else {
            panic!()
        };
        let observed = observations(&status, true);
        let get = |endpoint, cap| {
            observed
                .iter()
                .find(|(e, c, _)| (*e, *c) == (endpoint, cap))
                .map(|(.., v)| v.clone())
        };
        assert_eq!(get(1, ON_OFF), Some(Val::Bool(true)));
        assert_eq!(get(1, COOLING_SETPOINT), Some(Val::Num(24.5)));
        assert_eq!(get(1, SYSTEM_MODE), Some(Val::Int(system_mode::COOL)));
        assert_eq!(get(1, FAN_MODE), Some(Val::Int(fan_mode::AUTO)));
        assert_eq!(get(1, FAN_SPEED), Some(Val::Null));
        assert_eq!(get(1, ROCK_SETTING), Some(Val::Int(rock::UP_DOWN)));
        assert_eq!(get(2, TEMPERATURE), Some(Val::Num(24.6)));
        assert_eq!(get(2, HUMIDITY), Some(Val::Num(55.2)));
        assert_eq!(get(2, PRESSURE), Some(Val::Num(1008.3)));
        assert_eq!(get(2, BATTERY_PERCENT), Some(Val::Num(81.0)));
        assert_eq!(get(2, BATTERY_MV), Some(Val::Num(4012.0)));
        assert_eq!(get(2, CHARGE_STATE), Some(Val::Text("charging".into())));

        assert!(
            observations(&status, false)
                .iter()
                .all(|(endpoint, ..)| *endpoint == 1)
        );
    }

    #[test]
    fn missing_battery_readings_do_not_turn_into_zeroes() {
        let json = crate::protocol::tests::SF32_JSON.replace(
            r#""vbatMv":4012,"batteryPercent":81,"chargeState":"charging","#,
            r#""vbatMv":-1,"#,
        );
        let Some(Reply::Status(status)) = parse_line(&json) else {
            panic!()
        };
        let readings = observations(&status, true);
        for cap in [BATTERY_MV, BATTERY_PERCENT, CHARGE_STATE] {
            assert!(readings.contains(&(SENSOR_ENDPOINT, cap, Val::Null)));
        }
    }

    #[test]
    fn every_observed_capability_is_declared() {
        let Some(Reply::Status(status)) = parse_line(crate::protocol::tests::SF32_JSON) else {
            panic!()
        };
        let declared: Vec<(u16, Cap)> = air_conditioner()
            .iter()
            .map(|d| (AC_ENDPOINT, d.cap))
            .chain(room_sensor().iter().map(|d| (SENSOR_ENDPOINT, d.cap)))
            .collect();
        for (endpoint, cap, _) in observations(&status, true) {
            assert!(
                declared.contains(&(endpoint, cap)),
                "{cap:?} is observed but not declared"
            );
        }
        assert_eq!(declared.len(), observations(&status, true).len());
    }

    #[test]
    fn an_unknown_mode_is_left_out_not_guessed() {
        let json = crate::protocol::tests::SF32_JSON.replace("COOL", "HEAT");
        let Some(Reply::Status(status)) = parse_line(&json) else {
            panic!()
        };
        assert!(
            observations(&status, false)
                .iter()
                .all(|(_, cap, _)| *cap != SYSTEM_MODE)
        );
    }
}

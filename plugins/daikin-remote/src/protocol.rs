//! The daikin-remote serial console.
//!
//! One command per line, `\n`-terminated. Replies, as printed by the firmware
//! (`sf32/src/ac_cmd.c`, `esp32/src/commands.cpp`):
//!
//! | sent | reply |
//! |------|-------|
//! | `ac json` | one line holding a JSON object |
//! | a state change (`ac on`, `ac temp 24.5`, …) | `OK … \| <status>` or `ERR <reason>` |
//! | `ac send` | `OK sent \| <status>`, `WARN sent, IR LED power not ok \| …` or `ERR IR transmitter not ready` |
//!
//! The SF32 console is an RT-Thread shell: it echoes input, prints a `msh />`
//! prompt and interleaves log lines (`FRAME …`, `TX ok: …`, `ir_tx: …`,
//! charger state changes). Everything that is not one of the replies above is
//! noise and is skipped.

use serde::Deserialize;

/// Longest line the parser keeps. `ac json` is under 500 bytes.
const MAX_LINE: usize = 2048;

/// The board's state, from `ac json`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Status {
    pub power: bool,
    /// `DRY`, `COOL`, `FAN` (and `AUTO`, `HEAT` on a heat-pump build).
    pub mode: String,
    /// Set-point in °C.
    pub temp: f64,
    /// `AUTO`, `QUIET`, `1`..`5`.
    pub fan: String,
    #[serde(rename = "swingV")]
    pub swing_v: bool,
    #[serde(rename = "swingH")]
    pub swing_h: bool,
    pub powerful: bool,
    pub econo: bool,
    /// Outdoor-unit quiet — not the `QUIET` fan speed.
    pub quiet: bool,
    /// Intelligent Eye.
    pub sensor: bool,
    pub comfort: bool,
    /// Number of frames transmitted, when the firmware exposes it.
    pub sends: Option<u32>,
    /// BME280 readings: absent on the ESP32 build, `null` when there is no
    /// recent sample.
    #[serde(rename = "tempC", default)]
    pub temp_c: Option<f64>,
    #[serde(default)]
    pub rh: Option<f64>,
    #[serde(rename = "hPa", default)]
    pub hpa: Option<f64>,
    /// Battery readings are optional on earlier SF32 firmware.
    #[serde(rename = "vbatMv", default)]
    pub vbat_mv: Option<i32>,
    #[serde(rename = "batteryPercent", default)]
    pub battery_percent: Option<u8>,
    #[serde(rename = "chargeState", default)]
    pub charge_state: Option<String>,
}

/// A line that means something.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Status(Box<Status>),
    Ok,
    Sent,
    /// `ERR <reason>`, or the `WARN sent` case: the frame was clocked out but
    /// the IR LED had no power, so nothing reached the unit.
    Failed(String),
}

/// Classify one console line. `None` is noise.
pub fn parse_line(line: &str) -> Option<Reply> {
    let line = line.trim();
    // The shell prompt can share a line with output.
    let line = line
        .rsplit_once("msh />")
        .map_or(line, |(_, rest)| rest)
        .trim();
    if line.starts_with('{') {
        return serde_json::from_str(line)
            .ok()
            .map(|status| Reply::Status(Box::new(status)));
    }
    if line == "OK sent" || line.starts_with("OK sent |") {
        return Some(Reply::Sent);
    }
    if line == "OK" || line.starts_with("OK ") {
        return Some(Reply::Ok);
    }
    if let Some(reason) = line.strip_prefix("ERR ") {
        return Some(Reply::Failed(reason.to_owned()));
    }
    if line.starts_with("WARN sent") {
        return Some(Reply::Failed("IR LED power not ok".to_owned()));
    }
    None
}

/// Splits the byte stream into lines. Serial reads arrive in arbitrary chunks.
#[derive(Debug, Default)]
pub struct LineBuffer {
    pending: Vec<u8>,
    /// Skip the rest of an oversized or stale line.
    skipping: bool,
}

impl LineBuffer {
    /// A reply that already started cannot belong to the next write.
    /// Preserve a possibly split shell prompt: it has no trailing newline.
    pub fn before_write(&mut self) {
        if !b"msh />".starts_with(self.pending.trim_ascii()) {
            self.skipping = true;
        }
    }

    /// Feed bytes; get back every line they completed.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                if !self.skipping {
                    lines.push(String::from_utf8_lossy(&self.pending).trim().to_owned());
                }
                self.pending.clear();
                self.skipping = false;
            } else if self.pending.len() < MAX_LINE {
                self.pending.push(byte);
            } else {
                self.skipping = true;
            }
        }
        lines.retain(|line| !line.is_empty());
        lines
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `ac json` on the SF32 build, as `ac_ctrl_json()` formats it.
    pub(crate) const SF32_JSON: &str = r#"{"power":true,"mode":"COOL","temp":24.5,"fan":"AUTO","swingV":true,"swingH":false,"powerful":false,"econo":false,"quiet":false,"sensor":false,"comfort":false,"onTimer":null,"offTimer":null,"clock":"13:45","day":6,"autosend":true,"sends":12,"irPower":"ok","vbatMv":4012,"batteryPercent":81,"chargeState":"charging","charger":"charging","tempC":24.6,"rh":55.2,"hPa":1008.3,"envStatus":"ok","envAgeS":3}"#;

    #[test]
    fn parses_the_sf32_status_object() {
        let Some(Reply::Status(status)) = parse_line(SF32_JSON) else {
            panic!("not a status line");
        };
        assert!(status.power);
        assert_eq!(status.sends, Some(12));
        assert_eq!(status.mode, "COOL");
        assert_eq!(status.temp, 24.5);
        assert_eq!(status.fan, "AUTO");
        assert!(status.swing_v && !status.swing_h);
        assert_eq!(
            (status.temp_c, status.rh, status.hpa),
            (Some(24.6), Some(55.2), Some(1008.3))
        );
    }

    #[test]
    fn a_missing_or_null_room_sensor_is_none() {
        let no_sample = SF32_JSON
            .replace("\"tempC\":24.6", "\"tempC\":null")
            .replace("\"rh\":55.2", "\"rh\":null")
            .replace("\"hPa\":1008.3", "\"hPa\":null");
        let Some(Reply::Status(status)) = parse_line(&no_sample) else {
            panic!()
        };
        assert_eq!((status.temp_c, status.rh, status.hpa), (None, None, None));

        // The ESP32 build has no sensor fields at all.
        let esp32 = r#"{"power":false,"mode":"DRY","temp":25.0,"fan":"3","swingV":false,"swingH":false,"powerful":false,"econo":true,"quiet":false,"sensor":false,"comfort":false}"#;
        let Some(Reply::Status(status)) = parse_line(esp32) else {
            panic!()
        };
        assert_eq!(status.temp_c, None);
        assert!(status.econo);
    }

    #[test]
    fn classifies_acknowledgements() {
        let ok = "OK | power=on mode=COOL temp=24.5 fan=AUTO swingV=on";
        assert_eq!(parse_line(ok), Some(Reply::Ok));
        assert_eq!(
            parse_line("OK sent | power=on mode=COOL"),
            Some(Reply::Sent)
        );
        assert_eq!(parse_line("OK power | power=on"), Some(Reply::Ok));
        assert_eq!(
            parse_line("ERR temp must be 18..32\r"),
            Some(Reply::Failed("temp must be 18..32".into()))
        );
        assert_eq!(
            parse_line("WARN sent, IR LED power not ok | power=on"),
            Some(Reply::Failed("IR LED power not ok".into()))
        );
    }

    #[test]
    fn shell_noise_is_skipped() {
        for noise in [
            "msh />ac json",
            "msh />",
            "FRAME 11 DA 27 00 C5 10 00 E7",
            "TX ok: 11 DA 27",
            "ir_tx: 584 edges, 461010 us expected, 461010 us DWT, 461029 us LXT",
            "WARN frame checksums/headers invalid, sending anyway",
            "OKAY",
            "{not json",
        ] {
            assert_eq!(parse_line(noise), None, "{noise}");
        }
        // A reply behind a prompt on the same line still counts.
        assert_eq!(parse_line("msh />OK | power=on"), Some(Reply::Ok));
    }

    #[test]
    fn lines_are_reassembled_from_arbitrary_chunks() {
        let mut buffer = LineBuffer::default();
        assert!(buffer.push(b"msh />ac js").is_empty());
        assert_eq!(buffer.push(b"on\r\nOK | po"), ["msh />ac json"]);
        assert_eq!(
            buffer.push(b"wer=on\r\n\r\nERR x\n"),
            ["OK | power=on", "ERR x"]
        );
    }

    #[test]
    fn an_overlong_line_is_dropped_whole() {
        let mut buffer = LineBuffer::default();
        assert!(buffer.push(&[b'x'; 3 * MAX_LINE]).is_empty());
        assert_eq!(buffer.push(b"tail\nOK\n"), ["OK"]);
    }
}

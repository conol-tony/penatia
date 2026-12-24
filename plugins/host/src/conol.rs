//! Conol session counts (RFC 0004): the second record on a host's P1 session.
//!
//! `{"conol":{"v":1,"e":[slot,slot,slot]}}`, where a slot is `null`,
//! `[role,state]` or `[role,"ok",[six working counts],waiting,idle]`.
use serde_json::Value;

/// Wire order of the working counts. Keep existing indices stable.
pub const HARNESSES: [&str; 6] = ["claude", "codex", "cursor", "opencode", "agy", "other"];
pub const ROLES: [&str; 6] = ["default", "prod", "staging", "dev", "test", "other"];
pub const SLOTS: usize = 3;

const OK: &str = "ok";
const OFFLINE: &str = "offline";
/// Configured, but its numbers are not known.
const UNKNOWN: [&str; 4] = ["missing", "unknown", "stale", "invalid"];
const MAX_COUNT: u64 = 9_999;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub working: [u32; HARNESSES.len()],
    pub waiting: u32,
    pub idle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub role: &'static str,
    pub state: &'static str,
    /// Present exactly when `state` is `ok`.
    pub counts: Option<Counts>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConolReportV1 {
    pub slots: [Option<Slot>; SLOTS],
}

/// The record, when its top level carries a `conol` key. Such a record never
/// reaches the host parser, valid or not.
pub fn envelope(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(|record| record.get("conol").is_some())
}

impl ConolReportV1 {
    pub fn decode(record: &Value) -> Option<Self> {
        let root = record.as_object().filter(|o| o.len() == 1)?;
        let body = root.get("conol")?.as_object().filter(|o| o.len() == 2)?;
        if body.get("v")?.as_u64() != Some(1) {
            return None;
        }
        let [a, b, c] = body.get("e")?.as_array()?.as_slice() else {
            return None;
        };
        let slots = [slot(a)?, slot(b)?, slot(c)?];
        let roles: Vec<_> = slots.iter().flatten().map(|s| s.role).collect();
        let unique = roles
            .iter()
            .enumerate()
            .all(|(i, r)| !roles[..i].contains(r));
        unique.then_some(Self { slots })
    }

    /// Combined counts over every configured slot. A stopped engine adds zero.
    /// One slot with unknown numbers makes every total unknown.
    pub fn totals(&self) -> Option<Counts> {
        let mut configured = self.slots.iter().flatten().peekable();
        configured.peek()?;
        let mut total = Counts {
            working: [0; HARNESSES.len()],
            waiting: 0,
            idle: 0,
        };
        for slot in configured {
            match slot.counts {
                Some(counts) => {
                    for (sum, n) in total.working.iter_mut().zip(counts.working) {
                        *sum += n;
                    }
                    total.waiting += counts.waiting;
                    total.idle += counts.idle;
                }
                None if slot.state == OFFLINE => {}
                None => return None,
            }
        }
        Some(total)
    }
}

/// `None` is malformed; `Some(None)` is a slot nobody configured.
fn slot(value: &Value) -> Option<Option<Slot>> {
    if value.is_null() {
        return Some(None);
    }
    let (role, state, counts) = match value.as_array()?.as_slice() {
        [role, state] => {
            let state = known(state, &UNKNOWN).or_else(|| known(state, &[OFFLINE]))?;
            (role, state, None)
        }
        [role, state, working, waiting, idle] => {
            let state = known(state, &[OK])?;
            let cells: Option<Vec<u32>> = working.as_array()?.iter().map(count).collect();
            let counts = Counts {
                working: cells?.try_into().ok()?,
                waiting: count(waiting)?,
                idle: count(idle)?,
            };
            (role, state, Some(counts))
        }
        _ => return None,
    };
    Some(Some(Slot {
        role: known(role, &ROLES)?,
        state,
        counts,
    }))
}

fn known(value: &Value, codes: &[&'static str]) -> Option<&'static str> {
    let text = value.as_str()?;
    codes.iter().copied().find(|code| *code == text)
}

fn count(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .filter(|n| *n <= MAX_COUNT)
        .and_then(|n| u32::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(e: &str) -> Option<ConolReportV1> {
        let line = format!(r#"{{"conol":{{"v":1,"e":{e}}}}}"#);
        ConolReportV1::decode(&envelope(line.as_bytes()).unwrap())
    }

    #[test]
    fn decodes_the_rfc_example() {
        let r = slots(r#"[["prod","ok",[1,2,0,0,0,0],1,4],["staging","offline"],null]"#).unwrap();
        let counts = Counts {
            working: [1, 2, 0, 0, 0, 0],
            waiting: 1,
            idle: 4,
        };
        let [Some(prod), Some(staging), None] = r.slots else {
            panic!("{r:?}")
        };
        assert_eq!((prod.role, prod.state), ("prod", "ok"));
        assert_eq!(prod.counts, Some(counts));
        assert_eq!((staging.role, staging.state), ("staging", "offline"));
        assert_eq!(r.totals(), Some(counts), "a stopped engine adds zero");
    }

    #[test]
    fn totals_need_every_configured_slot() {
        let two =
            slots(r#"[["prod","ok",[1,2,0,0,0,0],1,4],null,["dev","ok",[1,0,0,0,0,9999],2,3]]"#);
        let sum = two.unwrap().totals().unwrap();
        assert_eq!(sum.working, [2, 2, 0, 0, 0, 9999]);
        assert_eq!((sum.waiting, sum.idle), (3, 7));
        for state in UNKNOWN {
            let r = slots(&format!(
                r#"[["prod","ok",[3,0,0,0,0,0],0,0],["staging","{state}"],null]"#
            ));
            assert_eq!(r.unwrap().totals(), None, "{state}");
        }
        let stopped = slots(r#"[["prod","offline"],null,null]"#).unwrap();
        assert_eq!(stopped.totals().unwrap().working, [0; 6]);
        assert_eq!(slots("[null,null,null]").unwrap().totals(), None);
    }

    #[test]
    fn accepts_the_largest_record() {
        let full = "[9999,9999,9999,9999,9999,9999],9999,9999";
        let r = slots(&format!(
            r#"[["default","ok",{full}],["staging","ok",{full}],["other","ok",{full}]]"#
        ));
        assert_eq!(r.unwrap().totals().unwrap().waiting, 29_997);
    }

    #[test]
    fn rejects_anything_but_the_exact_shape() {
        for e in [
            "[]",
            "[null,null]",
            "[null,null,null,null]",
            r#"[["prod"],null,null]"#,
            r#"[["prod","ok"],null,null]"#,
            r#"[["prod","resting"],null,null]"#,
            r#"[["production","offline"],null,null]"#,
            r#"[["prod","offline",[0,0,0,0,0,0],0,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0],0,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,0,0],0,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,0],0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,10000],0,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,0],10000,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,0],0,-1],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,0],1.0,0],null,null]"#,
            r#"[["prod","ok",[0,0,0,0,0,null],0,0],null,null]"#,
            r#"[["prod","offline"],["prod","missing"],null]"#,
            r#"[{"role":"prod"},null,null]"#,
        ] {
            assert_eq!(slots(e), None, "{e}");
        }
        for line in [
            r#"{"conol":null}"#,
            r#"{"conol":[1,[null,null,null]]}"#,
            r#"{"conol":{"e":[null,null,null]}}"#,
            r#"{"conol":{"v":2,"e":[null,null,null]}}"#,
            r#"{"conol":{"v":"1","e":[null,null,null]}}"#,
            r#"{"conol":{"v":1,"e":[null,null,null],"x":0}}"#,
            r#"{"conol":{"v":1,"e":[null,null,null]},"cpu":1}"#,
        ] {
            let record = envelope(line.as_bytes()).expect("branches on the key");
            assert_eq!(ConolReportV1::decode(&record), None, "{line}");
        }
    }

    #[test]
    fn only_a_top_level_key_is_an_envelope() {
        for line in ["{}", "[]", r#"["conol"]"#, r#"{"cpu":{"conol":1}}"#, "{"] {
            assert!(envelope(line.as_bytes()).is_none(), "{line}");
        }
    }
}

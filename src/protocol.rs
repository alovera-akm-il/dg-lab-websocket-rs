//! V4 device messages: the requests the controller sends and the events it reads.
//! Field names and action numbers are from `dglab-kit` (docs/RESEARCH.md, section 4).

use serde_json::{Map, Value, json};

use crate::model::Ch;

/// `device.op` action types.
pub const ACT_PULSE: u8 = 0;
pub const ACT_ADD_INTENSITY: u8 = 3;
pub const ACT_TEMP_INTENSITY: u8 = 4;
pub const ACT_SET_INTENSITY: u8 = 7;

/// The device types this program drives.
pub const COYOTE_3: &str = "COYOTE_030";
pub const COYOTE_2: &str = "COYOTE_020";

/// A request frame: `{ t: "req", reqId, m, data }`.
pub fn request(req_id: &str, method: &str, data: Option<Value>) -> Value {
    let mut r = json!({ "t": "req", "reqId": req_id, "m": method });
    if let Some(d) = data {
        r["data"] = d;
    }
    r
}

fn op(slot: &str, ch: Ch, act: u8) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("s".into(), slot.into());
    m.insert("t".into(), act.into());
    m.insert("c".into(), ch.wire().into());
    m.insert("p".into(), 1.into());
    m
}

/// Raw pulse frames for a channel; the task ends after `frames.len() * 100` ms.
pub fn pulse(slot: &str, ch: Ch, frames: &[String]) -> Value {
    let mut m = op(slot, ch, ACT_PULSE);
    m.insert("d".into(), (frames.len() as u64 * 100).into());
    m.insert("v".into(), json!(frames));
    Value::Object(m)
}

/// Raw pulse frames for a Coyote 2.0: the same task as [`pulse`], with `ver: 2` and the 3.0 frames converted
/// ([`crate::pulse2`]). The task still ends after `frames.len() * 100` ms.
pub fn pulse_v2(slot: &str, ch: Ch, frames: &[String]) -> Value {
    let mut m = op(slot, ch, ACT_PULSE);
    m.insert("d".into(), (frames.len() as u64 * 100).into());
    m.insert("ver".into(), 2.into());
    m.insert("v".into(), json!(crate::pulse2::convert(frames)));
    Value::Object(m)
}

/// Raise or lower the channel's level by `delta`.
pub fn add_intensity(slot: &str, ch: Ch, delta: i32) -> Value {
    let mut m = op(slot, ch, ACT_ADD_INTENSITY);
    m.insert("v".into(), delta.into());
    Value::Object(m)
}

/// A temporary change to the channel's level that the app reverts when the task ends.
pub fn temp_intensity(slot: &str, ch: Ch, delta: i32, dur_ms: u64) -> Value {
    let mut m = op(slot, ch, ACT_TEMP_INTENSITY);
    m.insert("v".into(), delta.into());
    m.insert("d".into(), dur_ms.into());
    Value::Object(m)
}

/// Set the channel's level to 0. V4 accepts no other absolute level.
pub fn set_zero(slot: &str, ch: Ch) -> Value {
    let mut m = op(slot, ch, ACT_SET_INTENSITY);
    m.insert("v".into(), 0.into());
    Value::Object(m)
}

/// Data for `device.op.clear`: one channel of one device.
pub fn clear(slot: &str, ch: Ch) -> Value {
    json!({ "s": slot, "c": ch.wire() })
}

/// Recursively merges `patch` into `target`, as `slots.patch` is defined to be applied.
pub fn deep_merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t), Value::Object(p)) => {
            for (k, v) in p {
                match t.get_mut(k) {
                    Some(existing) => deep_merge(existing, v),
                    None => {
                        t.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, p) => *t = p.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_task_length_follows_the_frames() {
        let frames = vec!["0A0A0A0A00000000".to_string(); 10];
        let v = pulse("slot-0", Ch::B, &frames);
        assert_eq!((v["s"].as_str(), v["t"].as_u64(), v["c"].as_u64(), v["d"].as_u64()), (Some("slot-0"), Some(0), Some(1), Some(1000)));
        assert_eq!(v["v"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn a_2_0_task_says_so_and_carries_three_byte_frames() {
        let frames = vec!["0A0A0A0A14141414".to_string(); 3];
        let v = pulse_v2("slot-0", Ch::A, &frames);
        assert_eq!((v["t"].as_u64(), v["ver"].as_u64(), v["d"].as_u64()), (Some(0), Some(2), Some(300)));
        assert_eq!(v["v"], json!(["210102", "210102", "210102"]));
    }

    #[test]
    fn intensity_steps_keep_their_sign() {
        assert_eq!(add_intensity("s", Ch::A, -7)["v"], -7);
        let t = temp_intensity("s", Ch::A, -10, 5000);
        assert_eq!((t["t"].as_u64(), t["v"].as_i64(), t["d"].as_u64()), (Some(4), Some(-10), Some(5000)));
        assert_eq!(set_zero("s", Ch::B)["t"], 7);
    }

    #[test]
    fn patches_merge_deeply() {
        let mut v = json!({ "props": { "intensityA": 10, "power": 80 }, "slotState": { "hasDevice": true } });
        deep_merge(&mut v, &json!({ "props": { "intensityA": 25 } }));
        assert_eq!(v, json!({ "props": { "intensityA": 25, "power": 80 }, "slotState": { "hasDevice": true } }));
    }
}

//! What the buttons in the DG-LAB app do.
//!
//! The app has ten buttons on its socket-control screen. Tapping one sends `custom.action` with its number, 0 to 9, and
//! nothing else: the number has no meaning of its own. The user decides what each one does, and the choice is saved in
//! `config.json`. Every action is run as the same command the page would send, so the same limits apply.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::model::ChSel;

/// How many buttons the app has.
pub const BUTTONS: usize = 10;

/// The most a button may change a level by in one tap.
pub const MAX_STEP: i32 = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "camelCase")]
pub enum ButtonAction {
    /// Everything to zero and stopped.
    Stop,
    /// Pause the playlists that are playing, or play them if none is.
    Toggle { ch: ChSel },
    Next { ch: ChSel },
    Prev { ch: ChSel },
    /// Change the base level by a small step.
    Level { ch: ChSel, delta: i32 },
    /// Run a saved override preset.
    Override { preset: String },
    CancelOverride { ch: ChSel },
    /// Start the session, or pause it if it is running.
    SessionToggle,
    SessionStop,
}

impl ButtonAction {
    /// The action with its numbers brought into range, or None if it means nothing.
    pub fn normalized(self) -> Option<Self> {
        match self {
            Self::Level { ch, delta } if delta != 0 => Some(Self::Level { ch, delta: delta.clamp(-MAX_STEP, MAX_STEP) }),
            Self::Level { .. } => None,
            Self::Override { preset } if preset.trim().is_empty() => None,
            other => Some(other),
        }
    }

    /// Whether the action needs the box. Stopping never does.
    pub fn needs_box(&self) -> bool {
        !matches!(self, Self::Stop | Self::CancelOverride { .. } | Self::SessionStop)
    }

    /// In words, for the page's message and the log.
    pub fn describe(&self) -> String {
        match self {
            Self::Stop => "stop everything".into(),
            Self::Toggle { ch } => format!("pause or resume {}", chans(*ch)),
            Self::Next { ch } => format!("next item on {}", chans(*ch)),
            Self::Prev { ch } => format!("previous item on {}", chans(*ch)),
            Self::Level { ch, delta } => format!("{} {delta:+}", chans(*ch)),
            Self::Override { preset } => format!("override preset \"{preset}\""),
            Self::CancelOverride { ch } => format!("cancel overrides on {}", chans(*ch)),
            Self::SessionToggle => "start or pause the session".into(),
            Self::SessionStop => "stop the session".into(),
        }
    }
}

fn chans(ch: ChSel) -> &'static str {
    match ch {
        ChSel::A => "channel A",
        ChSel::B => "channel B",
        ChSel::AB => "both channels",
    }
}

/// Ten slots, no action in any.
pub fn none() -> Vec<Option<ButtonAction>> {
    vec![None; BUTTONS]
}

/// Brings a list to exactly ten slots with every action in range.
pub fn fit(list: Vec<Option<ButtonAction>>) -> Vec<Option<ButtonAction>> {
    let mut v: Vec<Option<ButtonAction>> = list.into_iter().take(BUTTONS).map(|a| a.and_then(ButtonAction::normalized)).collect();
    v.resize(BUTTONS, None);
    v
}

/// Reads the list from `config.json` without failing the whole file over one entry that does not parse: that entry
/// becomes empty instead.
pub fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Option<ButtonAction>>, D::Error> {
    let Value::Array(items) = Value::deserialize(d)? else { return Ok(none()) };
    Ok(fit(items.into_iter().map(|v| serde_json::from_value(v).ok()).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_round_trip_as_plain_json() {
        let a = ButtonAction::Level { ch: ChSel::A, delta: -2 };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v, serde_json::json!({ "do": "level", "ch": "A", "delta": -2 }));
        assert_eq!(serde_json::from_value::<ButtonAction>(v).unwrap(), a);
        assert_eq!(serde_json::to_value(ButtonAction::Stop).unwrap(), serde_json::json!({ "do": "stop" }));
    }

    #[test]
    fn steps_are_kept_small_and_empty_actions_dropped() {
        assert_eq!(ButtonAction::Level { ch: ChSel::AB, delta: 50 }.normalized(), Some(ButtonAction::Level { ch: ChSel::AB, delta: MAX_STEP }));
        assert_eq!(ButtonAction::Level { ch: ChSel::A, delta: -50 }.normalized(), Some(ButtonAction::Level { ch: ChSel::A, delta: -MAX_STEP }));
        assert_eq!(ButtonAction::Level { ch: ChSel::A, delta: 0 }.normalized(), None);
        assert_eq!(ButtonAction::Override { preset: "  ".into() }.normalized(), None);
    }

    #[test]
    fn a_bad_entry_in_the_file_only_loses_that_button() {
        #[derive(Deserialize)]
        struct W {
            #[serde(deserialize_with = "lenient")]
            b: Vec<Option<ButtonAction>>,
        }
        let w: W = serde_json::from_value(serde_json::json!({ "b": [{ "do": "stop" }, { "do": "explode" }, 7, null, { "do": "level", "ch": "B", "delta": 99 }] })).unwrap();
        assert_eq!(w.b.len(), BUTTONS);
        assert_eq!(w.b[0], Some(ButtonAction::Stop));
        assert_eq!((&w.b[1], &w.b[2], &w.b[3]), (&None, &None, &None));
        assert_eq!(w.b[4], Some(ButtonAction::Level { ch: ChSel::B, delta: MAX_STEP }));
        let w: W = serde_json::from_value(serde_json::json!({ "b": "nonsense" })).unwrap();
        assert_eq!(w.b, none());
    }
}

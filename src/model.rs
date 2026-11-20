//! Shared vocabulary: channels, play orders and the items of a playlist.

use serde::{Deserialize, Serialize};

/// The Coyote 3.0's highest channel intensity.
pub const HARDWARE_MAX: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Ch {
    A,
    B,
}

impl Ch {
    pub const BOTH: [Ch; 2] = [Ch::A, Ch::B];

    pub fn idx(self) -> usize {
        match self {
            Ch::A => 0,
            Ch::B => 1,
        }
    }

    /// The channel number in the V4 protocol.
    pub fn wire(self) -> u8 {
        self.idx() as u8
    }

    pub fn name(self) -> &'static str {
        match self {
            Ch::A => "A",
            Ch::B => "B",
        }
    }
}

/// Which channels a command applies to. Omitted means both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ChSel {
    A,
    B,
    AB,
}

impl ChSel {
    pub fn channels(sel: Option<ChSel>) -> Vec<Ch> {
        match sel {
            Some(ChSel::A) => vec![Ch::A],
            Some(ChSel::B) => vec![Ch::B],
            Some(ChSel::AB) | None => vec![Ch::A, Ch::B],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Once,
    #[default]
    Loop,
    Shuffle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlStatus {
    Stopped,
    Playing,
    Paused,
}

/// One entry of a playlist.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub wf: String,
    /// Seconds.
    pub dur: u32,
    /// Relative to the channel's base level.
    pub level: i32,
}

/// An item as it is saved: no id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedEntry {
    pub wf: String,
    pub dur: u32,
    #[serde(default)]
    pub level: i32,
}

pub const MIN_ITEM_SECS: u32 = 5;
pub const MAX_ITEM_SECS: u32 = 1800;
pub const MAX_OVERRIDE_SECS: u32 = 600;
pub const MAX_SESSION_SECS: u32 = 8 * 3600;

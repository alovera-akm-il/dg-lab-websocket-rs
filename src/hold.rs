//! Backoff, Defer and Cooldown: three buttons that ease a channel off for a while without touching its playlist.
//!
//! A hold replaces what the channel would output; the base level and the playlist are left as they are, so there is
//! something to go back to. Item timers and the session clock keep running, and each channel is released on its own, when
//! its own item ends.
//!
//! - **Backoff**: off for 60 s, then straight to base, and the item stays at base until it ends. It ends with its item,
//!   but the channel is always off for at least 10 s.
//! - **Defer**: a set amount below (or above) the level the channel is at when pressed, for a set time, then an S-shaped
//!   climb back to the item's level.
//! - **Cooldown**: down to base for a set time, then the same climb back.

use serde::{Deserialize, Serialize};

pub const BACKOFF_MS: u64 = 60_000;
/// A Backoff keeps a channel off at least this long, whether its item ends or someone ends it early.
pub const MIN_OFF_MS: u64 = 10_000;
/// How long a Defer or Cooldown takes to climb back.
pub const RAMP_MS: u64 = 30_000;

pub const MAX_DEFER_AMOUNT: u32 = 50;
pub const MAX_DEFER_SECS: u32 = 120;
pub const COOLDOWN_SECS: [u32; 3] = [90, 120, 180];

/// Which button. In order of precedence: a later one replaces an earlier one, and an earlier one cannot replace a later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HoldKind {
    Defer,
    Cooldown,
    Backoff,
}

impl HoldKind {
    pub fn label(self) -> &'static str {
        match self {
            HoldKind::Defer => "Defer",
            HoldKind::Cooldown => "Cooldown",
            HoldKind::Backoff => "Backoff",
        }
    }
}

/// Which way a Defer goes from the level it finds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Below,
    Above,
}

/// What can be set about Defer and Cooldown. Backoff is fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HoldSettings {
    pub dir: Side,
    /// How far from the channel's level a Defer goes.
    pub amount: u32,
    /// How long a Defer lasts, in seconds.
    pub dur: u32,
    /// How long a Cooldown lasts, in seconds.
    pub cool: u32,
}

impl Default for HoldSettings {
    fn default() -> Self {
        Self { dir: Side::Below, amount: 20, dur: 60, cool: COOLDOWN_SECS[0] }
    }
}

impl HoldSettings {
    pub fn sanitize(&mut self) {
        self.amount = self.amount.min(MAX_DEFER_AMOUNT);
        self.dur = self.dur.clamp(1, MAX_DEFER_SECS);
        if !COOLDOWN_SECS.contains(&self.cool) {
            self.cool = COOLDOWN_SECS[0];
        }
    }

    /// The level a Defer asks for, from the level `from` it found the channel at, before it is held to the channel's
    /// limit. Never below 0.
    pub fn defer_level(&self, from: u32) -> u32 {
        match self.dir {
            Side::Below => from.saturating_sub(self.amount),
            Side::Above => from.saturating_add(self.amount),
        }
    }
}

/// One button in effect on one channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hold {
    pub kind: HoldKind,
    /// Climbing back to the item's level.
    pub ramping: bool,
    /// Time in this step: held, or climbing.
    pub elapsed_ms: u64,
    /// The level the channel was actually at when this was pressed: what a Defer offsets from, and what a Cooldown,
    /// which goes to base, never goes above.
    pub level: u32,
    /// The base level at that moment, so that lowering the base while held brings a Defer down with it.
    pub base: u32,
    /// Where the climb started.
    pub from: u32,
    /// A Backoff that a Stop has been through: it runs its full time, whatever the playlist does.
    pub free: bool,
    /// A Backoff whose item has ended: it ends as soon as the minimum off time has passed.
    pub item_over: bool,
}

/// What a hold does when time has passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Stay,
    /// A Defer or Cooldown has had its time and starts climbing.
    Climb,
    /// It is over. `at_base` keeps the item that is playing at base level until it ends.
    Release { at_base: bool },
}

impl Hold {
    pub fn new(kind: HoldKind, level: u32, base: u32) -> Self {
        Self { kind, ramping: false, elapsed_ms: 0, level, base, from: 0, free: false, item_over: false }
    }

    /// The level a Defer offsets from, less whatever the base level has been lowered by since it was pressed.
    pub fn reference(&self, base: u32) -> u32 {
        self.level.saturating_sub(self.base.saturating_sub(base))
    }

    /// `settings` is read each time, so a change applies at once.
    pub fn advance(&mut self, dt: u64, settings: &HoldSettings) -> Step {
        self.elapsed_ms += dt;
        if self.kind == HoldKind::Backoff {
            return if self.item_over && self.elapsed_ms >= MIN_OFF_MS {
                Step::Release { at_base: false }
            } else if self.elapsed_ms >= BACKOFF_MS {
                Step::Release { at_base: !self.item_over }
            } else {
                Step::Stay
            };
        }
        if self.elapsed_ms < self.step_ms(settings) {
            Step::Stay
        } else if self.ramping {
            Step::Release { at_base: false }
        } else {
            Step::Climb
        }
    }

    /// How long the step it is in lasts, from its start.
    pub fn step_ms(&self, settings: &HoldSettings) -> u64 {
        match self.kind {
            HoldKind::Backoff => BACKOFF_MS,
            _ if self.ramping => RAMP_MS,
            HoldKind::Defer => settings.dur as u64 * 1000,
            HoldKind::Cooldown => settings.cool as u64 * 1000,
        }
    }

    /// How long until "End early" can act on a Backoff. The others never have to wait.
    pub fn end_in_ms(&self) -> u64 {
        if self.kind == HoldKind::Backoff { MIN_OFF_MS.saturating_sub(self.elapsed_ms) } else { 0 }
    }

    /// Starts the climb back from `from`. It always takes the full 30 s, even when the time was cut short.
    pub fn climb_from(&mut self, from: u32) {
        self.ramping = true;
        self.from = from;
        self.elapsed_ms = 0;
    }

    /// Whether "End early" can act on it now.
    pub fn can_end(&self) -> bool {
        match self.kind {
            HoldKind::Backoff => self.elapsed_ms >= MIN_OFF_MS,
            _ => !self.ramping,
        }
    }
}

/// The level `elapsed_ms` into a climb (or descent) from `from` to `to`: an S curve over 30 s.
pub fn climb(from: u32, to: u32, elapsed_ms: u64) -> u32 {
    let f = |z: f64| 1.0 / (1.0 + (-z).exp());
    let x = (elapsed_ms as f64 / RAMP_MS as f64).clamp(0.0, 1.0);
    let s = (f(10.0 * (x - 0.5)) - f(-5.0)) / (f(5.0) - f(-5.0));
    (from as f64 + (to as f64 - from as f64) * s).round().max(0.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_climb_is_an_s_curve_between_its_two_ends() {
        assert_eq!((climb(20, 90, 0), climb(20, 90, RAMP_MS / 2), climb(20, 90, RAMP_MS), climb(20, 90, RAMP_MS * 2)), (20, 55, 90, 90));
        assert!(climb(20, 90, 3000) - 20 < 90 - climb(20, 90, 15_000), "slow at the start");
        assert_eq!((climb(70, 20, 0), climb(70, 20, RAMP_MS)), (70, 20), "it goes down as well as up");
        let steps: Vec<u32> = (0..=300).map(|i| climb(0, 100, i * 100)).collect();
        assert!(steps.windows(2).all(|w| w[1] >= w[0]), "never goes back");
    }

    #[test]
    fn settings_are_brought_into_range_and_a_defer_never_goes_below_zero() {
        let mut s = HoldSettings { dir: Side::Below, amount: 500, dur: 0, cool: 100 };
        s.sanitize();
        assert_eq!(s, HoldSettings { dir: Side::Below, amount: 50, dur: 1, cool: 90 });
        assert_eq!(s.defer_level(30), 0);
        assert_eq!(HoldSettings { dir: Side::Above, ..s }.defer_level(30), 80);
    }

    #[test]
    fn backoff_takes_precedence_over_cooldown_which_takes_precedence_over_defer() {
        assert!(HoldKind::Backoff > HoldKind::Cooldown && HoldKind::Cooldown > HoldKind::Defer);
    }
}

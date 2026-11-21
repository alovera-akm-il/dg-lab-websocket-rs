//! Rules: what a Pawprint's readings turn into. A rule watches one Pawprint for one or more conditions and does one thing, and
//! the thing is always a command the page could send (docs/RESEARCH.md, section 6.16). This file is only the logic: reading in,
//! "start", "keep going" or "end" out. The manager turns those into commands, and holds the safety limits.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::proto::Sample;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Join {
    #[default]
    All,
    Any,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Combine {
    #[default]
    Max,
    Avg,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    /// Outside the range.
    #[default]
    Out,
    /// Above the top only.
    Above,
    /// Below the bottom only.
    Below,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Axis {
    pub on: bool,
    #[serde(default)]
    pub dir: Dir,
    pub lo: i16,
    pub hi: i16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Cond {
    Press,
    Hold { n: f64 },
    Multi { n: u32, within: f64 },
    Shake { thr: u8, #[serde(default)] hold: f64 },
    Still { thr: u8, secs: f64 },
    Posture { ax: [Axis; 3] },
    Volt { lo: u8, hi: u8 },
    Chance { p: u8 },
}

impl Cond {
    /// The kind of trigger it is, as a short word.
    pub fn kind(&self) -> &'static str {
        match self {
            Cond::Press => "press",
            Cond::Hold { .. } => "hold",
            Cond::Multi { .. } => "multi",
            Cond::Shake { .. } => "shake",
            Cond::Still { .. } => "still",
            Cond::Posture { .. } => "posture",
            Cond::Volt { .. } => "volt",
            Cond::Chance { .. } => "chance",
        }
    }

    /// A condition that is an event (a press) and not a state that lasts.
    pub fn is_event(&self) -> bool {
        matches!(self, Cond::Press | Cond::Multi { .. } | Cond::Chance { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct When {
    #[serde(default)]
    pub mode: Join,
    /// Several conditions have to hold together for at least this long (seconds).
    #[serde(default)]
    pub span: f64,
    /// When strength follows the reading and several conditions are on: the largest reading, or the average.
    #[serde(default)]
    pub combine: Combine,
    pub conds: Vec<Cond>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Action {
    Stop,
    Pause,
    Play,
    Next,
    Prev,
    Session,
    /// A temporary change. `stack`: when the same kind of trigger fires again while it still runs, the new change is added on top
    /// and the time starts again for the whole stack, and the total is sent; a different kind of trigger replaces it.
    Override {
        delta: i32,
        dur: u32,
        wf: String,
        #[serde(default = "yes")]
        stack: bool,
    },
    /// While the rule lasts, the more the reading, the more it adds (`min` just past the limit, `max` at the furthest).
    Follow { min: i32, max: i32 },
    CancelOv,
    /// `stack`: a repeat adds the change again (up to the Pawprint limit); without it a repeat adds nothing once this rule's change is
    /// in, until the channel is back at 0.
    Bump {
        delta: i32,
        #[serde(default = "yes")]
        stack: bool,
    },
    /// A base-level step every `every` seconds while the rule lasts, up to `upto`.
    Ramp {
        delta: i32,
        every: u32,
        upto: i32,
        #[serde(default = "yes")]
        stack: bool,
    },
}

impl Action {
    /// Whether it acts on boxes (stopping everything and the session do not name one).
    pub fn needs_box(&self) -> bool {
        !matches!(self, Action::Stop | Action::Session)
    }

    /// Whether it lasts while the condition lasts (and ends with it), and not only at the start.
    pub fn lasts(&self) -> bool {
        matches!(self, Action::Follow { .. } | Action::Ramp { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Target {
    /// `all`, or a box key such as `box-1`.
    #[serde(rename = "box")]
    pub bx: String,
    /// `A`, `B` or `AB`.
    pub ch: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// At most once every this many seconds (0 = no limit).
    #[serde(default)]
    pub cool: f64,
    /// No more than this many times (0 = no limit).
    #[serde(default)]
    pub max: u32,
    /// Log what it would do and send nothing.
    #[serde(default)]
    pub dry: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default)]
    pub id: u32,
    pub name: String,
    #[serde(default = "yes")]
    pub on: bool,
    /// The Bluetooth address of the Pawprint it listens to.
    pub src: String,
    pub when: When,
    pub then: Action,
    pub to: Target,
    #[serde(default)]
    pub lim: Limits,
}

fn yes() -> bool {
    true
}

impl Rule {
    /// What kind of trigger the rule has: the kinds of its conditions, sorted. Overrides stack only between rules of the same kind.
    pub fn trigger_kind(&self) -> String {
        let mut k: Vec<&str> = self.when.conds.iter().map(Cond::kind).collect();
        k.sort_unstable();
        k.dedup();
        k.join("+")
    }

    /// The rule with every number brought into range, or why it cannot be used. The console clamps again when it acts, but a rule
    /// that says something absurd is refused here and not saved.
    pub fn sanitize(mut self) -> Result<Rule, String> {
        self.name = self.name.trim().chars().take(60).collect();
        if self.name.is_empty() {
            self.name = "Rule".into();
        }
        if self.when.conds.is_empty() || self.when.conds.len() > 6 {
            return Err("a rule needs between one and six conditions".into());
        }
        let secs = |v: f64, lo: f64, hi: f64| if v.is_finite() { v.clamp(lo, hi) } else { lo };
        self.when.span = secs(self.when.span, 0.0, 10.0);
        for c in &mut self.when.conds {
            match c {
                Cond::Press => {}
                Cond::Hold { n } => *n = secs(*n, 0.5, 30.0),
                Cond::Multi { n, within } => {
                    *n = (*n).clamp(2, 10);
                    *within = secs(*within, 0.5, 10.0);
                }
                Cond::Shake { thr, hold } => {
                    *thr = (*thr).clamp(1, 126);
                    *hold = secs(*hold, 0.0, 1.0);
                }
                Cond::Still { thr, secs: s } => {
                    *thr = (*thr).clamp(1, 60);
                    *s = secs(*s, 1.0, 3600.0);
                }
                Cond::Posture { ax } => {
                    for a in ax.iter_mut() {
                        a.lo = a.lo.clamp(-127, 126);
                        a.hi = a.hi.clamp(-126, 127);
                        if a.hi <= a.lo {
                            a.hi = (a.lo + 1).min(127);
                            a.lo = a.hi - 1;
                        }
                    }
                    if !ax.iter().any(|a| a.on) {
                        return Err("a tilt condition needs at least one axis ticked".into());
                    }
                }
                Cond::Volt { lo, hi } => {
                    if *hi <= *lo {
                        *hi = lo.saturating_add(1);
                    }
                }
                Cond::Chance { p } => *p = (*p).clamp(1, 99),
            }
        }
        match &mut self.then {
            Action::Override { delta, dur, wf, .. } => {
                *delta = (*delta).clamp(-100, 100);
                *dur = (*dur).clamp(1, 600);
                *wf = wf.trim().to_uppercase();
                if wf.is_empty() {
                    *wf = "SHADE".into();
                }
            }
            Action::Follow { min, max } => {
                *min = (*min).clamp(0, 100);
                *max = (*max).clamp(*min, 100);
            }
            Action::Bump { delta, .. } => *delta = (*delta).clamp(-100, 100),
            Action::Ramp { delta, every, upto, .. } => {
                *delta = (*delta).clamp(1, 10);
                *every = (*every).clamp(1, 600);
                *upto = (*upto).clamp(1, 100);
            }
            _ => {}
        }
        if !matches!(self.to.ch.as_str(), "A" | "B" | "AB") {
            self.to.ch = "AB".into();
        }
        if self.to.bx.trim().is_empty() {
            self.to.bx = "all".into();
        }
        self.lim.cool = secs(self.lim.cool, 0.0, 3600.0);
        self.lim.max = self.lim.max.min(1000);
        Ok(self)
    }
}

// ---------- evaluating ----------

#[derive(Default)]
struct CondRt {
    held_at: Option<Instant>,
    above: Option<Instant>,
    calm: Option<Instant>,
    presses: Vec<Instant>,
    /// An event beside other conditions counts for a second.
    until: Option<Instant>,
}

struct Out {
    act: bool,
    reading: f64,
    pulse: bool,
}

fn eval(c: &Cond, rt: &mut CondRt, s: &Sample, rise: bool, now: Instant, roll: &mut impl FnMut() -> f64) -> Out {
    let secs = |t: Option<Instant>| t.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
    let mut o = Out { act: false, reading: 0.0, pulse: false };
    match c {
        Cond::Press => o.pulse = rise,
        Cond::Multi { n, within } => {
            rt.presses.retain(|t| now.duration_since(*t).as_secs_f64() < *within);
            if rise {
                rt.presses.push(now);
            }
            if rt.presses.len() as u32 >= *n {
                o.pulse = true;
                rt.presses.clear();
            }
        }
        Cond::Chance { p } => o.pulse = rise && roll() * 100.0 < *p as f64,
        Cond::Hold { n } => {
            if s.button {
                rt.held_at.get_or_insert(now);
            } else {
                rt.held_at = None;
            }
            o.act = s.button && secs(rt.held_at) >= *n;
            o.reading = 1.0;
        }
        Cond::Shake { thr, hold } => {
            if s.acc > *thr {
                rt.above.get_or_insert(now);
            } else {
                rt.above = None;
            }
            o.act = rt.above.is_some() && secs(rt.above) >= *hold;
            o.reading = ((s.acc as f64 - *thr as f64) / (127.0 - *thr as f64).max(1.0)).clamp(0.0, 1.0);
        }
        Cond::Still { thr, secs: n } => {
            if s.acc < *thr {
                rt.calm.get_or_insert(now);
            } else {
                rt.calm = None;
            }
            o.act = rt.calm.is_some() && secs(rt.calm) >= *n;
            o.reading = 1.0;
        }
        Cond::Posture { ax } => {
            let mut ex = i16::MIN;
            for (a, v) in ax.iter().zip([s.x as i16, s.y as i16, s.z as i16]) {
                if !a.on {
                    continue;
                }
                let e = match a.dir {
                    Dir::Out => (a.lo - v).max(v - a.hi),
                    Dir::Above => v - a.hi,
                    Dir::Below => a.lo - v,
                };
                ex = ex.max(e);
            }
            o.act = ex > 0;
            o.reading = (ex.max(0) as f64 / 50.0).clamp(0.0, 1.0);
        }
        Cond::Volt { lo, hi } => {
            let ex = (*lo as i16 - s.volt as i16).max(s.volt as i16 - *hi as i16);
            o.act = ex > 0;
            o.reading = (ex.max(0) as f64 / 80.0).clamp(0.0, 1.0);
        }
    }
    o
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Nothing changed.
    Quiet,
    /// An event rule fired.
    Fire,
    /// A rule that lasts has just become true.
    Start(f64),
    /// ...and is still true, with this reading (0 to 1).
    Tick(f64),
    /// ...and has just stopped being true.
    End,
}

#[derive(Default)]
pub struct RuleRt {
    pub active: bool,
    hold_since: Option<Instant>,
    conds: Vec<CondRt>,
}

impl RuleRt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// One reading from the rule's Pawprint. `rise` is true on the reading where the button went down. `roll` gives a number from 0 to 1.
    pub fn feed(&mut self, rule: &Rule, s: &Sample, rise: bool, now: Instant, mut roll: impl FnMut() -> f64) -> Step {
        let conds = &rule.when.conds;
        if self.conds.len() != conds.len() {
            self.conds = conds.iter().map(|_| CondRt::default()).collect();
        }
        let outs: Vec<Out> = conds.iter().zip(self.conds.iter_mut()).map(|(c, rt)| eval(c, rt, s, rise, now, &mut roll)).collect();
        if conds.len() == 1 && conds[0].is_event() {
            return if outs[0].pulse { Step::Fire } else { Step::Quiet };
        }
        let flags: Vec<bool> = conds
            .iter()
            .zip(outs.iter())
            .zip(self.conds.iter_mut())
            .map(|((c, o), rt)| {
                if c.is_event() {
                    if o.pulse {
                        rt.until = Some(now + std::time::Duration::from_secs(1));
                    }
                    rt.until.is_some_and(|u| u > now)
                } else {
                    o.act
                }
            })
            .collect();
        let on = match rule.when.mode {
            Join::All => flags.iter().all(|f| *f),
            Join::Any => flags.iter().any(|f| *f),
        };
        if on {
            self.hold_since.get_or_insert(now);
        } else {
            self.hold_since = None;
        }
        let span = if conds.len() > 1 { rule.when.span } else { 0.0 };
        let act = on && self.hold_since.is_some_and(|h| now.duration_since(h).as_secs_f64() >= span);
        let readings: Vec<f64> = flags.iter().zip(conds.iter()).zip(outs.iter()).filter(|((f, _), _)| **f).map(|((_, c), o)| if c.is_event() { 1.0 } else { o.reading }).collect();
        let reading = match (readings.is_empty(), rule.when.combine) {
            (true, _) => 0.0,
            (false, Combine::Avg) => readings.iter().sum::<f64>() / readings.len() as f64,
            (false, Combine::Max) => readings.iter().cloned().fold(0.0, f64::max),
        };
        match (act, self.active) {
            (true, false) => {
                self.active = true;
                Step::Start(reading)
            }
            (false, true) => {
                self.active = false;
                Step::End
            }
            (true, true) => Step::Tick(reading),
            (false, false) => Step::Quiet,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn s(button: bool, acc: u8, x: i8, y: i8, z: i8, volt: u8) -> Sample {
        Sample { seq: 0, button, acc, x, y, z, volt }
    }
    fn rule(conds: Vec<Cond>) -> Rule {
        Rule {
            id: 1,
            name: "r".into(),
            on: true,
            src: "AA".into(),
            when: When { mode: Join::All, span: 0.0, combine: Combine::Max, conds },
            then: Action::Stop,
            to: Target { bx: "all".into(), ch: "AB".into() },
            lim: Limits::default(),
        }
    }
    fn posture(on: [bool; 3], dir: Dir) -> Cond {
        Cond::Posture { ax: [Axis { on: on[0], dir, lo: -19, hi: 21 }, Axis { on: on[1], dir, lo: -21, hi: 19 }, Axis { on: on[2], dir, lo: 46, hi: 86 }] }
    }
    fn run(r: &Rule, rt: &mut RuleRt, t0: Instant, ms: u64, sample: &Sample, rise: bool) -> Step {
        rt.feed(r, sample, rise, t0 + Duration::from_millis(ms), || 0.0)
    }

    #[test]
    fn a_press_fires_once_on_the_way_down() {
        let r = rule(vec![Cond::Press]);
        let (mut rt, t0) = (RuleRt::new(), Instant::now());
        assert_eq!(run(&r, &mut rt, t0, 0, &s(false, 0, 0, 0, 66, 80), false), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 100, &s(true, 0, 0, 0, 66, 80), true), Step::Fire);
        assert_eq!(run(&r, &mut rt, t0, 200, &s(true, 0, 0, 0, 66, 80), false), Step::Quiet, "holding it is not another press");
    }

    #[test]
    fn several_presses_within_the_time() {
        let r = rule(vec![Cond::Multi { n: 3, within: 2.0 }]);
        let (mut rt, t0) = (RuleRt::new(), Instant::now());
        let up = s(false, 0, 0, 0, 66, 80);
        let down = s(true, 0, 0, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 300, &up, false), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 600, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 1200, &down, true), Step::Fire);
        // too slow: the first ones have expired
        let mut rt = RuleRt::new();
        assert_eq!(run(&r, &mut rt, t0, 0, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 1500, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 3100, &down, true), Step::Quiet);
    }

    #[test]
    fn a_shake_starts_ticks_with_the_reading_and_ends() {
        let r = rule(vec![Cond::Shake { thr: 60, hold: 0.0 }]);
        let (mut rt, t0) = (RuleRt::new(), Instant::now());
        assert_eq!(run(&r, &mut rt, t0, 0, &s(false, 30, 0, 0, 66, 80), false), Step::Quiet);
        match run(&r, &mut rt, t0, 100, &s(false, 90, 0, 0, 66, 80), false) {
            Step::Start(x) => assert!((x - 30.0 / 67.0).abs() < 1e-9),
            other => panic!("{other:?}"),
        }
        assert!(matches!(run(&r, &mut rt, t0, 200, &s(false, 127, 0, 0, 66, 80), false), Step::Tick(x) if (x - 1.0).abs() < 1e-9));
        assert_eq!(run(&r, &mut rt, t0, 300, &s(false, 5, 0, 0, 66, 80), false), Step::End);
    }

    #[test]
    fn a_shake_has_to_stay_above_for_its_hold_time() {
        let r = rule(vec![Cond::Shake { thr: 60, hold: 0.3 }]);
        let (mut rt, t0) = (RuleRt::new(), Instant::now());
        let hard = s(false, 100, 0, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &hard, false), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 200, &hard, false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 350, &hard, false), Step::Start(_)));
        // a dip below starts the count again
        assert_eq!(run(&r, &mut rt, t0, 400, &s(false, 10, 0, 0, 66, 80), false), Step::End);
        assert_eq!(run(&r, &mut rt, t0, 450, &hard, false), Step::Quiet);
    }

    #[test]
    fn held_for_and_still_for_take_time() {
        let r = rule(vec![Cond::Hold { n: 2.0 }]);
        let (mut rt, t0) = (RuleRt::new(), Instant::now());
        let down = s(true, 0, 0, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 1900, &down, false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 2100, &down, false), Step::Start(_)));
        assert_eq!(run(&r, &mut rt, t0, 2200, &s(false, 0, 0, 0, 66, 80), false), Step::End);
        let r = rule(vec![Cond::Still { thr: 4, secs: 5.0 }]);
        let mut rt = RuleRt::new();
        let calm = s(false, 1, 0, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &calm, false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 5100, &calm, false), Step::Start(_)));
        assert_eq!(run(&r, &mut rt, t0, 5200, &s(false, 40, 0, 0, 66, 80), false), Step::End);
    }

    #[test]
    fn tilt_is_per_axis_and_per_direction() {
        let t0 = Instant::now();
        // only X counts: Y and Z far out do nothing
        let r = rule(vec![posture([true, false, false], Dir::Out)]);
        let mut rt = RuleRt::new();
        assert_eq!(run(&r, &mut rt, t0, 0, &s(false, 0, 0, 90, 120, 80), false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 100, &s(false, 0, 60, 0, 66, 80), false), Step::Start(x) if x > 0.0));
        // above the top only: below the bottom does nothing, above does
        let r = rule(vec![posture([true, false, false], Dir::Above)]);
        let mut rt = RuleRt::new();
        assert_eq!(run(&r, &mut rt, t0, 0, &s(false, 0, -60, 0, 66, 80), false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 100, &s(false, 0, 60, 0, 66, 80), false), Step::Start(_)));
        // the reading grows with how far past the range it is
        let r = rule(vec![posture([true, true, true], Dir::Out)]);
        let mut rt = RuleRt::new();
        let Step::Start(a) = run(&r, &mut rt, t0, 0, &s(false, 0, 31, 0, 66, 80), false) else { panic!() };
        let Step::Tick(b) = run(&r, &mut rt, t0, 100, &s(false, 0, 61, 0, 66, 80), false) else { panic!() };
        assert!(a < b && (a - 10.0 / 50.0).abs() < 1e-9, "{a} {b}");
    }

    #[test]
    fn all_of_them_and_any_of_them() {
        let t0 = Instant::now();
        let both = vec![Cond::Shake { thr: 70, hold: 0.0 }, posture([true, false, false], Dir::Out)];
        let mut r = rule(both);
        let mut rt = RuleRt::new();
        let shaken = s(false, 100, 0, 0, 66, 80);
        let tilted = s(false, 0, 60, 0, 66, 80);
        let both_now = s(false, 100, 60, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &shaken, false), Step::Quiet, "a shake alone is not enough");
        assert_eq!(run(&r, &mut rt, t0, 100, &tilted, false), Step::Quiet, "nor a tilt alone");
        assert!(matches!(run(&r, &mut rt, t0, 200, &both_now, false), Step::Start(_)));
        r.when.mode = Join::Any;
        let mut rt = RuleRt::new();
        assert!(matches!(run(&r, &mut rt, t0, 0, &tilted, false), Step::Start(_)), "either one is enough");
    }

    #[test]
    fn they_can_be_asked_to_hold_together() {
        let t0 = Instant::now();
        let mut r = rule(vec![Cond::Shake { thr: 70, hold: 0.0 }, posture([true, false, false], Dir::Out)]);
        r.when.span = 0.5;
        let mut rt = RuleRt::new();
        let both = s(false, 100, 60, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &both, false), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 300, &both, false), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 600, &both, false), Step::Start(_)));
    }

    #[test]
    fn a_press_beside_other_conditions_counts_for_a_second() {
        let t0 = Instant::now();
        let r = rule(vec![Cond::Press, posture([true, false, false], Dir::Out)]);
        let mut rt = RuleRt::new();
        let down = s(true, 0, 0, 0, 66, 80);
        let tilted = s(false, 0, 60, 0, 66, 80);
        assert_eq!(run(&r, &mut rt, t0, 0, &down, true), Step::Quiet);
        assert!(matches!(run(&r, &mut rt, t0, 600, &tilted, false), Step::Start(_)), "tilted within a second of the press");
        let mut rt = RuleRt::new();
        assert_eq!(run(&r, &mut rt, t0, 0, &down, true), Step::Quiet);
        assert_eq!(run(&r, &mut rt, t0, 1500, &tilted, false), Step::Quiet, "too late");
    }

    #[test]
    fn the_average_or_the_largest_reading() {
        let t0 = Instant::now();
        let mut r = rule(vec![Cond::Shake { thr: 60, hold: 0.0 }, posture([true, false, false], Dir::Out)]);
        r.when.mode = Join::Any;
        let both = s(false, 127, 71, 0, 66, 80);      // shake reading 1.0, tilt 50 past the top: 1.0; make them differ
        let some = s(false, 93, 71, 0, 66, 80);       // shake 33/67, tilt 1.0
        r.when.combine = Combine::Max;
        let Step::Start(m) = run(&r, &mut RuleRt::new(), t0, 0, &some, false) else { panic!() };
        r.when.combine = Combine::Avg;
        let Step::Start(a) = run(&r, &mut RuleRt::new(), t0, 0, &some, false) else { panic!() };
        assert!((m - 1.0).abs() < 1e-9 && a < m, "max {m}, average {a}");
        let _ = both;
    }

    #[test]
    fn a_chance_rule_uses_the_dice() {
        let r = rule(vec![Cond::Chance { p: 30 }]);
        let t0 = Instant::now();
        let down = s(true, 0, 0, 0, 66, 80);
        assert_eq!(RuleRt::new().feed(&r, &down, true, t0, || 0.1), Step::Fire);
        assert_eq!(RuleRt::new().feed(&r, &down, true, t0, || 0.5), Step::Quiet);
        assert_eq!(RuleRt::new().feed(&r, &down, false, t0, || 0.0), Step::Quiet, "no press, no roll");
    }

    #[test]
    fn a_rule_is_cleaned_up_before_it_is_kept() {
        let mut r = rule(vec![Cond::Shake { thr: 200, hold: 9.0 }, posture([true, true, true], Dir::Out)]);
        r.then = Action::Override { delta: 5000, dur: 0, wf: " tide ".into(), stack: true };
        r.to.ch = "nonsense".into();
        let r = r.sanitize().unwrap();
        assert_eq!(r.when.conds[0], Cond::Shake { thr: 126, hold: 1.0 });
        assert_eq!(r.then, Action::Override { delta: 100, dur: 1, wf: "TIDE".into(), stack: true });
        assert_eq!(r.to.ch, "AB");
        // no conditions, or a tilt with no axis, is refused
        assert!(rule(vec![]).sanitize().is_err());
        assert!(rule(vec![posture([false, false, false], Dir::Out)]).sanitize().is_err());
        let mut r = rule(vec![Cond::Hold { n: f64::NAN }]);
        r.lim.cool = f64::INFINITY;
        let r = r.sanitize().unwrap();
        assert!(r.lim.cool <= 3600.0 && matches!(r.when.conds[0], Cond::Hold { n } if n >= 0.5));
    }

    #[test]
    fn rules_read_the_pages_json() {
        let j = serde_json::json!({
            "name": "Hard shake bump", "src": "18:24:13:02:60:87",
            "when": { "mode": "all", "span": 0, "conds": [ { "type": "shake", "thr": 90, "hold": 0.2 } ] },
            "then": { "type": "override", "delta": 10, "dur": 8, "wf": "SHADE" },
            "to": { "box": "box-1", "ch": "AB" }, "lim": { "cool": 20, "max": 0, "dry": false }
        });
        let r: Rule = serde_json::from_value(j).unwrap();
        assert_eq!(r.when.conds, vec![Cond::Shake { thr: 90, hold: 0.2 }]);
        assert_eq!(r.then, Action::Override { delta: 10, dur: 8, wf: "SHADE".into(), stack: true });
        assert!(r.on, "a rule is on unless it says otherwise");
        // the posture condition as the page writes it
        let p: Cond = serde_json::from_value(serde_json::json!({ "type": "posture", "ax": [ {"on":true,"dir":"above","lo":-19,"hi":21}, {"on":false,"dir":"out","lo":-21,"hi":19}, {"on":false,"lo":46,"hi":86} ] })).unwrap();
        assert!(matches!(p, Cond::Posture { ax } if ax[0].dir == Dir::Above && ax[2].dir == Dir::Out));
    }
}

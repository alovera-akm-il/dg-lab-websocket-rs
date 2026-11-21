//! The manager's rules: feeding each reading to the rules that listen to that Pawprint, turning what they decide into the console's
//! own commands, and the safety limits around that (the on/off switch, the limit on what the Pawprints may add, the link-loss policy).
//! Nothing here sets a level itself: every action is a command the page could send, so the console's caps still apply.

use serde_json::{Value, json};

use super::{
    super::rules::{Action, Step, Target},
    *,
};

/// One channel of one box.
struct Lane {
    bx: String,
    ch: &'static str,
    key: String,
}

fn secs_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn who(to: &Target) -> String {
    let b = if to.bx == "all" { "every box".to_string() } else { to.bx.clone() };
    format!("{b}, {}", if to.ch == "AB" { "both channels".to_string() } else { format!("channel {}", to.ch) })
}

fn describe(a: &Action, to: &Target) -> String {
    let sign = |d: i32| if d > 0 { format!("+{d}") } else { d.to_string() };
    match a {
        Action::Stop => "stop everything".into(),
        Action::Pause => format!("pause the playlists on {}", who(to)),
        Action::Play => format!("play the playlists on {}", who(to)),
        Action::Next => format!("skip to the next item on {}", who(to)),
        Action::Prev => format!("go back one item on {}", who(to)),
        Action::Session => "start or pause the session".into(),
        Action::Override { delta, dur, wf } => format!("change {} by {} for {dur} s ({wf})", who(to), sign(*delta)),
        Action::Follow { min, max } => format!("add {min} to {max} to {}, following the reading, while it lasts", who(to)),
        Action::CancelOv => format!("cancel the temporary change on {}", who(to)),
        Action::Bump { delta } => format!("change the base level of {} by {}", who(to), sign(*delta)),
        Action::Ramp { delta, every, upto } => format!("add {delta} to the base level of {} every {every} s, up to +{upto}", who(to)),
    }
}

impl Slot {
    pub(super) fn new(rule: Rule) -> Self {
        Slot { rule, rt: RuleRt::new(), fired: 0, last: None, applied: false, follow_at: None, ramp_at: None }
    }

    pub(super) fn json(&self, now: Instant) -> Value {
        let mut v = serde_json::to_value(&self.rule).unwrap_or(Value::Null);
        v["rt"] = json!({ "active": self.rt.active, "fired": self.fired, "lastAgo": self.last.map(|t| now.duration_since(t).as_secs_f64()) });
        v
    }
}

impl Console {
    fn send(&self, cmd: &str, arg: Value) {
        let _ = self.tx.send(EngineMsg::Ui(json!({ "cmd": cmd, "arg": arg })));
    }

    /// The connected boxes: key and base levels, from the console's state.
    fn boxes(&self) -> Vec<(String, [i64; 2])> {
        let v: Value = serde_json::from_str(&self.state.borrow()).unwrap_or(Value::Null);
        v.pointer("/state/boxes")
            .and_then(Value::as_array)
            .map(|bs| {
                bs.iter()
                    .filter(|b| b["connected"].as_bool() == Some(true))
                    .filter_map(|b| Some((b["key"].as_str()?.to_string(), [b.pointer("/channels/A/base")?.as_i64()?, b.pointer("/channels/B/base")?.as_i64()?])))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn session_running(&self) -> bool {
        let v: Value = serde_json::from_str(&self.state.borrow()).unwrap_or(Value::Null);
        v.pointer("/state/session/status").and_then(Value::as_str) == Some("running")
    }
}

impl Manager {
    pub(super) fn note_log(&mut self, kind: &'static str, text: String) {
        self.log.push_front(LogRow { at: secs_now(), kind, text });
        self.log.truncate(60);
        self.dirty = true;
    }

    fn name_of(&self, addr: &str) -> String {
        self.devs.iter().find(|d| d.saved.addr == addr).map_or_else(|| addr.to_string(), |d| d.saved.name.clone())
    }

    // ---------- the lanes a rule acts on, and how much more they may be given ----------

    fn lanes(&mut self, to: &Target) -> Vec<Lane> {
        let Some(con) = self.console.clone() else { return Vec::new() };
        let boxes = con.boxes();
        // a level back at 0 means whatever the rules added is gone
        for (key, base) in &boxes {
            for (i, ch) in ["A", "B"].iter().enumerate() {
                if base[i] == 0 {
                    self.bumped.remove(&format!("{key}/{ch}"));
                }
            }
        }
        let chs: &[&'static str] = match to.ch.as_str() {
            "A" => &["A"],
            "B" => &["B"],
            _ => &["A", "B"],
        };
        boxes.iter().filter(|(k, _)| to.bx == "all" || *k == to.bx).flat_map(|(k, _)| chs.iter().map(move |ch| Lane { bx: k.clone(), ch, key: format!("{k}/{ch}") })).collect()
    }

    /// How much more the rules may add to this lane.
    fn room(&self, l: &Lane) -> i32 {
        (self.saved.cap - self.bumped.get(&l.key).copied().unwrap_or(0)).max(0)
    }

    // ---------- the switch and the rule list ----------

    pub(super) fn arm(&mut self, on: bool) {
        if !on && self.armed {
            for k in 0..self.slots.len() {
                if self.slots[k].applied && self.slots[k].rt.active {
                    self.end_act(k);
                }
                self.slots[k].applied = false;
            }
        }
        self.armed = on;
        self.note_log(if on { "ok" } else { "dry" }, if on { "Pawprint rules switched on".into() } else { "Pawprint rules switched off: they only log what they would do".into() });
    }

    pub(super) fn rule_save(&mut self, rule: Rule) {
        let mut rule = match rule.sanitize() {
            Ok(r) => r,
            Err(e) => return self.note_log("blocked", format!("The rule was not saved: {e}")),
        };
        if !self.devs.iter().any(|d| d.saved.addr == rule.src) {
            match self.devs.first() {
                Some(d) => rule.src = d.saved.addr.clone(),
                None => return self.note_log("blocked", "The rule was not saved: there is no paired Pawprint for it to listen to".into()),
            }
        }
        match self.slots.iter().position(|k| k.rule.id == rule.id && rule.id != 0) {
            Some(i) => {
                if self.slots[i].applied && self.slots[i].rt.active {
                    self.end_act(i);
                }
                let (fired, last) = (self.slots[i].fired, self.slots[i].last);
                self.slots[i] = Slot::new(rule.clone());
                self.slots[i].fired = fired;
                self.slots[i].last = last;
                self.saved.rules[i] = rule;
            }
            None => {
                rule.id = self.saved.next_rule.max(1);
                self.saved.next_rule = rule.id + 1;
                self.slots.push(Slot::new(rule.clone()));
                self.saved.rules.push(rule);
            }
        }
        self.save();
    }

    pub(super) fn rule_delete(&mut self, id: u32) {
        if let Some(i) = self.slots.iter().position(|k| k.rule.id == id) {
            if self.slots[i].applied && self.slots[i].rt.active {
                self.end_act(i);
            }
            self.slots.remove(i);
            self.saved.rules.remove(i);
            self.save();
        }
    }

    pub(super) fn rule_toggle(&mut self, id: u32, on: bool) {
        if let Some(i) = self.slots.iter().position(|k| k.rule.id == id) {
            if !on && self.slots[i].applied && self.slots[i].rt.active {
                self.end_act(i);
            }
            if !on {
                self.slots[i].rt.reset();
                self.slots[i].applied = false;
            }
            self.slots[i].rule.on = on;
            self.saved.rules[i].on = on;
            self.save();
        }
    }

    pub(super) fn rule_try(&mut self, id: u32) {
        if let Some(i) = self.slots.iter().position(|k| k.rule.id == id) {
            self.begin(i, 1.0, Instant::now(), true);
        }
    }

    // ---------- readings in, commands out ----------

    pub(super) fn on_sample(&mut self, addr: &str, s: &Sample, rise: bool, now: Instant) {
        for k in 0..self.slots.len() {
            if self.slots[k].rule.src != addr || !self.slots[k].rule.on {
                continue;
            }
            let step = {
                let Slot { rule, rt, .. } = &mut self.slots[k];
                rt.feed(rule, s, rise, now, rand::random::<f64>)
            };
            match step {
                Step::Quiet => {}
                Step::Fire => {
                    self.begin(k, 1.0, now, false);
                }
                Step::Start(r) => {
                    let ok = self.begin(k, r, now, false);
                    self.slots[k].applied = ok;
                }
                Step::Tick(r) => {
                    if self.slots[k].applied {
                        self.tick_act(k, r, now);
                    }
                }
                Step::End => {
                    if self.slots[k].applied {
                        self.end_act(k);
                        self.slots[k].applied = false;
                    }
                }
            }
        }
    }

    /// A rule has started (or an event rule has fired). False if a limit held it back.
    fn begin(&mut self, k: usize, reading: f64, now: Instant, try_only: bool) -> bool {
        let rule = self.slots[k].rule.clone();
        if !try_only {
            if rule.lim.cool > 0.0 && self.slots[k].last.is_some_and(|t| now.duration_since(t).as_secs_f64() < rule.lim.cool) {
                self.note_log("blocked", format!("{}: held back, it fired {} s ago (limit {} s)", rule.name, self.slots[k].last.map_or(0, |t| now.duration_since(t).as_secs()), rule.lim.cool));
                return false;
            }
            if rule.lim.max > 0 && self.slots[k].fired >= rule.lim.max {
                self.note_log("blocked", format!("{}: held back, it has already fired {} times", rule.name, rule.lim.max));
                return false;
            }
            self.slots[k].fired += 1;
            self.slots[k].last = Some(now);
        }
        let what = describe(&rule.then, &rule.to);
        if try_only || rule.lim.dry || !self.armed {
            let why = if try_only { "tried as a dry run" } else if !self.armed { "rules are switched off" } else { "dry run" };
            self.note_log("dry", format!("{}: would {what} ({why}, nothing sent)", rule.name));
            return true;
        }
        self.act_start(k, reading);
        true
    }

    fn act_start(&mut self, k: usize, reading: f64) {
        let rule = self.slots[k].rule.clone();
        let Some(con) = self.console.clone() else { return self.note_log("blocked", format!("{}: nothing to act on, the console is not connected to this part", rule.name)) };
        let lanes = self.lanes(&rule.to);
        if lanes.is_empty() && rule.then.needs_box() {
            return self.note_log("blocked", format!("{}: no connected box to act on", rule.name));
        }
        let (bx, ch) = (rule.to.bx.clone(), rule.to.ch.clone());
        let say = |m: &mut Manager, t: String| m.note_log("ok", format!("{}: {t}", rule.name));
        match &rule.then {
            Action::Stop => {
                self.bumped.clear();
                self.mine.clear();
                con.send("stopAll", json!({}));
                say(self, "stopped everything".into());
            }
            Action::Pause | Action::Play | Action::Next | Action::Prev => {
                let cmd = match rule.then {
                    Action::Pause => "pause",
                    Action::Play => "play",
                    Action::Next => "next",
                    _ => "prev",
                };
                con.send(cmd, json!({ "ch": ch, "box": bx }));
                say(self, describe(&rule.then, &rule.to));
            }
            Action::Session => {
                con.send(if con.session_running() { "sessionPause" } else { "sessionStart" }, json!({}));
                say(self, "started or paused the session".into());
            }
            Action::Override { delta, dur, wf } => {
                let room = lanes.iter().map(|l| self.room(l)).min().unwrap_or(0);
                let d = if *delta > 0 { (*delta).min(room) } else { *delta };
                con.send("override", json!({ "ch": ch, "delta": d, "dur": dur, "wf": wf, "box": bx }));
                for l in &lanes {
                    self.mine.insert(l.key.clone());
                }
                say(self, format!("{} for {dur} s on {}", if d > 0 { format!("+{d}") } else { d.to_string() }, who(&rule.to)));
                if d != *delta {
                    self.note_log("blocked", format!("{}: cut to the Pawprint limit of +{} (the rule asked for +{delta})", rule.name, self.saved.cap));
                }
            }
            Action::CancelOv => {
                con.send("cancelOverride", json!({ "ch": ch, "box": bx }));
                for l in &lanes {
                    self.mine.remove(&l.key);
                }
                say(self, "temporary change cancelled".into());
            }
            Action::Bump { delta } => {
                for l in &lanes {
                    let step = if *delta > 0 { (*delta).min(self.room(l)) } else { *delta };
                    if step != 0 {
                        con.send("bump", json!({ "ch": l.ch, "delta": step, "box": l.bx }));
                        let e = self.bumped.entry(l.key.clone()).or_insert(0);
                        *e = (*e + step).max(0);
                    }
                }
                say(self, format!("base level {} on {}", if *delta > 0 { format!("+{delta}") } else { delta.to_string() }, who(&rule.to)));
            }
            Action::Follow { .. } | Action::Ramp { .. } => {
                let now = Instant::now();
                self.slots[k].follow_at = None;
                self.slots[k].ramp_at = Some(now);
                if matches!(rule.then, Action::Follow { .. }) {
                    self.follow_step(k, reading, now);
                }
                say(self, format!("started: {}", describe(&rule.then, &rule.to)));
            }
        }
    }

    /// Strength follows the reading: a short override, refreshed while the rule lasts.
    fn follow_step(&mut self, k: usize, reading: f64, now: Instant) {
        let rule = self.slots[k].rule.clone();
        let Action::Follow { min, max } = rule.then else { return };
        if self.slots[k].follow_at.is_some_and(|t| now.duration_since(t) < Duration::from_millis(400)) {
            return;
        }
        let Some(con) = self.console.clone() else { return };
        let lanes = self.lanes(&rule.to);
        if lanes.is_empty() {
            return;
        }
        self.slots[k].follow_at = Some(now);
        let want = (min as f64 + (max - min) as f64 * reading).round() as i32;
        let room = lanes.iter().map(|l| self.room(l)).min().unwrap_or(0);
        con.send("override", json!({ "ch": rule.to.ch, "delta": want.min(room), "dur": 1, "wf": "SHADE", "box": rule.to.bx }));
        for l in &lanes {
            self.mine.insert(l.key.clone());
        }
    }

    fn tick_act(&mut self, k: usize, reading: f64, now: Instant) {
        let rule = self.slots[k].rule.clone();
        if !self.armed || rule.lim.dry {
            return;
        }
        match rule.then {
            Action::Follow { .. } => self.follow_step(k, reading, now),
            Action::Ramp { delta, every, upto } if self.slots[k].ramp_at.is_some_and(|t| now.duration_since(t).as_secs() >= every as u64) => {
                self.slots[k].ramp_at = Some(now);
                let Some(con) = self.console.clone() else { return };
                for l in self.lanes(&rule.to) {
                    let have = self.bumped.get(&l.key).copied().unwrap_or(0);
                    if have + delta <= upto.min(self.saved.cap) {
                        con.send("bump", json!({ "ch": l.ch, "delta": delta, "box": l.bx }));
                        self.bumped.insert(l.key.clone(), have + delta);
                    }
                }
            }
            _ => {}
        }
    }

    /// A rule that lasts has stopped: the extra strength is handed back, a creep stays where it got to.
    fn end_act(&mut self, k: usize) {
        let rule = self.slots[k].rule.clone();
        if !self.armed || rule.lim.dry {
            return;
        }
        match rule.then {
            Action::Follow { .. } => {
                if let Some(con) = self.console.clone() {
                    for l in self.lanes(&rule.to) {
                        if self.mine.remove(&l.key) {
                            con.send("cancelOverride", json!({ "ch": l.ch, "box": l.bx }));
                        }
                    }
                }
                self.note_log("ok", format!("{}: ended, the extra strength is handed back", rule.name));
            }
            Action::Ramp { .. } => self.note_log("ok", format!("{}: stopped creeping, the base level stays where it got to", rule.name)),
            _ => {}
        }
    }

    /// A Pawprint that was connected has gone. Its rules stop, and the person's choice is applied if any rule used it.
    pub(super) fn lost_link(&mut self, addr: &str) {
        let name = self.name_of(addr);
        let used: Vec<usize> = (0..self.slots.len()).filter(|&k| self.slots[k].rule.src == addr && self.slots[k].rule.on).collect();
        // rules that last end, handing back what they added, before the policy is applied
        for &k in &used {
            if self.slots[k].applied && self.slots[k].rt.active {
                self.end_act(k);
            }
            self.slots[k].rt.reset();
            self.slots[k].applied = false;
        }
        if used.is_empty() {
            return self.note_log("lost", format!("{name} lost its link. No rule uses it, so nothing changed on the console"));
        }
        if !self.armed {
            return self.note_log("lost", format!("{name} lost its link. Rules are switched off, so nothing changed on the console"));
        }
        let Some(con) = self.console.clone() else { return };
        match self.saved.on_loss.as_str() {
            "keep" => {
                for key in std::mem::take(&mut self.mine) {
                    if let Some((bx, ch)) = key.split_once('/') {
                        con.send("cancelOverride", json!({ "ch": ch, "box": bx }));
                    }
                }
                self.note_log("lost", format!("{name} lost its link: kept going, what its rules added was handed back"));
            }
            "lower" => {
                for l in self.lanes(&Target { bx: "all".into(), ch: "AB".into() }) {
                    con.send("bump", json!({ "ch": l.ch, "delta": -10, "box": l.bx }));
                }
                self.bumped.clear();
                self.mine.clear();
                self.note_log("lost", format!("{name} lost its link: every channel was lowered by 10"));
            }
            _ => {
                self.bumped.clear();
                self.mine.clear();
                con.send("stopAll", json!({}));
                self.note_log("lost", format!("{name} lost its link: everything was stopped"));
            }
        }
    }
}

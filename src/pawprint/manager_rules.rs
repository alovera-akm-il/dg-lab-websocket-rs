//! The manager's rules: feeding each reading to the rules that listen to that Pawprint, turning what they decide into the console's
//! own commands, and the safety limits around that (the on/off switch, the limit on what the Pawprints may add, the link-loss policy).
//! Nothing here sets a level itself: every action is a command the page could send, so the console's caps still apply.

use serde_json::{Value, json};

use super::{
    super::rules::{Action, Step, Target},
    *,
};

/// What one channel's stack comes to, to be sent as an override.
struct Plan {
    bx: String,
    ch: String,
    asked: i32,
    sent: i32,
    dur: u32,
    wf: String,
}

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
        Action::Override { delta, dur, wf, stack } => {
            format!("change {} by {} for {dur} s ({wf}){}", who(to), sign(*delta), if *stack { ", adding up when the same kind of trigger repeats" } else { "" })
        }
        Action::Follow { min, max } => format!("add {min} to {max} to {}, following the reading, while it lasts", who(to)),
        Action::CancelOv => format!("cancel the temporary change on {}", who(to)),
        Action::Bump { delta, stack } => format!("change the base level of {} by {}{}", who(to), sign(*delta), if *stack { ", adding up when the same kind of trigger repeats" } else { ", once" }),
        Action::Ramp { delta, every, upto, stack } => {
            format!("add {delta} to the base level of {} every {every} s, up to +{upto}{}", who(to), if *stack { "" } else { ", once" })
        }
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

    /// The override running on a channel, as the console's state shows it: `None` if the state does not say, `Some(None)` if there is
    /// none, else its waveform and change.
    fn override_of(&self, bx: &str, ch: &str) -> Option<Option<(String, i64)>> {
        let v: Value = serde_json::from_str(&self.state.borrow()).unwrap_or(Value::Null);
        let b = v.pointer("/state/boxes")?.as_array()?.iter().find(|b| b["key"].as_str() == Some(bx))?;
        let o = b.pointer(&format!("/overrides/{ch}"))?;
        Some(if o.is_null() { None } else { Some((o["wf"].as_str().unwrap_or("").to_string(), o["delta"].as_i64().unwrap_or(0))) })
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
                    self.given.retain(|(_, k), _| *k != format!("{key}/{ch}"));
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
        if !on {
            self.cancel_stacks();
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
                // an edit applies at once, and keeps what is running where it can: the switch is its own command, so an edit never flips it
                let old = self.slots[i].rule.clone();
                rule.on = old.on;
                let when_same = old.when == rule.when && old.src == rule.src;
                let unchanged = old.then == rule.then && old.to == rule.to && old.lim.dry == rule.lim.dry;
                let same_run = old.to == rule.to
                    && old.lim.dry == rule.lim.dry
                    && matches!((&old.then, &rule.then), (Action::Follow { .. }, Action::Follow { .. }) | (Action::Ramp { .. }, Action::Ramp { .. }));
                if self.slots[i].applied && self.slots[i].rt.active && !(when_same && (unchanged || same_run)) {
                    self.end_act(i);
                    self.slots[i].applied = false;
                }
                if rule.lim.dry && !old.lim.dry {
                    self.unstack(rule.id);
                }
                self.slots[i].rule = rule.clone();
                if !when_same {
                    self.slots[i].rt.reset();
                    self.slots[i].applied = false;
                }
                // a lasting rule whose condition still holds carries on under the new settings
                if when_same && rule.on && self.slots[i].rt.active && !self.slots[i].applied && rule.then.lasts() && self.armed && !rule.lim.dry && self.console.is_some() {
                    self.act_start(i, 1.0);
                    self.slots[i].applied = true;
                }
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
            self.unstack(id);
            self.given.retain(|(r, _), _| *r != id);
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
                self.unstack(id);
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
                self.given.clear();
                self.mine.clear();
                self.stacks.clear();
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
            Action::Override { delta, dur, wf, stack } => {
                let now = Instant::now();
                let kind = rule.trigger_kind();
                let (mut layers, mut plans) = (1, Vec::new());
                for l in &lanes {
                    // only the same kind of trigger stacks: anything else replaces what is running, as the console does
                    let live = self.stacks.get(&l.key).is_some_and(|st| st.kind == kind && st.items.iter().any(|i| i.ends > now));
                    if !(*stack && live) {
                        self.stacks.remove(&l.key);
                    }
                    let st = self.stacks.entry(l.key.clone()).or_insert_with(|| Stack { kind: kind.clone(), wf: wf.clone(), items: Vec::new(), sent: 0, sent_at: now });
                    st.items.retain(|i| i.ends > now);
                    // stacking adds the change and starts the time again, for the whole stack
                    let ends = now + Duration::from_secs(*dur as u64);
                    st.items.iter_mut().for_each(|i| i.ends = ends);
                    st.items.push(StackItem { rule: rule.id, delta: *delta, ends });
                    st.wf = wf.clone();
                    layers = layers.max(st.items.len());
                    self.mine.insert(l.key.clone());
                    plans.extend(self.plan(&l.key, now));
                }
                self.emit(&plans);
                let sent = plans.last().map_or(0, |p| p.sent);
                let cut = plans.iter().any(|p| p.asked > 0 && p.sent < p.asked);
                let num = |d: i32| if d > 0 { format!("+{d}") } else { d.to_string() };
                say(self, format!("{} for {dur} s on {}{}", num(*delta), who(&rule.to), if layers > 1 { format!(", stacked {layers} deep, {} now", num(sent)) } else { String::new() }));
                if cut {
                    self.note_log("blocked", format!("{}: cut to the Pawprint limit of +{} (the rule asked for {})", rule.name, self.saved.cap, num(*delta)));
                }
            }
            Action::CancelOv => {
                con.send("cancelOverride", json!({ "ch": ch, "box": bx }));
                for l in &lanes {
                    self.mine.remove(&l.key);
                    self.stacks.remove(&l.key);
                }
                say(self, "temporary change cancelled".into());
            }
            Action::Bump { delta, stack } => {
                let mut held = 0;
                for l in &lanes {
                    if !*stack && self.given.contains_key(&(rule.id, l.key.clone())) {
                        held += 1;
                        continue;
                    }
                    let step = if *delta > 0 { (*delta).min(self.room(l)) } else { *delta };
                    if step != 0 {
                        con.send("bump", json!({ "ch": l.ch, "delta": step, "box": l.bx }));
                        let e = self.bumped.entry(l.key.clone()).or_insert(0);
                        *e = (*e + step).max(0);
                        let g = self.given.entry((rule.id, l.key.clone())).or_insert((0, 0));
                        *g = (g.0 + step, g.1 + 1);
                    }
                }
                let num = if *delta > 0 { format!("+{delta}") } else { delta.to_string() };
                if held > 0 && held == lanes.len() {
                    say(self, format!("base level of {} is already changed by this rule, so a repeat adds nothing", who(&rule.to)));
                } else {
                    say(self, format!("base level {num} on {}", who(&rule.to)));
                }
            }
            Action::Follow { .. } | Action::Ramp { .. } => {
                let now = Instant::now();
                self.slots[k].follow_at = None;
                if let Action::Ramp { stack: false, .. } = rule.then
                    && lanes.iter().any(|l| self.given.contains_key(&(rule.id, l.key.clone())))
                {
                    self.slots[k].ramp_at = None;
                    return say(self, "already crept up by this rule, so a repeat adds nothing".into());
                }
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
            self.stacks.remove(&l.key);
        }
    }

    fn tick_act(&mut self, k: usize, reading: f64, now: Instant) {
        let rule = self.slots[k].rule.clone();
        if !self.armed || rule.lim.dry {
            return;
        }
        match rule.then {
            Action::Follow { .. } => self.follow_step(k, reading, now),
            Action::Ramp { delta, every, upto, .. } if self.slots[k].ramp_at.is_some_and(|t| now.duration_since(t).as_secs() >= every as u64) => {
                self.slots[k].ramp_at = Some(now);
                let Some(con) = self.console.clone() else { return };
                for l in self.lanes(&rule.to) {
                    let have = self.bumped.get(&l.key).copied().unwrap_or(0);
                    if have + delta <= upto.min(self.saved.cap) {
                        con.send("bump", json!({ "ch": l.ch, "delta": delta, "box": l.bx }));
                        self.bumped.insert(l.key.clone(), have + delta);
                        let g = self.given.entry((rule.id, l.key.clone())).or_insert((0, 0));
                        *g = (g.0 + delta, g.1 + 1);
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

    // ---------- stacked temporary changes ----------

    /// Works out the one override a channel's stack comes to: the total of the layers still running, held to the limit on what the
    /// Pawprints may add, for as long as the longest layer has left. `None` if nothing is left of it.
    fn plan(&mut self, key: &str, now: Instant) -> Option<Plan> {
        let (bx, ch) = key.rsplit_once('/')?;
        let room = (self.saved.cap - self.bumped.get(key).copied().unwrap_or(0)).max(0);
        let st = self.stacks.get_mut(key)?;
        st.items.retain(|i| i.ends > now);
        if st.items.is_empty() {
            self.stacks.remove(key);
            self.mine.remove(key);
            return None;
        }
        let asked: i32 = st.items.iter().map(|i| i.delta).sum();
        let sent = if asked > 0 { asked.min(room) } else { asked }.clamp(-100, 100);
        let left = st.items.iter().map(|i| i.ends.saturating_duration_since(now)).max().unwrap_or_default();
        st.sent = sent;
        st.sent_at = now;
        Some(Plan { bx: bx.to_string(), ch: ch.to_string(), asked, sent, dur: (left.as_secs_f64().ceil() as u32).clamp(1, 600), wf: st.wf.clone() })
    }

    /// Sends the plans, as one command where a box's two channels are getting the same thing.
    fn emit(&mut self, plans: &[Plan]) {
        let Some(con) = self.console.clone() else { return };
        let mut done = vec![false; plans.len()];
        for (i, p) in plans.iter().enumerate() {
            if done[i] {
                continue;
            }
            let twin = (i + 1..plans.len()).find(|&j| !done[j] && plans[j].bx == p.bx && plans[j].ch != p.ch && (plans[j].sent, plans[j].dur, &plans[j].wf) == (p.sent, p.dur, &p.wf));
            let ch = if let Some(j) = twin {
                done[j] = true;
                "AB"
            } else {
                p.ch.as_str()
            };
            con.send("override", json!({ "ch": ch, "delta": p.sent, "dur": p.dur, "wf": p.wf, "box": p.bx }));
        }
        self.dirty = true;
    }

    /// Sends every stack again (the limit changed).
    pub(super) fn restack(&mut self, now: Instant) {
        let keys: Vec<String> = self.stacks.keys().cloned().collect();
        let plans: Vec<Plan> = keys.iter().filter_map(|k| self.plan(k, now)).collect();
        self.emit(&plans);
    }

    /// Layers that run out drop off, and the smaller total is sent. A channel the person took over, or ended, is let go.
    pub(super) fn stacks_tick(&mut self, now: Instant) {
        if self.stacks.is_empty() {
            return;
        }
        let due: Vec<String> = self.stacks.iter().filter(|(_, st)| st.items.iter().any(|i| i.ends <= now)).map(|(k, _)| k.clone()).collect();
        let plans: Vec<Plan> = due.iter().filter_map(|k| self.plan(k, now)).collect();
        self.emit(&plans);
        if now.duration_since(self.stack_check) < Duration::from_millis(500) {
            return;
        }
        self.stack_check = now;
        let Some(con) = self.console.clone() else { return };
        let mine: Vec<(String, String, i32)> = self.stacks.iter().filter(|(_, st)| now.duration_since(st.sent_at) > Duration::from_millis(1500)).map(|(k, st)| (k.clone(), st.wf.clone(), st.sent)).collect();
        for (key, wf, sent) in mine {
            let Some((bx, ch)) = key.rsplit_once('/') else { continue };
            // an override that is not the one that was sent is the person's: it wins, and stacking stops
            let taken = match con.override_of(bx, ch) {
                None => false,
                Some(None) => true,
                Some(Some((w, d))) => w != wf || d != sent as i64,
            };
            if taken {
                self.stacks.remove(&key);
                self.mine.remove(&key);
                self.note_log("ok", format!("{key}: a change made on the page took over, so stacking stopped there"));
            }
        }
    }

    /// Takes a rule's layers out of every stack (it was turned off, deleted or made a dry run), sending the smaller total, or handing
    /// the channel back if nothing is left.
    fn unstack(&mut self, rule: u32) {
        let now = Instant::now();
        let keys: Vec<String> = self.stacks.iter().filter(|(_, st)| st.items.iter().any(|i| i.rule == rule)).map(|(k, _)| k.clone()).collect();
        let mut plans = Vec::new();
        for key in keys {
            if let Some(st) = self.stacks.get_mut(&key) {
                st.items.retain(|i| i.rule != rule);
            }
            match self.plan(&key, now) {
                Some(p) => plans.push(p),
                None => {
                    if let (Some(con), Some((bx, ch))) = (self.console.clone(), key.rsplit_once('/')) {
                        con.send("cancelOverride", json!({ "ch": ch, "box": bx }));
                    }
                }
            }
        }
        self.emit(&plans);
    }

    /// Hands back every channel a stack is holding.
    fn cancel_stacks(&mut self) {
        let Some(con) = self.console.clone() else { return self.stacks.clear() };
        for key in std::mem::take(&mut self.stacks).into_keys() {
            if let Some((bx, ch)) = key.rsplit_once('/') {
                con.send("cancelOverride", json!({ "ch": ch, "box": bx }));
            }
            self.mine.remove(&key);
        }
    }

    /// For the page: how many layers of this rule's stack are running and what they come to.
    pub(super) fn stack_of(&self, rule: u32) -> Value {
        let mine: Vec<&Stack> = self.stacks.values().filter(|st| st.items.iter().any(|i| i.rule == rule)).collect();
        if mine.is_empty() {
            // a rule that changes the base level: what it has added so far, and in how many steps
            let given: Vec<&(i32, u32)> = self.given.iter().filter(|((r, _), _)| *r == rule).map(|(_, g)| g).collect();
            if given.is_empty() {
                return Value::Null;
            }
            return json!({ "layers": given.iter().map(|g| g.1).max().unwrap_or(0), "total": given.iter().map(|g| g.0).max().unwrap_or(0), "permanent": true });
        }
        json!({ "layers": mine.iter().map(|st| st.items.len()).max().unwrap_or(0), "total": mine.iter().map(|st| st.sent).max().unwrap_or(0) })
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
                self.stacks.clear();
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
                self.given.clear();
                self.mine.clear();
                self.stacks.clear();
                self.note_log("lost", format!("{name} lost its link: every channel was lowered by 10"));
            }
            _ => {
                self.bumped.clear();
                self.given.clear();
                self.mine.clear();
                self.stacks.clear();
                con.send("stopAll", json!({}));
                self.note_log("lost", format!("{name} lost its link: everything was stopped"));
            }
        }
    }
}

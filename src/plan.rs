//! Plan → review → apply → verify.
//!
//! A plan is a file: the exact requests, what each changes in money, what must still be true
//! before it is sent (`guards`), how to find out whether a lost request arrived (`probe`), and what
//! must be true afterwards (`expect`). Its code is a hash of all of that, so what is approved is
//! what runs. A journal beside it records each step before it is sent and after it is answered, so
//! a crash, a timeout or a closed laptop never leads to sending something twice.

use crate::api::{Api, Body, encode};
use crate::config::{Approval, Policy, home, private_options, write_private};
use crate::fail::{Exit, Fail, Res};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Plan {
    pub id: String,
    pub title: String,
    pub created: String,
    /// The install and business it was made for: it never runs anywhere else.
    pub url: String,
    #[serde(default)]
    pub business: Option<String>,
    pub steps: Vec<Step>,
    /// What the planner left out, and why: the part a person has to look at.
    #[serde(default)]
    pub left_out: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Step {
    /// A name later steps can use for this one's record (`@label`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// It moves money, so an amount limit applies even when no amount is stated.
    #[serde(default)]
    pub money: bool,
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub body: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<Check>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect: Vec<Check>,
    pub probe: Probe,
    /// The earlier steps it must wait for (by position); left out, all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<usize>>,
    /// How the business's totals (outstanding, draft) move, by currency.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effect: BTreeMap<String, Decimal>,
}

/// "GET path, and the value at `at` is `is`." Numbers compare as numbers ("200.00" is 200).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Check {
    pub path: String,
    pub at: String,
    pub is: Value,
    pub what: String,
}

/// How to learn whether a request whose answer was lost was carried out.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Probe {
    /// Sending it again can't do it twice: the server keeps the request id with the record and
    /// answers a repeat with the first result, or the request only sets something.
    Replay,
    /// It is done when a record it bills points at what was made (`at` holds the new id).
    Linked { path: String, at: String },
    /// It is done when a record shows it. `result` points at the id of what it made.
    Shows { check: Check },
    /// It makes a record: look for one made since the plan started, with the same values.
    Created { resource: String },
    /// It sets values: done when the record has them, and setting them again changes nothing.
    Reflects { path: String },
    /// It deletes: done when the record is gone.
    Gone { path: String },
    /// Nothing in the books shows it (an email, say). A person has to decide.
    #[default]
    Nothing,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Entry {
    /// Written before the first request: the totals, and this computer's clock (Unix seconds).
    Start {
        totals: BTreeMap<String, Decimal>,
        at: i64,
    },
    Sending {
        step: usize,
    },
    Done {
        step: usize,
        id: Option<String>,
        data: Value,
        how: String,
    },
    /// The server said no: nothing was changed.
    Refused {
        step: usize,
        message: String,
    },
    Verified {
        ok: bool,
    },
}

pub fn random_id() -> String {
    // std's RandomState is seeded from the system's random source.
    let r = std::collections::hash_map::RandomState::new();
    let mut h = r.build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    format!("{:016x}", h.finish())
}

pub fn decimal(v: &Value) -> Option<Decimal> {
    match v {
        Value::Number(n) => n.to_string().parse().ok().or_else(|| Decimal::from_scientific(&n.to_string()).ok()),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Equal as the books see it: 200, "200" and "200.00" are one amount; missing and null are one.
pub fn same(a: &Value, b: &Value) -> bool {
    match (decimal(a), decimal(b)) {
        // Two texts are compared as texts: invoice "0012" isn't invoice "12".
        (Some(x), Some(y)) if !(a.is_string() && b.is_string() && !money_like(a, b)) => x == y,
        _ => a == b,
    }
}
fn money_like(a: &Value, b: &Value) -> bool {
    let dotted = |v: &Value| v.as_str().is_some_and(|s| s.contains('.'));
    dotted(a) || dotted(b)
}

/// Where a plan's file is: finished ones move to `plans/done`, so the open ones stay quick to read.
fn file(id: &str, ext: &str) -> Res<PathBuf> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(Fail::usage(format!("{id:?} isn't a plan id")));
    }
    let plans = home()?.join("plans");
    let done = plans.join("done").join(format!("{id}.{ext}"));
    Ok(if done.exists() { done } else { plans.join(format!("{id}.{ext}")) })
}

/// Held while a plan's journal is written, so that two programs never apply it at once. It has a file
/// of its own because Windows lets nobody else read a locked one.
fn lock(id: &str) -> Res<std::fs::File> {
    let f = private_options().create(true).write(true).truncate(false).open(file(id, "lock")?)?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(Fail::new(Exit::Conflict, "running", "this plan is being applied by another process"))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

impl Plan {
    pub fn new(api: &Api, title: impl Into<String>, steps: Vec<Step>, left_out: Vec<String>) -> Plan {
        let now = jiff::ZonedDateTime::now();
        Plan {
            id: format!("{}-{}", now.strftime("%Y%m%d"), &random_id()[..6]),
            title: title.into(),
            created: now.timestamp().to_string(),
            url: api.base.clone(),
            business: api.business.clone(),
            steps,
            left_out,
        }
    }

    /// Eight characters that stand for exactly this plan.
    pub fn code(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("a plan is plain data");
        Sha256::digest(bytes).iter().take(4).map(|b| format!("{b:02x}")).collect()
    }

    /// What it asks for, whenever it was made: tells a repeat of an unfinished change from a new one.
    fn request_key(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.url.as_bytes());
        h.update(self.business.as_deref().unwrap_or("").as_bytes());
        for s in &self.steps {
            let mut body = s.body.clone();
            if let Value::Object(b) = &mut body {
                b.shift_remove("requestId");
                b.shift_remove("clientRequestId");
            }
            h.update(format!("{}\n{}\n{body}\n", s.method, s.path));
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn save(&self) -> Res<()> {
        write_private(&file(&self.id, "json")?, &serde_json::to_vec_pretty(self).expect("plain data"))
    }

    pub fn load(id: &str) -> Res<Plan> {
        let bytes = std::fs::read(file(id, "json")?).map_err(|_| {
            Fail::new(Exit::NotFound, "no_plan", format!("there is no plan {id}")).hint("List them with: bosbooks plan list")
        })?;
        serde_json::from_slice(&bytes).map_err(|e| Fail::new(Exit::Other, "bad_plan", format!("plan {id}: {e}")))
    }

    /// The open plans, or the finished ones; newest first.
    pub fn all(finished: bool) -> Res<Vec<Plan>> {
        let dir = home()?.join(if finished { "plans/done" } else { "plans" });
        let mut out = vec![];
        if let Ok(files) = std::fs::read_dir(dir) {
            for f in files.flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".json").filter(|n| !n.starts_with('.')) {
                    out.extend(Plan::load(id).ok());
                }
            }
        }
        out.sort_by(|a, b| b.created.cmp(&a.created));
        Ok(out)
    }

    pub fn journal(&self) -> Res<Vec<Entry>> {
        let text = match std::fs::read_to_string(file(&self.id, "log")?) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        // A crash can cut the last line short. The request it announces was then never sent.
        Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    /// `empty`, `ready`, `unfinished`, `unknown`, `done`: from the journal.
    pub fn state(&self) -> Res<&'static str> {
        if self.steps.is_empty() {
            return Ok("empty");
        }
        let p = Progress::read(self)?;
        Ok(if p.done.len() == self.steps.len() {
            "done"
        } else if !p.sending.is_empty() {
            "unknown"
        } else if p.start.is_some() {
            "unfinished"
        } else {
            "ready"
        })
    }

    /// An earlier try of the same change whose outcome was never settled.
    pub fn unsettled_twin(&self) -> Res<Option<Plan>> {
        let key = self.request_key();
        for p in Plan::all(false)? {
            if p.id != self.id && p.steps.len() == self.steps.len() && p.request_key() == key && p.state()? == "unknown" {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    /// Removes a change that was refused, with its journal.
    pub fn forget(&self) -> Res<()> {
        for ext in ["json", "log", "lock"] {
            let f = file(&self.id, ext)?;
            if f.exists() {
                std::fs::remove_file(f)?;
            }
        }
        Ok(())
    }

    pub fn discard(&self) -> Res<()> {
        let started = || Fail::new(Exit::Refused, "plan_started", "this plan has started, and its record is what prevents a double change");
        if self.state()? != "ready" {
            return Err(started());
        }
        let _lock = lock(&self.id)?;
        let state = self.state()?;
        if state != "ready" {
            if state == "done" {
                let _ = std::fs::remove_file(file(&self.id, "lock")?);
            }
            return Err(started());
        }
        self.forget()
    }
}

#[derive(Default)]
struct Progress {
    start: Option<(BTreeMap<String, Decimal>, i64)>,
    sending: HashSet<usize>,
    done: BTreeMap<usize, (Option<String>, Value)>,
}
impl Progress {
    fn read(plan: &Plan) -> Res<Progress> {
        let mut p = Progress::default();
        for e in plan.journal()? {
            match e {
                Entry::Start { totals, at } => p.start = Some((totals, at)),
                Entry::Sending { step } => {
                    p.sending.insert(step);
                }
                Entry::Done { step, id, data, .. } => {
                    p.sending.remove(&step);
                    p.done.insert(step, (id, data));
                }
                Entry::Refused { step, .. } => {
                    p.sending.remove(&step);
                }
                Entry::Verified { .. } => {}
            }
        }
        Ok(p)
    }
}

/// `@label` or `@label.field` used in a body or path.
pub fn labels_in(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            if let Some((l, _)) = label_ref(s) {
                out.push(l.to_string());
            }
        }
        Value::Array(a) => a.iter().for_each(|x| labels_in(x, out)),
        Value::Object(o) => o.values().for_each(|x| labels_in(x, out)),
        _ => {}
    }
}
fn label_ref(s: &str) -> Option<(&str, Option<&str>)> {
    let rest = s.strip_prefix('@')?;
    let (label, field) = match rest.split_once('.') {
        Some((l, f)) => (l, Some(f)),
        None => (rest, None),
    };
    let word = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (word(label) && field.is_none_or(word)).then_some((label, field))
}
pub fn is_label(s: &str) -> bool {
    label_ref(s).is_some()
}
impl Step {
    pub fn needs(&self) -> Vec<String> {
        let mut out = vec![];
        labels_in(&self.body, &mut out);
        for part in self.path.split('/') {
            labels_in(&json!(part), &mut out);
        }
        out
    }
}

pub struct Outcome {
    pub done: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub problems: Vec<String>,
    pub ids: Vec<(String, Option<String>)>,
    pub totals: Vec<(String, Decimal, Decimal, Decimal)>,
    /// The last step's record, for a single change.
    pub data: Value,
}

pub struct Runner<'a> {
    pub api: &'a Api,
    pub plan: &'a Plan,
    pub jobs: usize,
    /// Says each step as it finishes (a terminal).
    pub say: &'a (dyn Fn(&str) + Sync),
}

type Done = Mutex<BTreeMap<usize, (Option<String>, Value)>>;

impl Runner<'_> {
    pub fn apply(&self, policy: &Policy) -> Res<Outcome> {
        let plan = self.plan;
        if plan.url != self.api.base || plan.business != self.api.business {
            return Err(Fail::new(Exit::Refused, "other_books", format!("this plan was made for {}", plan.url))
                .hint("Choose that install with --profile."));
        }
        if self.api.read_only {
            return Err(Fail::new(Exit::Refused, "read_only", "read-only mode: the plan was not applied"));
        }
        for (i, s) in plan.steps.iter().enumerate() {
            if s.money || s.amount.is_some() {
                policy.check_amount(&format!("step {} ({})", i + 1, s.title), s.amount, s.currency.as_deref())?;
            }
        }

        crate::config::make_private_dir(&home()?.join("plans"))?;
        let _lock = lock(&plan.id)?;
        let log = private_options().create(true).append(true).open(file(&plan.id, "log")?)?;
        let ends_whole = std::fs::read(file(&plan.id, "log")?)?.last().is_none_or(|b| *b == b'\n');
        let log = Mutex::new(log);
        if !ends_whole {
            log.lock().unwrap().write_all(b"\n")?;
        }
        let write = |e: &Entry| -> Res<()> {
            let mut f = log.lock().unwrap();
            f.write_all(format!("{}\n", serde_json::to_string(e).expect("plain data")).as_bytes())?;
            f.sync_data()?;
            Ok(())
        };

        let mut progress = Progress::read(plan)?;
        let skipped = progress.done.len();
        if skipped == plan.steps.len() {
            return Err(Fail::new(Exit::Conflict, "already_done", "this plan is already applied; nothing was sent"));
        }
        self.check_guards(&progress)?;
        let (totals, since) = match progress.start.take() {
            Some(s) => s,
            None => {
                let totals = self.totals()?;
                let at = jiff::Timestamp::now().as_second();
                write(&Entry::Start { totals: totals.clone(), at })?;
                (totals, at)
            }
        };

        let mut recovered = 0;
        let mut problems = vec![];
        let done: Done = Mutex::new(std::mem::take(&mut progress.done));
        let raw: Mutex<BTreeMap<usize, Value>> = Mutex::new(BTreeMap::new());
        let mut unsure: HashSet<usize> = progress.sending;
        let mut tries: HashMap<usize, u8> = HashMap::new();
        let mut pending: Vec<usize> = (0..plan.steps.len()).filter(|i| !done.lock().unwrap().contains_key(i)).collect();

        while !pending.is_empty() {
            // First settle what may have happened, one at a time, with nothing else in the air.
            let mut doubtful: Vec<usize> = pending.iter().copied().filter(|i| unsure.contains(i)).collect();
            doubtful.sort_unstable();
            for i in doubtful {
                match self.probe(i, since, &done)? {
                    Some((id, data, full)) => {
                        write(&Entry::Done { step: i, id: id.clone(), data: data.clone(), how: "found in the books".into() })?;
                        (self.say)(&format!("✓ {} (it had arrived; not sent again)", plan.steps[i].title));
                        done.lock().unwrap().insert(i, (id, data));
                        raw.lock().unwrap().insert(i, full);
                        pending.retain(|x| *x != i);
                        recovered += 1;
                    }
                    None => {
                        unsure.remove(&i);
                    }
                }
            }
            let ready = self.ready(&pending, &done);
            if ready.is_empty() {
                break;
            }
            let queue = Mutex::new(ready.into_iter());
            let failed: Mutex<Vec<(usize, Fail)>> = Mutex::new(vec![]);
            let lost: Mutex<HashSet<usize>> = Mutex::new(HashSet::new());
            std::thread::scope(|scope| {
                for _ in 0..self.jobs.max(1) {
                    scope.spawn(|| {
                        loop {
                            if !failed.lock().unwrap().is_empty() {
                                return;
                            }
                            let Some(i) = queue.lock().unwrap().next() else { return };
                            match self.run(i, &done, &write) {
                                Ok((id, data, full)) => {
                                    (self.say)(&format!("✓ {}", plan.steps[i].title));
                                    done.lock().unwrap().insert(i, (id, data));
                                    raw.lock().unwrap().insert(i, full);
                                }
                                Err(f) if f.maybe_applied => {
                                    lost.lock().unwrap().insert(i);
                                }
                                Err(f) => failed.lock().unwrap().push((i, f)),
                            }
                        }
                    });
                }
            });
            pending.retain(|i| !done.lock().unwrap().contains_key(i));
            let lost = lost.into_inner().unwrap();
            if let Some((i, mut f)) = failed.into_inner().unwrap().into_iter().next() {
                f.message = format!("step {} ({}): {}", i + 1, plan.steps[i].title, f.message);
                let n = done.lock().unwrap().len();
                let hint = format!("{n} of {} steps are done. After fixing the cause: bosbooks plan apply {}", plan.steps.len(), plan.id);
                f.hint = Some(match f.hint.take() {
                    Some(h) => format!("{h} {hint}"),
                    None => hint,
                });
                return Err(f);
            }
            for i in &lost {
                let n = tries.entry(*i).or_default();
                *n += 1;
                if *n == 3 {
                    let mut f = Fail::new(
                        Exit::Network,
                        "unknown_outcome",
                        format!("step {} ({}) was sent 3 times without an answer", i + 1, plan.steps[*i].title),
                    );
                    f.maybe_applied = true;
                    return Err(f.hint(format!("It can't be made twice. When the server answers again: bosbooks plan apply {}", plan.id)));
                }
            }
            unsure.extend(lost);
        }

        // Verify: every record as planned, then the business's totals.
        let done = done.into_inner().unwrap();
        let place = |c: &Check, id: &Option<String>| c.path.replace("{id}", &encode(id.as_deref().unwrap_or("")));
        let paths: HashSet<String> = plan
            .steps
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((s, &done.get(&i)?.0)))
            .flat_map(|(s, id)| s.expect.iter().map(move |c| place(c, id)))
            .collect();
        let books = self.api.get_many(&paths.iter().map(String::as_str).collect::<Vec<_>>())?;
        for (i, s) in plan.steps.iter().enumerate() {
            let Some((id, data)) = done.get(&i) else { continue };
            for c in &s.expect {
                let found = books[place(c, id).as_str()].pointer(&c.at).unwrap_or(&Value::Null);
                if !same(found, &c.is) {
                    problems.push(format!("{}: {} is {}, expected {}", s.title, c.what, text(found), text(&c.is)));
                }
            }
            if let Probe::Created { .. } = s.probe {
                let body = self.fill(&s.body, &done);
                problems.extend(not_kept(&body, data).into_iter().map(|p| format!("{}: {p}", s.title)));
            }
        }
        let mut moved = vec![];
        let mut effect: BTreeMap<&String, Decimal> = BTreeMap::new();
        for s in &plan.steps {
            for (k, d) in &s.effect {
                *effect.entry(k).or_default() += *d;
            }
        }
        if !effect.is_empty() {
            let after = self.totals()?;
            for (k, planned) in effect {
                let (b, a) = (totals.get(k).copied().unwrap_or_default(), after.get(k).copied().unwrap_or_default());
                if a - b != planned {
                    problems.push(format!(
                        "{k} moved by {}, planned {planned}. If nobody else changed the books meanwhile, look into it.",
                        a - b
                    ));
                }
                moved.push((k.clone(), b, a, planned));
            }
        }
        write(&Entry::Verified { ok: problems.is_empty() })?;
        self.put_away()?;
        let ids = plan.steps.iter().enumerate().map(|(i, s)| (s.title.clone(), done.get(&i).and_then(|d| d.0.clone()))).collect();
        let last = plan.steps.len() - 1;
        let data = raw.into_inner().unwrap().remove(&last).or_else(|| done.get(&last).map(|d| d.1.clone())).unwrap_or(Value::Null);
        Ok(Outcome { done: done.len() - skipped, recovered, skipped, problems, ids, totals: moved, data })
    }

    /// The pending steps whose earlier steps are all done.
    fn ready(&self, pending: &[usize], done: &Done) -> Vec<usize> {
        let done = done.lock().unwrap();
        let free = |i: usize| match &self.plan.steps[i].after {
            Some(v) => v.iter().all(|j| done.contains_key(j)),
            None => (0..i).all(|j| done.contains_key(&j)),
        };
        pending.iter().copied().filter(|i| free(*i)).collect()
    }

    fn put_away(&self) -> Res<()> {
        let dir = home()?.join("plans").join("done");
        crate::config::make_private_dir(&dir)?;
        for ext in ["log", "json"] {
            let from = file(&self.plan.id, ext)?;
            // A single change that is over before it is saved has no plan file.
            if from.exists() {
                std::fs::rename(from, dir.join(format!("{}.{ext}", self.plan.id)))?;
            }
        }
        // Every step is in the journal by now, so whoever comes next finds nothing left to do.
        let _ = std::fs::remove_file(file(&self.plan.id, "lock")?);
        Ok(())
    }

    /// Everything the plan relied on must still be true, checked before anything is sent. For a
    /// record several steps change, the first of them still to run says what it should be now.
    fn check_guards(&self, p: &Progress) -> Res<()> {
        let mut seen: HashSet<(&str, &str)> = HashSet::new();
        let mut first: Vec<&Check> = vec![];
        for (i, s) in self.plan.steps.iter().enumerate() {
            // A step that may have run is settled by its probe, and what it changed is unknown.
            if p.sending.contains(&i) {
                seen.extend(s.guards.iter().map(|g| (g.path.as_str(), g.at.as_str())));
            } else if !p.done.contains_key(&i) {
                first.extend(s.guards.iter().filter(|g| seen.insert((&g.path, &g.at))));
            }
        }
        let paths: Vec<&str> = first.iter().map(|c| c.path.as_str()).collect::<HashSet<_>>().into_iter().collect();
        let got = self.api.get_many(&paths)?;
        let stale: Vec<String> = first
            .iter()
            .filter_map(|c| {
                let now = got[c.path.as_str()].pointer(&c.at).unwrap_or(&Value::Null);
                (!same(now, &c.is)).then(|| format!("{} was {}, now {}", c.what, text(&c.is), text(now)))
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        Err(Fail::new(
            Exit::Conflict,
            "stale",
            format!("the books changed since this plan was made; nothing was sent: {}", stale.join("; ")),
        )
        .hint("Make the plan again and review the new one."))
    }

    fn fill(&self, v: &Value, done: &BTreeMap<usize, (Option<String>, Value)>) -> Value {
        match v {
            Value::String(s) => {
                let Some((label, field)) = label_ref(s) else { return v.clone() };
                let Some(i) = self.plan.steps.iter().position(|s| s.label.as_deref() == Some(label)) else { return v.clone() };
                match (done.get(&i), field) {
                    (Some((id, _)), None) => json!(id),
                    (Some((_, data)), Some(f)) => data.get(f).cloned().unwrap_or(Value::Null),
                    (None, _) => v.clone(),
                }
            }
            Value::Array(a) => a.iter().map(|x| self.fill(x, done)).collect(),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), self.fill(x, done))).collect()),
            _ => v.clone(),
        }
    }

    fn fill_path(&self, path: &str, done: &BTreeMap<usize, (Option<String>, Value)>) -> Res<String> {
        let mut out = vec![];
        for part in path.split('/') {
            out.push(if label_ref(part).is_some() {
                match self.fill(&json!(part), done) {
                    Value::String(s) if s != part => encode(&s),
                    _ => return Err(Fail::usage(format!("{part} has no record to stand for"))),
                }
            } else {
                part.to_string()
            });
        }
        Ok(out.join("/"))
    }

    fn run(&self, i: usize, done: &Done, write: &(dyn Fn(&Entry) -> Res<()> + Sync)) -> Res<(Option<String>, Value, Value)> {
        let s = &self.plan.steps[i];
        let (path, body) = {
            let d = done.lock().unwrap();
            (self.fill_path(&s.path, &d)?, self.fill(&s.body, &d))
        };
        write(&Entry::Sending { step: i })?;
        let body = if body.is_null() { Body::None } else { Body::Json(&body) };
        let answer = self.api.send(&s.method, &path, &vec![], body).and_then(|a| {
            // Carried out, but unreadable: the books say what happened.
            a.json().map_err(|mut f| {
                f.maybe_applied = true;
                f
            })
        });
        let answer = match answer {
            // The server's own "it didn't work" with a 200.
            Ok(v) if v["ok"] == json!(false) => {
                let mut f = Fail::new(Exit::Conflict, "refused", v["error"].as_str().unwrap_or("the server refused it"));
                f.details = Box::new(v);
                Err(f)
            }
            other => other,
        };
        match answer {
            Ok(v) => {
                let id = made(&v);
                let data = keep(&v);
                write(&Entry::Done { step: i, id: id.clone(), data: data.clone(), how: "sent".into() })?;
                Ok((id, data, v))
            }
            Err(f) if f.maybe_applied => Err(f),
            Err(f) => {
                write(&Entry::Refused { step: i, message: f.message.clone() })?;
                Err(f)
            }
        }
    }

    /// Whether a step whose answer was lost was carried out. `None`: it wasn't, send it.
    fn probe(&self, i: usize, since: i64, done: &Done) -> Res<Option<(Option<String>, Value, Value)>> {
        let s = &self.plan.steps[i];
        let d = done.lock().unwrap().clone();
        let cant = |mut f: Fail| {
            f.message = format!("step {} ({}) may have been carried out, and checking failed: {}", i + 1, s.title, f.message);
            f.exit = Exit::Network;
            f.code = "unknown_outcome";
            f.maybe_applied = true;
            f.hint(format!("Nothing will be sent twice. When the server is back: bosbooks plan apply {}", self.plan.id))
        };
        match &s.probe {
            Probe::Replay => Ok(None),
            Probe::Linked { path, at } => {
                let v = self.api.get(&self.fill_path(path, &d)?).map_err(cant)?;
                Ok(v.pointer(at).and_then(id_text).map(|id| (Some(id), Value::Null, Value::Null)))
            }
            Probe::Shows { check } => {
                let v = self.api.get(&self.fill_path(&check.path, &d)?).map_err(cant)?;
                if !same(v.pointer(&check.at).unwrap_or(&Value::Null), &self.fill(&check.is, &d)) {
                    return Ok(None);
                }
                Ok(Some((None, keep(&v), v)))
            }
            Probe::Reflects { path } => {
                let v = self.api.get(&self.fill_path(path, &d)?).map_err(cant)?;
                let raw = v.get("data").filter(|x| x.is_object()).unwrap_or(&v);
                let (Value::Object(body), Value::Object(rec)) = (self.fill(&s.body, &d), raw) else { return Ok(None) };
                let all = body.iter().filter(|(k, _)| *k != "expectedVersion").all(|(k, x)| {
                    if k == "lines" {
                        x.as_array()
                            .zip(rec.get("lines").and_then(Value::as_array))
                            .is_some_and(|(a, b)| lines_match(a, b) && nothing_else_differs(a, b))
                    } else {
                        field_matches(k, x, rec).unwrap_or(false)
                    }
                });
                // Not (all) there: setting them now is safe, whichever happened.
                Ok(all.then(|| (made(&v), keep(&v), v)))
            }
            Probe::Gone { path } => match self.api.get(&self.fill_path(path, &d)?) {
                Err(f) if f.status == Some(404) => Ok(Some((None, Value::Null, Value::Null))),
                Err(f) => Err(cant(f)),
                Ok(v) => Ok((v.pointer("/data/visibilityState") == Some(&json!(1))).then(|| (made(&v), keep(&v), v))),
            },
            Probe::Created { resource } => {
                // Records this computer's plans are known to have made are not this step's.
                let mut taken = made_by_plans(self.plan, resource)?;
                taken.extend(d.iter().filter(|(n, _)| self.plan.steps[**n].probe.creates(resource)).filter_map(|(_, (id, _))| id.clone()));
                let body = self.fill(&s.body, &d);
                for offset in (0..).step_by(PAGE) {
                    let (limit, offset) = (PAGE.to_string(), offset.to_string());
                    let q = [("limit", limit.as_str()), ("offset", &offset), ("includeDeleted", "1"), ("includeArchived", "1")];
                    let v = self.api.get_q(&format!("/api/resources/{resource}"), &q).map_err(cant)?;
                    // The start by the server's clock, whatever this computer's says.
                    let since = since + self.api.server_time()? - jiff::Timestamp::now().as_second();
                    let rows = v["data"].as_array().map_or(&[][..], Vec::as_slice);
                    for r in rows {
                        let Some(id) = id_text(&r["sourceId"]).filter(|id| !taken.contains(id)) else { continue };
                        if !looks_like(&body, r) {
                            continue;
                        }
                        match self.made_at(resource, &id, r).map_err(cant)? {
                            // The clocks' seconds are cut off, and two of its machines may differ a little.
                            Some(at) if at + 2 >= since => return Ok(Some((Some(id), scalars(r), r.clone()))),
                            Some(_) => {}
                            None => {
                                return Err(cant(Fail::new(
                                    Exit::Network,
                                    "unknown_outcome",
                                    format!("{resource} {id} has the same values, and nothing says when it was made"),
                                )));
                            }
                        }
                    }
                    if rows.len() < PAGE {
                        break;
                    }
                }
                // Not there: it goes again with the same clientRequestId, which the server also
                // checks, in case the first is still being worked on.
                Ok(None)
            }
            Probe::Nothing => Err(Fail::new(
                Exit::Network,
                "unknown_outcome",
                format!("step {} ({}) may have been carried out, and nothing in the books shows it", i + 1, s.title),
            )
            .hint(format!(
                "Check it yourself, then: bosbooks plan settle {0} {1} done   (or: not-done), and bosbooks plan apply {0}",
                self.plan.id,
                i + 1
            ))),
        }
    }

    /// When a record was made, by the server's clock: its own date, its history, else its last change.
    fn made_at(&self, resource: &str, id: &str, r: &Value) -> Res<Option<i64>> {
        if let Some(at) = r["createdAt"].as_str().and_then(unix) {
            return Ok(Some(at));
        }
        match self.api.get(&format!("/api/resources/{resource}/{}/history", encode(id))) {
            Ok(v) => {
                let made = v["data"].as_array().into_iter().flatten().find(|e| e["action"] == "create").and_then(|e| e["at"].as_str());
                if let Some(at) = made.and_then(unix) {
                    return Ok(Some(at));
                }
            }
            Err(f) if f.status == Some(404) => {}
            Err(f) => return Err(f),
        }
        Ok(r["updatedAt"].as_str().and_then(unix))
    }

    /// Outstanding and draft by currency, for the currencies this plan moves.
    fn totals(&self) -> Res<BTreeMap<String, Decimal>> {
        let currencies: HashSet<&str> = self.plan.steps.iter().flat_map(|s| s.effect.keys()).filter_map(|k| k.split(' ').nth(1)).collect();
        let mut out = BTreeMap::new();
        for c in currencies {
            let v = self.api.get_q("/api/clients/list", &[("limit", "1"), ("kpiCurrency", c)])?;
            for k in ["outstanding", "draft"] {
                out.insert(format!("{k} {c}"), decimal(&v["data"]["kpis"][k]).unwrap_or_default());
            }
        }
        Ok(out)
    }
}

const PAGE: usize = 500;

/// A time as the server writes it, always UTC: with or without the Z, a T or a fraction.
fn unix(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z').replace(' ', "T");
    let at: jiff::civil::DateTime = s.parse().ok()?;
    Some(at.to_zoned_datetime(jiff::tz::TimeZone::UTC).ok()?.timestamp().as_second())
}

impl Probe {
    fn creates(&self, r: &str) -> bool {
        matches!(self, Probe::Created { resource } if resource == r)
    }
}

/// The ids other plans on this computer are known to have made in these books.
fn made_by_plans(but: &Plan, resource: &str) -> Res<HashSet<String>> {
    let mut out = HashSet::new();
    for p in Plan::all(false)?.into_iter().chain(Plan::all(true)?) {
        if p.id == but.id || p.url != but.url || p.business != but.business || !p.steps.iter().any(|s| s.probe.creates(resource)) {
            continue;
        }
        for (i, (id, _)) in Progress::read(&p)?.done {
            if p.steps.get(i).is_some_and(|s| s.probe.creates(resource)) {
                out.extend(id);
            }
        }
    }
    Ok(out)
}

/// A person's word on a step nothing in the books can settle.
pub fn settle(plan: &Plan, step: usize, done: bool) -> Res<()> {
    let _lock = lock(&plan.id)?;
    let i = step.checked_sub(1).filter(|i| *i < plan.steps.len()).ok_or_else(|| Fail::usage(format!("the plan has no step {step}")))?;
    if !Progress::read(plan)?.sending.contains(&i) {
        return Err(Fail::new(Exit::Conflict, "not_unknown", format!("step {step}'s outcome is already known")));
    }
    let e = if done {
        Entry::Done { step: i, id: None, data: Value::Null, how: "settled by a person".into() }
    } else {
        Entry::Refused { step: i, message: "settled by a person: it didn't happen".into() }
    };
    let mut f = private_options().append(true).open(file(&plan.id, "log")?)?;
    f.write_all(format!("\n{}\n", serde_json::to_string(&e).expect("plain data")).as_bytes())?;
    f.sync_data()?;
    Ok(())
}

/// May this plan run? A person says yes at a terminal, or whoever reviewed it passes its code.
pub fn approve(plan: &Plan, policy: &Policy, code: Option<&str>, single: bool, ask: impl FnOnce() -> Option<bool>) -> Res<()> {
    let human = policy.approval == Approval::Human;
    if single && !human {
        return Ok(());
    }
    if let Some(c) = code.filter(|_| !human) {
        return if c == plan.code() {
            Ok(())
        } else {
            Err(Fail::new(Exit::Refused, "wrong_code", format!("{c} isn't this plan's code: it isn't the plan that was reviewed"))
                .hint(format!("Read it again: bosbooks plan show {}", plan.id)))
        };
    }
    match ask() {
        Some(true) => Ok(()),
        Some(false) => Err(Fail::new(Exit::Refused, "declined", "not approved; nothing was sent")),
        None if human => Err(Fail::new(Exit::Refused, "needs_person", "this profile needs a person to approve each change at a terminal")
            .hint(format!("Ask them to run: bosbooks plan apply {}", plan.id))),
        None => Err(Fail::new(Exit::Refused, "needs_approval", "nothing was sent: the plan needs approval").hint(format!(
            "After reviewing it: bosbooks plan apply {} --approve {}",
            plan.id,
            plan.code()
        ))),
    }
}

/// The id of the record an answer is about.
fn made(v: &Value) -> Option<String> {
    ["/invoiceSourceId", "/expenseSourceId", "/incomeSourceId", "/data/sourceId", "/sourceId", "/data/id"]
        .iter()
        .find_map(|p| v.pointer(p).and_then(id_text))
}
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
fn keep(v: &Value) -> Value {
    scalars(v.get("data").filter(|d| d.is_object()).unwrap_or(v))
}
fn scalars(v: &Value) -> Value {
    let Value::Object(o) = v else { return Value::Null };
    Value::Object(o.iter().filter(|(_, x)| !x.is_object() && !x.is_array()).map(|(k, x)| (k.clone(), x.clone())).collect::<Map<_, _>>())
}

fn blank(v: &Value) -> bool {
    v.is_null() || v == ""
}

fn field_matches(key: &str, sent: &Value, record: &Map<String, Value>) -> Option<bool> {
    let got = record.get(key)?;
    if same(sent, got) || (blank(sent) && blank(got)) {
        return Some(true);
    }
    if matches!(key, "currencyCode" | "currency_code" | "unitCostCurrencyCode")
        && let (Some(a), Some(b)) = (sent.as_str(), got.as_str())
    {
        return Some(a.eq_ignore_ascii_case(b));
    }
    Some(key == "status" && sent == "sent" && got == "overdue" && record.get("displayStatus").and_then(Value::as_str) == Some("sent"))
}

fn lines_match(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            [
                ("name", "name"),
                ("description", "description"),
                ("qty", "quantity"),
                ("unitCost", "unitCostAmount"),
                ("debit", "debitAmount"),
                ("credit", "creditAmount"),
            ]
            .iter()
            .all(|(k, stored)| match (x.get(k), y.get(stored).or(y.get(k))) {
                (Some(v), Some(w)) => {
                    if blank(v) && blank(w) {
                        true
                    } else {
                        decimal(v).zip(decimal(w)).map_or(same(v, w), |(v, w)| v == w)
                    }
                }
                _ => true,
            })
        })
}

/// Beside what `lines_match` compares: the taxes, and that every other value sent is there. In doubt
/// it says no, and the change is sent again.
fn nothing_else_differs(sent: &[Value], stored: &[Value]) -> bool {
    const COMPARED: &[&str] = &["name", "description", "qty", "unitCost", "debit", "credit"];
    const TAXES: &[(&[&str], &str)] = &[
        (&["taxName1"], "taxName1"),
        (&["taxPercent1", "taxRate1"], "taxRate1"),
        (&["taxName2"], "taxName2"),
        (&["taxPercent2", "taxRate2"], "taxRate2"),
    ];
    let none = |v: &Value| blank(v) || decimal(v) == Some(Decimal::ZERO);
    sent.iter().zip(stored).all(|(x, y)| {
        TAXES.iter().all(|(ks, at)| {
            let v = ks.iter().find_map(|k| x.get(*k).filter(|v| !v.is_null())).unwrap_or(&Value::Null);
            same(v, &y[*at]) || (none(v) && none(&y[*at]))
        }) && x.as_object().into_iter().flatten().all(|(k, v)| {
            COMPARED.contains(&k.as_str()) || TAXES.iter().any(|(ks, _)| ks.contains(&k.as_str())) || y.get(k).is_some_and(|w| same(v, w))
        })
    })
}

/// The values that were sent and that the record holds differently. A name the record doesn't have
/// can't be compared and isn't reported.
pub fn not_kept(sent: &Value, record: &Value) -> Vec<String> {
    let (Value::Object(s), Value::Object(r)) = (sent, record) else { return vec![] };
    s.iter()
        .filter(|(_, v)| !v.is_object() && !v.is_array())
        .filter_map(|(k, v)| {
            let ok = field_matches(k, v, r)?;
            (!ok).then(|| format!("sent {k} {}, the books have {}", text(v), text(&r[k])))
        })
        .collect()
}

/// Whether a record is the one a request would have made: every value both have is equal, there is
/// at least one, and the lines (an invoice's) are the same lines in the same order.
fn looks_like(sent: &Value, record: &Value) -> bool {
    let (Value::Object(s), Value::Object(r)) = (sent, record) else { return false };
    let shared = s.iter().any(|(k, v)| !v.is_object() && !v.is_array() && !blank(v) && field_matches(k, v, r) == Some(true));
    let lines = match (s.get("lines").and_then(Value::as_array), r.get("lines").and_then(Value::as_array)) {
        (Some(a), Some(b)) => lines_match(a, b),
        _ => true,
    };
    shared && lines && not_kept(sent, record).is_empty()
}

pub fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "nothing".into(),
        _ => v.to_string(),
    }
}

impl Api {
    /// Several reads at once, by path.
    pub fn get_many(&self, paths: &[&str]) -> Res<HashMap<String, Value>> {
        let queue = Mutex::new(paths.iter());
        let out = Mutex::new(HashMap::new());
        let failed = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..paths.len().min(8) {
                scope.spawn(|| {
                    while failed.lock().unwrap().is_none() {
                        let Some(p) = queue.lock().unwrap().next() else { return };
                        match self.get(p) {
                            Ok(v) => drop(out.lock().unwrap().insert(p.to_string(), v)),
                            Err(f) => *failed.lock().unwrap() = Some(f),
                        }
                    }
                });
            }
        });
        match failed.into_inner().unwrap() {
            Some(f) => Err(f),
            None => Ok(out.into_inner().unwrap()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_and_numbers() {
        assert!(same(&json!("200.00"), &json!(200)));
        assert!(same(&json!(5654.2), &json!("5654.20")));
        assert!(same(&json!("1.5"), &json!("1.50")));
        assert!(!same(&json!("0012"), &json!("12")), "invoice numbers are text");
        assert!(!same(&json!("200.01"), &json!(200)));
        assert!(!same(&Value::Null, &json!(0)));
    }

    #[test]
    fn server_times() {
        let at = 1798177407;
        for s in ["2026-12-25T05:43:27.111Z", "2026-12-25 05:43:27", "2026-12-25T05:43:27"] {
            assert_eq!(unix(s), Some(at), "{s}");
        }
        assert_eq!(unix("soon"), None);
    }

    #[test]
    fn labels() {
        assert_eq!(label_ref("@acme"), Some(("acme", None)));
        assert_eq!(label_ref("@inv.amount"), Some(("inv", Some("amount"))));
        for not in ["jane@example.com", "@", "@a b", "acme", "@a."] {
            assert_eq!(label_ref(not), None, "{not}");
        }
    }

    #[test]
    fn values_the_server_changed() {
        let sent = json!({"amount": 10, "currencyCode": "EUR", "typo": 1, "notes": "", "lines": [1]});
        let kept = json!({"amount": "10.00", "currencyCode": "USD", "notes": null});
        assert_eq!(not_kept(&sent, &kept), ["sent currencyCode EUR, the books have USD"]);
    }

    #[test]
    fn finds_the_record_a_lost_request_made() {
        let sent = json!({"clientSourceId": "3", "lines": [{"name": "Design", "qty": 2, "unitCost": 50}]});
        let row = |cost: &str, client: &str| json!({"clientSourceId": client, "lines": [{"name": "Design", "quantity": "2", "unitCostAmount": cost}]});
        assert!(looks_like(&sent, &row("50.00", "3")));
        assert!(!looks_like(&sent, &row("51.00", "3")), "another invoice made at the same time");
        assert!(!looks_like(&sent, &row("50.00", "4")));
        assert!(!looks_like(&json!({"x": 1}), &json!({"y": 1})), "nothing to compare is no match");
    }

    #[test]
    fn bosbooks_normalizations_still_match() {
        let sent = json!({
            "clientSourceId": "3",
            "currencyCode": "usd",
            "status": "sent",
            "notes": "",
            "lines": [{"name": "Design", "description": "", "qty": 2, "unitCost": 50}],
        });
        let stored = json!({
            "clientSourceId": "3",
            "currencyCode": "USD",
            "status": "overdue",
            "displayStatus": "sent",
            "notes": null,
            "lines": [{"name": "Design", "description": null, "quantity": "2", "unitCostAmount": "50.00"}],
        });
        assert!(not_kept(&sent, &stored).is_empty(), "{:?}", not_kept(&sent, &stored));
        assert!(looks_like(&sent, &stored));
    }

    fn plan(body: Value) -> Plan {
        Plan {
            id: "t-1".into(),
            title: "t".into(),
            created: "now".into(),
            url: "https://a".into(),
            business: None,
            steps: vec![Step { method: "POST".into(), path: "/x".into(), body, ..Default::default() }],
            left_out: vec![],
        }
    }

    #[test]
    fn the_code_covers_the_requests() {
        assert_ne!(plan(json!({"amount": 1})).code(), plan(json!({"amount": 10})).code());
        assert_eq!(plan(json!({"amount": 1})).code(), plan(json!({"amount": 1})).code());
        let (a, b) = (plan(json!({"amount": 1, "requestId": "a"})), plan(json!({"amount": 1, "requestId": "b"})));
        assert_eq!(a.request_key(), b.request_key(), "the same change, asked for twice");
    }

    #[test]
    fn approval() {
        let p = plan(json!({}));
        let (normal, human) = (Policy::default(), Policy { approval: Approval::Human, ..Default::default() });
        let code = p.code();
        assert!(approve(&p, &normal, Some(&code), false, || None).is_ok());
        assert_eq!(approve(&p, &normal, Some("00000000"), false, || Some(true)).unwrap_err().code, "wrong_code");
        assert_eq!(approve(&p, &normal, None, false, || None).unwrap_err().code, "needs_approval");
        assert!(approve(&p, &normal, None, true, || None).is_ok(), "one change the person typed out");
        assert_eq!(approve(&p, &human, Some(&code), true, || None).unwrap_err().code, "needs_person", "a code can't stand in for a person");
        assert!(approve(&p, &human, None, true, || Some(true)).is_ok());
    }
}

//! `bosbooks dashboard`: what is owed and what needs attention, and the plans that settle it, on one
//! screen. It shows what `status` and `audit` say and applies plans the way `plan apply` does.

use crate::api::Api;
use crate::books::Period;
use crate::config::Policy;
use crate::fail::{Exit, Fail, Res};
use crate::out::{self, money};
use crate::plan::{self, Outcome, Plan, Runner, decimal, text};
use crate::work;
use jiff::ToSpan;
use jiff::civil::Date;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap};
use serde_json::Value;
use std::sync::mpsc;
use std::time::Duration;

/// What a background thread is asked for.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Job {
    Load,
    Credits,
    Reconcile,
    Invoices,
    MonthEnd,
}

#[derive(PartialEq, Debug)]
enum Do {
    Nothing,
    Quit,
    Work(Job),
    Apply,
}

enum Msg {
    Loaded(Res<(Vec<Value>, Vec<Value>)>),
    Planned(Res<Plan>),
    Said(String),
    Applied(Res<Outcome>, bool),
}

struct Dash {
    title: String,
    read_only: bool,
    month: Date,
    money: Vec<Value>,
    found: Vec<Value>,
    check: ListState,
    item: TableState,
    in_items: bool,
    plan: Option<Plan>,
    scroll: usize,
    typed: String,
    busy: Option<String>,
    applying: bool,
    /// The last thing that happened, and whether it went wrong.
    note: Option<(String, bool)>,
    /// Keep `note` if an automatic post-apply refresh fails.
    keep_note: bool,
}

/// The plan that settles a finding, if one does.
fn cure(finding: &Value) -> Option<Job> {
    let next = text(&finding["next"]);
    [("credits apply", Job::Credits), ("reconcile", Job::Reconcile), ("invoice prepare", Job::Invoices)]
        .into_iter()
        .find_map(|(cmd, job)| next.contains(cmd).then_some(job))
}

/// `daysLate` → `Days late`.
fn words(key: &str) -> String {
    let mut s = String::new();
    for c in key.chars() {
        if c.is_uppercase() {
            s.push(' ');
        }
        s.extend(c.to_lowercase());
    }
    s[..1].to_uppercase() + &s[1..]
}

fn changes(n: usize) -> String {
    if n == 1 { "1 change".into() } else { format!("{n} changes") }
}

fn sums(totals: &Value) -> String {
    let all: Vec<String> = totals.as_object().into_iter().flatten().filter_map(|(c, d)| Some(money(decimal(d)?, Some(c)))).collect();
    all.join(", ")
}

fn wrapped_lines(s: &str, width: u16) -> u16 {
    let w = width.max(1) as usize;
    let (mut lines, mut col) = (1usize, 0usize);
    for word in s.split_whitespace() {
        let len = word.chars().count();
        if col > 0 && col + 1 + len <= w {
            col += 1 + len;
        } else {
            if col > 0 {
                lines += 1;
            }
            lines += (len - 1) / w;
            col = (len - 1) % w + 1;
        }
    }
    lines as u16
}

impl Dash {
    fn new(title: String, read_only: bool, today: Date) -> Dash {
        Dash {
            title,
            read_only,
            month: today.first_of_month().saturating_sub(1.month()),
            money: vec![],
            found: vec![],
            check: ListState::default(),
            item: TableState::default(),
            in_items: false,
            plan: None,
            scroll: 0,
            typed: String::new(),
            busy: None,
            applying: false,
            note: None,
            keep_note: false,
        }
    }

    fn finding(&self) -> Option<&Value> {
        self.found.get(self.check.selected()?)
    }

    fn items(&self) -> usize {
        self.finding().and_then(|f| f["items"].as_array()).map_or(0, Vec::len)
    }

    fn period(&self) -> Period {
        Period { from: self.month, to: self.month.last_of_month() }
    }

    fn key(&mut self, code: KeyCode) -> Do {
        if self.busy.is_some() {
            return if code == KeyCode::Char('q') && !self.applying { Do::Quit } else { Do::Nothing };
        }
        if let Some(p) = &self.plan {
            let last = p.steps.len().saturating_sub(1);
            match code {
                KeyCode::Esc => {
                    // It never started, so nothing of it needs keeping.
                    let _ = p.discard();
                    self.plan = None;
                    self.note = Some(("Nothing was changed.".into(), false));
                }
                KeyCode::Down => self.scroll = (self.scroll + 1).min(last),
                KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::PageDown => self.scroll = (self.scroll + 10).min(last),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
                KeyCode::Backspace => drop(self.typed.pop()),
                KeyCode::Char(c) if !self.read_only && self.typed.len() < 3 => self.typed.push(c),
                KeyCode::Enter if !self.read_only && self.typed.eq_ignore_ascii_case("yes") => return Do::Apply,
                _ => {}
            }
            return Do::Nothing;
        }
        match code {
            KeyCode::Char('q') => return Do::Quit,
            KeyCode::Char('r') => return Do::Work(Job::Load),
            KeyCode::Char('m') => return Do::Work(Job::MonthEnd),
            KeyCode::Char('[') => self.month = self.month.saturating_sub(1.month()),
            KeyCode::Char(']') => self.month = self.month.saturating_add(1.month()),
            KeyCode::Char('p') => match self.finding().map(cure) {
                Some(Some(job)) => return Do::Work(job),
                Some(None) => self.note = Some(("No plan settles this one: it needs a look by hand.".into(), false)),
                None => {}
            },
            KeyCode::Tab | KeyCode::Right | KeyCode::Enter if !self.in_items && self.items() > 0 => {
                self.in_items = true;
                self.item.select(Some(0));
            }
            KeyCode::Tab | KeyCode::Left | KeyCode::Esc => {
                self.in_items = false;
                self.item.select(None);
            }
            KeyCode::Down | KeyCode::Up | KeyCode::PageDown | KeyCode::PageUp => {
                let (len, now) =
                    if self.in_items { (self.items(), self.item.selected()) } else { (self.found.len(), self.check.selected()) };
                if len > 0 {
                    let now = now.unwrap_or(0);
                    let to = match code {
                        KeyCode::Down => now + 1,
                        KeyCode::PageDown => now + 10,
                        KeyCode::Up => now.saturating_sub(1),
                        _ => now.saturating_sub(10),
                    };
                    let to = Some(to.min(len - 1));
                    if self.in_items { self.item.select(to) } else { self.check.select(to) }
                }
            }
            _ => {}
        }
        Do::Nothing
    }

    /// What a thread answered. True: the screen is out of date and should load again.
    fn hear(&mut self, m: Msg) -> bool {
        match m {
            Msg::Said(s) => {
                self.busy = Some(s);
                return false;
            }
            Msg::Loaded(Ok((money, found))) => {
                (self.money, self.found) = (money, found);
                let n = self.found.len();
                self.check.select((n > 0).then(|| self.check.selected().unwrap_or(0).min(n - 1)));
                self.in_items = false;
                self.item.select(None);
                self.keep_note = false;
            }
            Msg::Planned(Ok(p)) if p.steps.is_empty() => {
                let why = if p.left_out.is_empty() { String::new() } else { format!(" Left for you: {}", p.left_out.join("; ")) };
                self.note = Some((format!("{}: nothing to do.{why}", p.title), false));
            }
            Msg::Planned(Ok(p)) => {
                (self.plan, self.scroll, self.note) = (Some(p), 0, None);
                self.typed.clear();
            }
            Msg::Applied(Ok(o), _) => {
                self.plan = None;
                self.keep_note = !o.problems.is_empty();
                self.note = Some(if o.problems.is_empty() {
                    (format!("{} done. Verified: the books say what the plan said.", changes(o.done)), false)
                } else {
                    (format!("Applied, but not as planned: {}", o.problems.join("; ")), true)
                });
                (self.busy, self.applying) = (None, false);
                return true;
            }
            Msg::Loaded(Err(f)) => {
                if !self.keep_note {
                    self.note = Some((f.message, true));
                }
                self.keep_note = false;
            }
            Msg::Planned(Err(f)) => self.note = Some((f.message, true)),
            Msg::Applied(Err(f), started) => {
                let reload = started && f.exit != Exit::Network;
                self.note = Some((format!("{} {}", f.message, f.hint.unwrap_or_default()), true));
                self.plan = None;
                self.keep_note = reload;
                (self.busy, self.applying) = (None, false);
                return reload;
            }
        }
        (self.busy, self.applying) = (None, false);
        false
    }

    fn draw(&mut self, f: &mut Frame) {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let rows = self.money.len().max(1) as u16 + 1;
        let note_text = self.busy.as_deref().or_else(|| self.note.as_ref().map(|(s, _)| s.as_str()));
        let max_note = f.area().height.saturating_sub(rows + 5).clamp(2, 5);
        let note_h = note_text.map(|s| wrapped_lines(&out::clean(s), f.area().width)).unwrap_or(2).clamp(2, max_note);
        let [head, sums_at, body, note_at, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(rows + 1),
            Constraint::Min(3),
            Constraint::Length(note_h),
            Constraint::Length(1),
        ])
        .areas(f.area());
        f.render_widget(Line::from(out::clean(&self.title)).style(bold), head);
        let fields = ["outstanding", "overdue", "draft", "unbilledTime"];
        let cells = self.money.iter().map(|r| {
            let cur = text(&r["currency"]);
            Row::new(std::iter::once(Cell::new(cur.clone())).chain(
                fields.map(|k| Cell::new(Line::from(decimal(&r[k]).map_or_else(String::new, |d| money(d, Some(&cur)))).right_aligned())),
            ))
        });
        let top = std::iter::once(Cell::new("")).chain(fields.map(|k| Cell::new(Line::from(words(k)).right_aligned())));
        let widths = [Constraint::Length(4), Constraint::Max(20), Constraint::Max(20), Constraint::Max(20), Constraint::Max(20)];
        f.render_widget(Table::new(cells, widths).header(Row::new(top).dim()), sums_at);

        let [left, right] = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(body);
        let mark = |on: bool| if on { Style::new().add_modifier(Modifier::REVERSED) } else { bold };
        let checks: Vec<ListItem> = self
            .found
            .iter()
            .map(|c| {
                let line = Line::from(format!("{} {}", text(&c["count"]), out::clean(&text(&c["check"]))));
                ListItem::new(vec![line, Line::from(format!("  {}", sums(&c["totals"]))).dim()])
            })
            .collect();
        let empty = checks.is_empty() && self.busy.is_none();
        f.render_stateful_widget(
            List::new(checks).block(Block::bordered().title(" Needs attention ")).highlight_style(mark(!self.in_items)),
            left,
            &mut self.check,
        );
        if empty {
            let inside = Block::bordered().inner(left);
            f.render_widget(Paragraph::new("Nothing needs attention."), inside);
        }
        let items: Vec<Value> = self.finding().and_then(|c| c["items"].as_array()).cloned().unwrap_or_default();
        let show = |v: &Value| !v.is_array() && !v.is_object();
        let names: Vec<&String> = items
            .first()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(k, v)| show(v) && !["key", "signature"].contains(&k.as_str()))
            .map(|(k, _)| k)
            .collect();
        let cell = |r: &Value, k: &str| if r[k].is_null() { String::new() } else { out::clean(&text(&r[k])) };
        let widths: Vec<Constraint> = names
            .iter()
            .map(|k| Constraint::Max(items.iter().map(|r| cell(r, k).chars().count()).max().unwrap_or(0).max(k.len() + 2).min(34) as u16))
            .collect();
        let table = Table::new(items.iter().map(|r| Row::new(names.iter().map(|k| cell(r, k)))), widths)
            .header(Row::new(names.iter().map(|k| words(k))).dim())
            .block(Block::bordered().title(" Details "))
            .row_highlight_style(mark(self.in_items));
        f.render_stateful_widget(table, right, &mut self.item);

        if let Some(s) = &self.busy {
            f.render_widget(Paragraph::new(out::clean(s)).wrap(Wrap { trim: true }).dim(), note_at);
        } else if let Some((s, bad)) = &self.note {
            let p = Paragraph::new(out::clean(s)).wrap(Wrap { trim: true });
            f.render_widget(if *bad { p.red() } else { p }, note_at);
        }
        let month = self.month.strftime("%B %Y");
        let help = if self.plan.is_some() {
            "↑↓ scroll   Esc back, change nothing".to_string()
        } else {
            format!("↑↓ move  Tab details  p plan  m month-end  [ ] month: {month}  r refresh  q quit")
        };
        f.render_widget(Line::from(help).dim(), keys);
        if self.plan.is_some() {
            self.draw_plan(f, Rect::new(body.x, body.y, body.width, body.height + note_at.height));
        }
    }

    fn draw_plan(&self, f: &mut Frame, at: Rect) {
        let Some(p) = &self.plan else { return };
        f.render_widget(Clear, at);
        let title = format!(" {}: {} ", out::clean(&p.title), changes(p.steps.len()));
        let block = Block::bordered().title(title);
        let inside = block.inner(at);
        f.render_widget(block, at);
        let effects = out::effects(p);
        let left = p.left_out.len().min(3) as u16;
        let [steps_at, effects_at, left_at, ask_at] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(effects.len() as u16),
            Constraint::Length(if left > 0 { left + 1 } else { 0 }),
            Constraint::Length(1),
        ])
        .areas(inside);
        let steps = p.steps.iter().enumerate().skip(self.scroll).take(steps_at.height as usize).map(|(i, s)| {
            let amount = s.amount.map_or_else(String::new, |d| money(d, s.currency.as_deref()));
            Row::new([
                Cell::new(format!("{}", i + 1)).dim(),
                Cell::new(out::clean(&s.title)),
                Cell::new(Line::from(amount).right_aligned()),
            ])
        });
        f.render_widget(Table::new(steps, [Constraint::Length(4), Constraint::Min(20), Constraint::Length(18)]), steps_at);
        let changes: Vec<Line> = effects
            .iter()
            .map(|(k, d)| {
                let (what, cur) = k.split_once(' ').unwrap_or((k, ""));
                let sign = if d.is_sign_negative() { "" } else { "+" };
                Line::from(format!("{what} {sign}{}", money(*d, Some(cur)))).bold()
            })
            .collect();
        f.render_widget(Paragraph::new(changes), effects_at);
        if left > 0 {
            let more = p.left_out.len();
            let mut lines = vec![Line::from(format!("Left for you ({more}):"))];
            lines.extend(p.left_out.iter().take(3).map(|l| Line::from(format!("  {}", out::clean(l)))));
            f.render_widget(Paragraph::new(lines).dim(), left_at);
        }
        let ask = if self.read_only {
            "Read-only: this plan can be looked at, not applied.".to_string()
        } else if self.applying {
            "Applying…".to_string()
        } else {
            format!("Apply these changes? Type yes and press Enter: {}", self.typed)
        };
        f.render_widget(Line::from(ask).bold(), ask_at);
    }
}

fn work_on(api: &Api, job: Job, p: Period, today: Date) -> Msg {
    let plan = |title: String, made: Res<work::Planned>| {
        Msg::Planned(made.and_then(|(steps, left)| {
            let p = Plan::new(api, title, steps, left);
            if !p.steps.is_empty() {
                p.save()?;
            }
            Ok(p)
        }))
    };
    let span = format!("{} to {}", p.from, p.to);
    match job {
        Job::Load => Msg::Loaded(std::thread::scope(|s| {
            let status = s.spawn(|| work::status(api, today));
            let found = work::audit(api, today);
            Ok((status.join().expect("no panic")?, found?))
        })),
        Job::Credits => plan("Apply client credit".into(), work::credits(api, None)),
        Job::Reconcile => plan(format!("Bank matches for {span}"), work::reconcile(api, p, work::CONFIDENCE)),
        Job::Invoices => plan(format!("Invoices for {span}"), work::invoices(api, None, p, "detailed", true)),
        Job::MonthEnd => plan(format!("Month end, {span}"), work::month_end(api, p, work::CONFIDENCE)),
    }
}

pub fn run(api: &Api, policy: &Policy, today: Date) -> Res<()> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Fail::usage("the dashboard needs a terminal").hint("For a script or an agent: bosbooks status, bosbooks audit."));
    }
    let mut d = Dash::new(format!("BosBooks  {}{}", api.base, if api.read_only { "  (read-only)" } else { "" }), api.read_only, today);
    let broken = |e: std::io::Error| Fail::new(Exit::Other, "terminal", e.to_string());
    let (tx, rx) = mpsc::channel();
    let mut term = ratatui::try_init().map_err(broken)?;
    let end = std::thread::scope(|s| {
        let start = |d: &mut Dash, job: Job| {
            d.busy = Some(if job == Job::Load { "Reading the books…".into() } else { "Making a plan…".into() });
            let (tx, p) = (tx.clone(), d.period());
            s.spawn(move || drop(tx.send(work_on(api, job, p, today))));
        };
        start(&mut d, Job::Load);
        loop {
            term.draw(|f| d.draw(f)).map_err(broken)?;
            while let Ok(m) = rx.try_recv() {
                if d.hear(m) {
                    start(&mut d, Job::Load);
                }
            }
            if !event::poll(Duration::from_millis(80)).map_err(broken)? {
                continue;
            }
            let Event::Key(k) = event::read().map_err(broken)? else { continue };
            if k.kind != KeyEventKind::Press {
                continue;
            }
            let stop = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            match if stop { Do::Quit } else { d.key(k.code) } {
                Do::Nothing => {}
                Do::Quit => {
                    // At once, whatever a thread is still reading. A plan cut off here can go on later.
                    ratatui::restore();
                    match d.plan.as_ref().filter(|_| d.applying) {
                        Some(p) => eprintln!("Stopped halfway. To finish it: bosbooks plan apply {}", p.id),
                        None => d.plan.iter().for_each(|p| drop(p.discard())),
                    }
                    std::process::exit(if d.applying { 130 } else { 0 });
                }
                Do::Work(job) => start(&mut d, job),
                Do::Apply => {
                    let Some(p) = d.plan.clone() else { continue };
                    (d.busy, d.applying) = (Some("Applying…".into()), true);
                    let tx = tx.clone();
                    s.spawn(move || {
                        let say = |m: &str| drop(tx.send(Msg::Said(m.to_string())));
                        let done = plan::approve(&p, policy, None, false, || Some(true))
                            .and_then(|()| Runner { api, plan: &p, jobs: 4, say: &say }.apply(policy));
                        let started = match &done {
                            Err(f) if f.code != "running" && p.state().ok() == Some("ready") => {
                                let _ = p.forget();
                                false
                            }
                            _ => true,
                        };
                        drop(tx.send(Msg::Applied(done, started)));
                    });
                }
            }
        }
    });
    ratatui::restore();
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn screen(d: &mut Dash, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| d.draw(f)).unwrap();
        t.backend().to_string()
    }

    fn dash(read_only: bool) -> Dash {
        let mut d = Dash::new("BosBooks".into(), read_only, "2026-12-25".parse().unwrap());
        d.hear(Msg::Loaded(Ok((
            vec![json!({"currency": "USD", "outstanding": 1500, "overdue": 700, "draft": 0, "unbilledTime": 20})],
            vec![
                json!({"check": "overdue invoices", "count": 1, "totals": {"USD": "700"}, "items": [{"invoice": "0000007", "client": "Acme\u{1b}[31m Inc.", "daysLate": 4}], "next": "bosbooks do send_reminder invoices <number>"}),
                json!({"check": "credits not applied to open invoices", "count": 2, "totals": {"USD": "50"}, "items": [{"credit": "3", "unused": "50.00"}], "next": "bosbooks credits apply --all"}),
            ],
        ))));
        d
    }

    #[test]
    fn shows_what_is_owed_and_what_needs_attention() {
        for (w, h) in [(80, 24), (200, 60), (40, 10), (12, 5)] {
            let s = screen(&mut dash(false), w, h);
            assert!(!s.contains('\u{1b}'), "nothing from the books controls the terminal");
            if w >= 80 {
                for want in ["1,500.00 USD", "1 overdue invoices", "0000007", "Days late", "November 2026"] {
                    assert!(s.contains(want), "{want} at {w}x{h}\n{s}");
                }
            }
        }
    }

    #[test]
    fn a_plan_needs_the_whole_word() {
        let mut d = dash(false);
        assert_eq!(d.key(KeyCode::Char('p')), Do::Nothing, "no plan settles an overdue invoice");
        d.key(KeyCode::Down);
        assert_eq!(d.key(KeyCode::Char('p')), Do::Work(Job::Credits));
        let step = plan::Step {
            title: "Apply credit 3 to invoice 7".into(),
            amount: Some(50.into()),
            currency: Some("USD".into()),
            ..Default::default()
        };
        let p = |d: &mut Dash| {
            let api = Api::new("http://127.0.0.1:1", None, None).unwrap();
            d.hear(Msg::Planned(Ok(Plan::new(&api, "Apply client credit", vec![step.clone()], vec![]))));
        };
        p(&mut d);
        assert!(screen(&mut d, 80, 24).contains("Apply credit 3 to invoice 7"));
        assert_eq!(d.key(KeyCode::Enter), Do::Nothing, "Enter alone applies nothing");
        d.key(KeyCode::Char('y'));
        assert_eq!(d.key(KeyCode::Enter), Do::Nothing, "nor does y");
        d.key(KeyCode::Char('e'));
        d.key(KeyCode::Char('s'));
        assert_eq!(d.key(KeyCode::Enter), Do::Apply);

        let mut d = dash(true);
        p(&mut d);
        "yes".chars().for_each(|c| assert_eq!(d.key(KeyCode::Char(c)), Do::Nothing));
        assert_eq!(d.key(KeyCode::Enter), Do::Nothing, "read-only applies nothing");
    }

    #[test]
    fn failed_apply_keeps_recovery_plan_id_visible() {
        let mut d = dash(false);
        let err =
            Fail::new(Exit::Server, "server", "step 2 (Apply credit 0000001 to invoice 0000007 (Acme Inc.)): the server answered 500")
                .hint("1 of 5 steps are done. After fixing the cause: bosbooks plan apply 20261225-a1b2c3");
        assert!(d.hear(Msg::Applied(Err(err), true)), "partial apply should refresh the books");
        let s = screen(&mut d, 80, 24);
        assert!(s.contains("bosbooks plan apply") && s.contains("20261225-a1b2c3"), "recovery plan id clipped on 80x24:\n{s}");
        // A failed follow-up refresh must not overwrite the recovery hint.
        d.hear(Msg::Loaded(Err(Fail::new(Exit::Network, "network", "offline"))));
        assert!(screen(&mut d, 80, 24).contains("20261225-a1b2c3"));
        let _ = screen(&mut d, 12, 5);

        let refused = Fail::new(Exit::Refused, "over_limit", "over limit");
        assert!(!d.hear(Msg::Applied(Err(refused), false)), "refused before start needs no refresh");
        let net = Fail::new(Exit::Network, "unknown_outcome", "sent 3 times without an answer");
        assert!(!d.hear(Msg::Applied(Err(net), true)), "network failure doesn't immediately reload");
    }

    #[test]
    fn null_detail_cells_render_blank_not_nothing() {
        let mut d = Dash::new("BosBooks".into(), false, "2026-12-25".parse().unwrap());
        d.hear(Msg::Loaded(Ok((
            vec![json!({"currency": "USD", "outstanding": 0, "overdue": 0, "draft": 0, "unbilledTime": 0})],
            vec![json!({
                "check": "bank lines without a record",
                "count": 1,
                "totals": {"USD": "50"},
                "items": [{"date": "2026-11-05", "what": null, "amount": "-50.00", "currency": "USD"}],
                "next": "bosbooks reconcile --month <period>",
            })],
        ))));
        let s = screen(&mut d, 80, 24);
        assert!(!s.contains("nothing"), "null detail cell must render blank:\n{s}");
    }
}

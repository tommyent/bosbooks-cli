mod api;
mod books;
mod catalog;
mod config;
mod fail;
mod out;
mod plan;
mod work;

use api::{Api, Body};
use books::{Period, all_rows, id_of, resolve, today};
use catalog::{Endpoint, catalog, endpoint, find, pairs, resource};
use clap::{Args, CommandFactory, Parser, Subcommand};
use config::{Approval, Config, Policy, Profile};
use fail::{Exit, Fail, Res};
use out::{Format, Out, line, money};
use plan::{Plan, Runner, Step, decimal, text};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::io::{IsTerminal, Read, Write};
use work::{Fields, Names};

/// BosBooks from the terminal: every endpoint, names instead of ids, and changes you review first.
#[derive(Parser)]
#[command(
    version,
    arg_required_else_help = true,
    after_help = "\
Start:    bosbooks login https://books.example.com
Look:     bosbooks status · bosbooks list invoices · bosbooks audit
Month:    bosbooks month-end --month last      makes a plan, changes nothing
          bosbooks plan apply <id> --approve <code>
Anything: bosbooks find refund a payment · bosbooks describe payments.refund · bosbooks call payments.refund …

Exit codes: 0 done · 1 other · 2 usage · 3 sign-in · 4 not found or unclear name · 5 refused by a rule
            6 the books changed · 7 server error · 8 no answer"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Which saved sign-in to use
    #[arg(long, global = true)]
    profile: Option<String>,
    /// table at a terminal, json otherwise
    #[arg(short, long, global = true, value_enum)]
    format: Option<Format>,
    /// Only these fields, comma-separated (a.b reaches inside)
    #[arg(long, global = true, value_delimiter = ',')]
    fields: Vec<String>,
    /// Every field the server sends
    #[arg(long, global = true)]
    full: bool,
    /// Refuse to send any change
    #[arg(long, global = true)]
    read_only: bool,
    /// Make the plan and show it, change nothing
    #[arg(long, visible_alias = "dry-run", global = true)]
    preview: bool,
    /// Say each request on stderr
    #[arg(short, long, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Save an address and an API token (made in BosBooks under Settings)
    Login {
        url: String,
        /// Read the token from standard input
        #[arg(long)]
        token_stdin: bool,
        /// For a server with several businesses
        #[arg(long)]
        business: Option<String>,
    },
    /// Forget a saved sign-in and its token
    Logout,
    /// Who and where you are signed in, and the rules that apply
    Whoami,
    /// The saved sign-ins
    Profiles {
        /// Make this one the default
        #[arg(long = "use")]
        use_: Option<String>,
    },
    /// Show or set the rules for changes made with this sign-in
    Policy {
        /// Refuse every change: on or off
        #[arg(long, value_parser = ["on", "off"])]
        set_read_only: Option<String>,
        /// The most one change may move, such as USD=500; `none` removes the limits
        #[arg(long)]
        max: Vec<String>,
        /// plan: plans need approval; human: every change needs a yes typed at a terminal
        #[arg(long, value_enum)]
        approval: Option<ApprovalArg>,
    },
    /// Find an endpoint by what you want to do
    Find { words: Vec<String> },
    /// What an endpoint or a record type takes
    Describe { name: String },
    /// Call any endpoint: key=value, or key:=json
    Call {
        name: String,
        values: Vec<String>,
        /// A JSON body, a file as @path, or - for standard input
        #[arg(short, long)]
        data: Option<String>,
        /// Save the answer (a PDF, an export) to a file
        #[arg(short, long)]
        output: Option<String>,
    },
    /// List records: bosbooks list invoices status=overdue
    List {
        kind: String,
        filters: Vec<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        all: bool,
    },
    /// Show one record, by name, number or id
    Get { kind: String, which: String },
    /// Create a record: bosbooks create payments invoice=0000011 amount=50 date=2026-12-01
    Create {
        kind: String,
        values: Vec<String>,
        #[arg(short, long)]
        data: Option<String>,
    },
    /// Change a record's fields
    Update {
        kind: String,
        which: String,
        values: Vec<String>,
        #[arg(short, long)]
        data: Option<String>,
    },
    /// Delete a record
    Delete { kind: String, which: String },
    /// Run an action: bosbooks do mark_sent invoices 0000012
    Do { action: String, kind: String, which: String, values: Vec<String> },
    /// Save an invoice's or estimate's PDF
    Pdf {
        #[arg(value_parser = ["invoice", "estimate"])]
        kind: String,
        which: String,
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Run a report: bosbooks report profit-loss start=2026-01-01 end=2026-12-31
    Report { name: String, options: Vec<String> },
    /// What is owed, late, drafted and unbilled
    Status,
    /// Look for what needs attention; only reads
    Audit,
    /// Invoice unbilled time and expenses
    #[command(subcommand)]
    Invoice(InvoiceCmd),
    /// Use up client credit
    #[command(subcommand)]
    Credits(CreditsCmd),
    /// Match bank lines to payments and expenses
    Reconcile {
        #[command(flatten)]
        month: Month,
        /// Match only at or above this score, out of 100
        #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u32).range(50..=100))]
        confidence: u32,
    },
    /// Invoices, credits and bank matches for a month, in one plan
    MonthEnd {
        #[command(flatten)]
        month: Month,
        #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u32).range(50..=100))]
        confidence: u32,
    },
    /// Plan the changes in a JSONL file
    #[command(after_help = r#"Lines:
  {"create":"clients","as":"acme","with":{"organization":"Acme Inc."}}
  {"create":"invoices","as":"inv","with":{"client":"@acme","lines":[{"name":"Work","qty":2,"unitCost":50}]}}
  {"do":"mark_sent","on":"invoices","id":"@inv"}
  {"update":"clients","id":"@acme","with":{"note":"New"}}
  {"delete":"items","id":"id:4"}
  {"call":"banking.transactions.match","with":{"transactionId":"…","type":"payment","sourceId":"…"}}
@name is the record an earlier line made, and @name.field one of its values."#)]
    Batch {
        /// The file, or - for standard input
        file: String,
        #[command(flatten)]
        go: Go,
    },
    /// Review, apply and finish plans
    #[command(subcommand)]
    Plan(PlanCmd),
    /// Print a completion script for your shell
    Completions { shell: clap_complete::Shell },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ApprovalArg {
    Plan,
    Human,
}

#[derive(Args)]
struct Month {
    /// last, this, 2026-11, or 2026-11-01..2026-11-15
    #[arg(long, visible_alias = "period", default_value = "last")]
    month: String,
    #[command(flatten)]
    go: Go,
}

#[derive(Args)]
struct Go {
    /// Apply the plan right away, after asking at the terminal
    #[arg(long)]
    apply: bool,
}

#[derive(Subcommand)]
enum InvoiceCmd {
    /// Draft an invoice for one client, or --all
    Prepare {
        client: Option<String>,
        #[arg(long, conflicts_with = "client", required_unless_present = "client")]
        all: bool,
        #[command(flatten)]
        month: Month,
        #[arg(long, default_value = "detailed", value_parser = ["detailed", "grouped", "simple"])]
        lines: String,
        /// Leave billable expenses out
        #[arg(long)]
        no_expenses: bool,
    },
}

#[derive(Subcommand)]
enum CreditsCmd {
    /// Put unused credit on open invoices, oldest first
    Apply {
        client: Option<String>,
        #[arg(long, conflicts_with = "client", required_unless_present = "client")]
        all: bool,
        /// The order it always uses; accepted so scripts can say so
        #[arg(long)]
        oldest_first: bool,
        #[command(flatten)]
        go: Go,
    },
}

#[derive(Subcommand)]
enum PlanCmd {
    /// Open plans, or --all
    List {
        #[arg(long)]
        all: bool,
    },
    Show {
        id: String,
    },
    /// Apply a plan, or finish one that stopped
    Apply {
        id: String,
        /// The plan's code, from the review
        #[arg(long)]
        approve: Option<String>,
        /// How many requests at once
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16))]
        jobs: u8,
    },
    /// Say whether a step with an unknown outcome happened
    Settle {
        id: String,
        step: usize,
        #[arg(value_parser = ["done", "not-done"])]
        outcome: String,
    },
    /// Throw away a plan that hasn't started
    Discard {
        id: String,
    },
}

struct App {
    cli: Cli,
    out: Out,
}

fn main() {
    let cli = Cli::parse();
    let format = cli.format.unwrap_or(if out::tty() { Format::Table } else { Format::Json });
    let out = Out { format, fields: cli.fields.clone(), full: cli.full };
    let app = App { cli, out };
    if let Err(f) = app.run() {
        out::error(&f, format != Format::Table);
        std::process::exit(f.exit as i32);
    }
}

impl App {
    fn run(&self) -> Res<()> {
        match &self.cli.cmd {
            Cmd::Login { url, token_stdin, business } => self.login(url, *token_stdin, business.clone()),
            Cmd::Logout => {
                let mut c = Config::load()?;
                let (name, p) = c.pick(self.cli.profile.as_deref())?;
                config::delete_token(&name, &p.url)?;
                c.profiles.remove(&name);
                if c.current.as_ref() == Some(&name) {
                    c.current = c.profiles.keys().next().cloned();
                }
                c.save()?;
                line(&format!("Signed out of {name}. The token still works until you revoke it in BosBooks."))
            }
            Cmd::Profiles { use_ } => self.profiles(use_.as_deref()),
            Cmd::Policy { set_read_only, max, approval } => self.policy(set_read_only.as_deref(), max, *approval),
            Cmd::Find { words } => self.find(&words.join(" ")),
            Cmd::Describe { name } => self.describe(name),
            Cmd::Completions { shell } => {
                clap_complete::generate(*shell, &mut Cli::command(), "bosbooks", &mut std::io::stdout());
                Ok(())
            }
            Cmd::Plan(PlanCmd::List { all }) => self.plans(*all),
            Cmd::Plan(PlanCmd::Show { id }) => self.out.plan(&Plan::load(id)?),
            Cmd::Plan(PlanCmd::Discard { id }) => {
                Plan::load(id)?.discard()?;
                line(&format!("Discarded {id}."))
            }
            Cmd::Plan(PlanCmd::Settle { id, step, outcome }) => {
                let p = Plan::load(id)?;
                plan::settle(&p, *step, outcome == "done")?;
                line(&format!("Noted. To go on: bosbooks plan apply {id}"))
            }
            _ => {
                let (api, policy) = self.connect()?;
                self.online(&api, &policy)
            }
        }
    }

    fn connect(&self) -> Res<(Api, Policy)> {
        let (name, p) = Config::load()?.pick(self.cli.profile.as_deref())?;
        let token = config::token(&name, &p.url)?;
        if token.is_none() {
            return Err(Fail::new(Exit::Auth, "not_signed_in", format!("there is no token for {}", p.url))
                .hint("Sign in with: bosbooks login, or set BOSBOOKS_TOKEN."));
        }
        let mut api = Api::new(&p.url, token, p.business)?;
        let env = std::env::var("BOSBOOKS_READ_ONLY").is_ok_and(|v| !v.is_empty() && v != "0");
        api.read_only = self.cli.read_only || p.policy.read_only || env;
        api.verbose = self.cli.verbose;
        api.pdf = match &self.cli.cmd {
            Cmd::Pdf { .. } => true,
            Cmd::Call { output: Some(f), .. } => f.to_lowercase().ends_with(".pdf"),
            _ => false,
        };
        Ok((api, p.policy))
    }

    fn online(&self, api: &Api, policy: &Policy) -> Res<()> {
        let mut names = Names::new(api);
        names.quick = policy.max_amount.is_empty() && policy.approval == Approval::Plan && !self.cli.preview;
        match &self.cli.cmd {
            Cmd::Whoami => self.whoami(api, policy),
            Cmd::Call { name, values, data, output } => self.call(api, policy, endpoint(name)?, fields(data, values)?, output.as_deref()),
            Cmd::List { kind, filters, limit, all } => self.list(api, kind, filters, *limit, *all),
            Cmd::Get { kind, which } => {
                let r = resource(kind)?;
                let v = resolve(api, r, which)?;
                // A name search can answer with a shorter record.
                self.out.show(&api.get(&format!("/api/resources/{r}/{}", api::encode(&id_of(&v))))?, r)
            }
            Cmd::Create { kind, values, data } => self.single(api, policy, names.create(kind, fields(data, values)?)?, resource(kind)?),
            Cmd::Update { kind, which, values, data } => {
                self.single(api, policy, names.update(kind, which, fields(data, values)?)?, resource(kind)?)
            }
            Cmd::Delete { kind, which } => self.single(api, policy, names.delete(kind, which)?, resource(kind)?),
            Cmd::Do { action, kind, which, values } => {
                self.single(api, policy, names.action(action, kind, which, pairs(values)?)?, resource(kind)?)
            }
            Cmd::Pdf { kind, which, output } => {
                let r = resource(kind)?;
                let rec = match (which.strip_prefix("id:"), output) {
                    (Some(id), Some(_)) => json!({ "sourceId": id }),
                    _ => resolve(api, r, which)?,
                };
                let file = output.clone().unwrap_or_else(|| format!("{kind}-{}.pdf", books::label(r, &rec).replace(['/', '\\', ':'], "-")));
                self.call(api, policy, endpoint(&format!("documents.{kind}"))?, vec![("sourceId".into(), json!(id_of(&rec)))], Some(&file))
            }
            Cmd::Report { name, options } => {
                let mut v = vec![("type".to_string(), json!(name))];
                v.extend(pairs(options)?);
                self.call(api, policy, endpoint("reports.run")?, v, None)
            }
            Cmd::Status => self.status(api),
            Cmd::Audit => self.audit(api),
            Cmd::Invoice(InvoiceCmd::Prepare { client, month, lines, no_expenses, .. }) => {
                let p = Period::parse(&month.month, today(api)?)?;
                let made = work::invoices(api, client.as_deref(), p, lines, !no_expenses)?;
                self.planned(api, policy, format!("Invoices for {} to {}", p.from, p.to), made, &month.go)
            }
            Cmd::Credits(CreditsCmd::Apply { client, go, .. }) => {
                self.planned(api, policy, "Apply client credit".into(), work::credits(api, client.as_deref())?, go)
            }
            Cmd::Reconcile { month, confidence } => {
                let p = Period::parse(&month.month, today(api)?)?;
                self.planned(
                    api,
                    policy,
                    format!("Bank matches for {} to {}", p.from, p.to),
                    work::reconcile(api, p, *confidence)?,
                    &month.go,
                )
            }
            Cmd::MonthEnd { month, confidence } => {
                let p = Period::parse(&month.month, today(api)?)?;
                let (a, b, c) = std::thread::scope(|s| {
                    let a = s.spawn(|| work::invoices(api, None, p, "detailed", true));
                    let b = s.spawn(|| work::credits(api, None));
                    let c = work::reconcile(api, p, *confidence);
                    (a.join().expect("no panic"), b.join().expect("no panic"), c)
                });
                self.planned(api, policy, format!("Month end, {} to {}", p.from, p.to), work::join(work::join(a?, b?), c?), &month.go)
            }
            Cmd::Batch { file, go } => {
                let steps = work::batch(api, &read(file)?)?;
                self.planned(api, policy, format!("Batch {file}"), (steps, vec![]), go)
            }
            Cmd::Plan(PlanCmd::Apply { id, approve, jobs }) => {
                let p = Plan::load(id)?;
                // Approval is for the whole plan: one that started was approved then.
                if p.state()? == "ready" || policy.approval == Approval::Human {
                    plan::approve(&p, policy, approve.as_deref(), false, || self.ask(&p))?;
                }
                self.apply(api, policy, &p, *jobs as usize)
            }
            _ => unreachable!("handled without a connection"),
        }
    }

    // ---- changes ----

    fn planned(&self, api: &Api, policy: &Policy, title: String, (steps, left): (Vec<Step>, Vec<String>), go: &Go) -> Res<()> {
        let p = Plan::new(api, title, steps, left);
        if p.steps.is_empty() {
            return self.out.plan(&p);
        }
        p.save()?;
        if !go.apply || self.cli.preview {
            return self.out.plan(&p);
        }
        plan::approve(&p, policy, None, false, || self.ask(&p))?;
        self.apply(api, policy, &p, 4)
    }

    /// One change that was typed out in full: it runs at once, with a plan's protections.
    fn single(&self, api: &Api, policy: &Policy, step: Step, kind: &str) -> Res<()> {
        let mut p = Plan::new(api, step.title.clone(), vec![step], vec![]);
        if self.cli.preview {
            p.save()?;
            return self.out.plan(&p);
        }
        if api.read_only {
            return Err(Fail::new(Exit::Refused, "read_only", format!("read-only mode: not sent: {}", p.title)));
        }
        // The same command after a lost answer finishes the first one instead of doing it twice.
        match p.unsettled_twin()? {
            Some(first) => {
                eprintln!("The same change was sent before and its outcome isn't known; settling that one ({}).", first.id);
                p = first;
            }
            None => p.save()?,
        }
        let ran = plan::approve(&p, policy, None, true, || self.ask(&p)).and_then(|()| {
            let quiet = |_: &str| {};
            Runner { api, plan: &p, jobs: 1, say: &quiet }.apply(policy)
        });
        let o = match ran {
            Ok(o) => o,
            Err(f) => {
                // Refused outright: nothing is left to finish, so no plan stays behind
                // (unless it is waiting for a person to approve it at a terminal).
                if p.state()? != "unknown" && f.code != "needs_person" {
                    p.forget()?;
                }
                let mut f = f;
                if !f.maybe_applied {
                    f.message = f.message.replacen(&format!("step 1 ({}): ", p.title), "", 1);
                    f.hint =
                        f.hint.map(|h| h.split("0 of 1 steps are done.").next().unwrap_or("").trim().to_string()).filter(|h| !h.is_empty());
                }
                return Err(f);
            }
        };
        for w in &o.problems {
            eprintln!("! {w}");
        }
        let mut data = o.data;
        if data.is_null() || data.as_object().is_some_and(Map::is_empty) {
            data = json!({ "ok": true, "sourceId": o.ids[0].1 });
        }
        self.out.show(&data, kind)
    }

    fn apply(&self, api: &Api, policy: &Policy, p: &Plan, jobs: usize) -> Res<()> {
        let talk = self.out.format == Format::Table;
        let say = |s: &str| {
            if talk {
                eprintln!("{}", out::clean(s))
            }
        };
        let o = Runner { api, plan: p, jobs, say: &say }.apply(policy)?;
        let ok = o.problems.is_empty();
        if talk {
            line(&format!(
                "\n{} done{}{}.",
                o.done,
                if o.recovered > 0 { format!(", {} of them found in the books after a lost answer", o.recovered) } else { String::new() },
                if o.skipped > 0 { format!(", {} were already done", o.skipped) } else { String::new() }
            ))?;
            for (k, before, after, _) in &o.totals {
                let (what, cur) = k.split_once(' ').unwrap_or((k, ""));
                line(&format!("{what}: {} → {}", money(*before, Some(cur)), money(*after, Some(cur))))?;
            }
            if ok {
                line("Verified: the books say what the plan said.")?;
            }
        } else {
            let ids: Vec<Value> = o.ids.iter().map(|(t, id)| json!({ "title": t, "sourceId": id })).collect();
            let totals: Map<String, Value> =
                o.totals.iter().map(|(k, b, a, planned)| (k.clone(), json!({ "before": b, "after": a, "planned": planned }))).collect();
            line(&json!({ "plan": p.id, "done": o.done, "recovered": o.recovered, "alreadyDone": o.skipped, "verified": ok, "problems": o.problems, "totals": totals, "steps": ids }).to_string())?;
        }
        if ok {
            return Ok(());
        }
        Err(Fail::new(Exit::Conflict, "verify", format!("applied, but not as planned: {}", o.problems.join("; "))))
    }

    /// Yes or no at a terminal; `None` when nobody can answer.
    fn ask(&self, p: &Plan) -> Option<bool> {
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            return None;
        }
        if self.out.plan(p).is_err() {
            return Some(false);
        }
        eprint!(
            "\nApply {}? Type yes: ",
            if p.steps.len() == 1 { "this change".into() } else { format!("these {} changes", p.steps.len()) }
        );
        std::io::stderr().flush().ok();
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).ok();
        Some(s.trim().eq_ignore_ascii_case("yes"))
    }

    // ---- any endpoint ----

    fn call(&self, api: &Api, policy: &Policy, e: &Endpoint, mut values: Fields, output: Option<&str>) -> Res<()> {
        if e.method != "GET" && !e.upload {
            let mut names = Names::new(api);
            names.quick = policy.max_amount.is_empty() && policy.approval == Approval::Plan && !self.cli.preview;
            return self.single(api, policy, names.call(e, values)?, "");
        }
        let mut upload = None;
        if e.upload {
            let i = values.iter().position(|(k, _)| k == "file").ok_or_else(|| Fail::usage(format!("{} needs file=@path", e.name)))?;
            upload = Some(text(&values.remove(i).1).trim_start_matches('@').to_string());
        }
        let (path, query, form) = e.place(values)?;
        if self.cli.preview && e.upload {
            return line(&json!({ "wouldSend": format!("{} {path}", e.method), "file": upload }).to_string());
        }
        let body = match &upload {
            Some(p) => {
                if policy.approval == Approval::Human {
                    let step = Step { title: format!("Upload {p}"), method: e.method.clone(), path: path.clone(), ..Default::default() };
                    let shown = Plan::new(api, step.title.clone(), vec![step], vec![]);
                    plan::approve(&shown, policy, None, true, || self.ask(&shown)).map_err(|mut f| {
                        if f.code == "needs_person" {
                            f.hint = Some("Run this upload command at a terminal to approve it.".into());
                        }
                        f
                    })?;
                }
                Body::File { path: p, fields: form.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), text(v))).collect() }
            }
            None => Body::None,
        };
        let a = api.send(&e.method, &path, &query, body)?;
        if let Some(file) = output {
            if file == "-" {
                std::io::stdout().write_all(&a.bytes)?;
                return Ok(());
            }
            if file.to_lowercase().ends_with(".pdf") && !a.bytes.starts_with(b"%PDF-") {
                return Err(Fail::new(
                    Exit::Server,
                    "not_pdf",
                    format!("the server sent {} instead of a PDF; nothing was saved", a.content_type),
                ));
            }
            std::fs::write(file, &a.bytes)?;
            return line(&if self.out.format == Format::Table {
                format!("Saved {file} ({} bytes)", a.bytes.len())
            } else {
                json!({ "saved": file, "bytes": a.bytes.len(), "type": a.content_type }).to_string()
            });
        }
        if !a.content_type.contains("json") {
            if out::tty() && !a.content_type.starts_with("text/") {
                return Err(Fail::usage(format!("this is {} data ({} bytes)", a.content_type, a.bytes.len()))
                    .hint(format!("Save it with: -o {}", a.filename.as_deref().unwrap_or("file"))));
            }
            std::io::stdout().write_all(&a.bytes)?;
            return Ok(());
        }
        let v = a.json()?;
        // `/api/resources/{resource}` rows get their record type's columns.
        let kind = path.strip_prefix("/api/resources/").and_then(|p| p.split('/').next()).unwrap_or(match e.name.as_str() {
            "invoices.listPage" => "invoices",
            "payments.listPage" => "payments",
            _ => "",
        });
        self.out.show(&v, kind)
    }

    fn list(&self, api: &Api, kind: &str, filters: &[String], limit: Option<usize>, all: bool) -> Res<()> {
        let r = resource(kind)?;
        let mut q = pairs(filters)?;
        if let Some((k, v)) = q.iter_mut().find(|(k, _)| k == "client") {
            *v = json!(id_of(&resolve(api, "clients", &text(v))?));
            *k = "clientSourceId".into();
        }
        let e = endpoint("resources.list")?;
        q.push(("resource".into(), json!(r)));
        let (path, query, _) = e.place(q)?;
        let query: Vec<(&str, &str)> = query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        if all {
            return self.out.show(&json!({ "data": all_rows(api, &path, &query)? }), r);
        }
        let n = limit.unwrap_or(25);
        let ask = (n + 1).to_string();
        let mut query = query;
        if !query.iter().any(|(k, _)| *k == "limit") {
            query.push(("limit", &ask));
        }
        let mut v = api.get_q(&path, &query)?;
        let more = v["data"].as_array_mut().is_some_and(|rows| {
            let more = rows.len() > n;
            rows.truncate(n);
            more
        });
        self.out.show(&v, r)?;
        if more {
            eprintln!("There are more than {n}. Add --all or --limit.");
        }
        Ok(())
    }

    // ---- looking ----

    fn status(&self, api: &Api) -> Res<()> {
        let day = today(api)?;
        let unbilled = format!("/api/dashboard/unbilled-time?year={}", day.year());
        let clients = "/api/clients/list?limit=1";
        let mut got = api.get_many(&[clients, &unbilled])?;
        let first = got.remove(clients).unwrap_or_default();
        let main = text(&first["data"]["kpis"]["currency"]);
        // One line a currency, never a sum across them.
        let others: Vec<String> = first["data"]["balanceCurrencies"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .filter(|c| *c != main)
            .map(|c| format!("{clients}&kpiCurrency={}", api::encode(&c)))
            .collect();
        let rest = api.get_many(&others.iter().map(String::as_str).collect::<Vec<_>>())?;
        let time = got.remove(&unbilled).unwrap_or_default();
        let hours: Vec<&Value> = time["unbilledTime"]["byCurrency"].as_array().into_iter().flatten().collect();
        let rows: Vec<Value> = std::iter::once(&first)
            .chain(others.iter().filter_map(|p| rest.get(p)))
            .map(|v| {
                let k = &v["data"]["kpis"];
                let t = hours.iter().find(|h| h["currency"] == k["currency"]);
                json!({ "currency": k["currency"], "outstanding": k["outstanding"], "overdue": k["overdue"], "draft": k["draft"],
                "unbilledTime": t.map_or(json!(0), |t| t["amount"].clone()) })
            })
            .collect();
        if self.out.format != Format::Table {
            return self.out.show(&json!({ "data": rows }), "");
        }
        let body: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                let cur = text(&r["currency"]);
                ["outstanding", "overdue", "draft", "unbilledTime"].iter().fold(vec![cur.clone()], |mut v, k| {
                    v.push(
                        decimal(&r[*k]).map_or_else(String::new, |d| money(d, Some(&cur)).trim_end_matches(&format!(" {cur}")).to_string()),
                    );
                    v
                })
            })
            .collect();
        line(&out::grid(&["", "Outstanding", "Overdue", "Draft", "Unbilled time"], &body, &[false, true, true, true, true]))
    }

    fn audit(&self, api: &Api) -> Res<()> {
        let found = work::audit(api, today(api)?)?;
        if self.out.format != Format::Table {
            return line(&json!(found).to_string());
        }
        if found.is_empty() {
            return line("Nothing needs attention.");
        }
        for f in &found {
            let sums: Vec<String> =
                f["totals"].as_object().into_iter().flatten().filter_map(|(c, d)| Some(money(decimal(d)?, Some(c)))).collect();
            line(&format!(
                "{} {}{}",
                text(&f["count"]),
                text(&f["check"]),
                if sums.is_empty() { String::new() } else { format!(": {}", sums.join(", ")) }
            ))?;
            let items = f["items"].as_array().map_or(&[][..], Vec::as_slice);
            for i in items.iter().take(5) {
                let parts: Vec<String> = i
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(_, v)| !v.is_null() && !v.is_array() && !v.is_object())
                    .map(|(k, v)| if k == "daysLate" { format!("{} days late", text(v)) } else { text(v) })
                    .collect();
                line(&format!("    {}", out::clean(&parts.join(" · "))))?;
            }
            if items.len() > 5 {
                line(&format!("    and {} more (-f json shows all)", items.len() - 5))?;
            }
            line(&format!("  → {}\n", text(&f["next"])))?;
        }
        Ok(())
    }

    fn whoami(&self, api: &Api, policy: &Policy) -> Res<()> {
        let v = api.get("/api/auth/session")?;
        let health = api.get("/api/health")?;
        let server = text(&health["version"]);
        self.out.show(&json!({
            "url": api.base, "user": v["user"]["email"], "role": v["user"]["role"], "business": v["business"]["name"],
            "bosbooks": server, "catalogue": catalog().bosbooks, "readOnly": api.read_only,
            "limits": if policy.max_amount.is_empty() { json!("none") } else { json!(policy.max_amount.iter().map(|(c, d)| format!("{c} {d}")).collect::<Vec<_>>().join(", ")) },
            "approval": policy.approval,
        }), "")?;
        if server != catalog().bosbooks {
            eprintln!(
                "This CLI was made for BosBooks {}; the server runs {server}. Newer endpoints may be missing here.",
                catalog().bosbooks
            );
        }
        Ok(())
    }

    fn find(&self, words: &str) -> Res<()> {
        let hits: Vec<Value> = find(words)
            .into_iter()
            .take(if self.out.full { 100 } else { 8 })
            .map(|e| json!({ "name": e.name, "changes": e.method != "GET", "what": first_sentence(&e.doc) }))
            .collect();
        if self.out.format != Format::Table {
            return line(&json!(hits).to_string());
        }
        if hits.is_empty() {
            return line("Nothing fits. Try other words.");
        }
        let width = hits.iter().map(|h| text(&h["name"]).chars().count()).max().unwrap_or(0);
        hits.iter().try_for_each(|h| line(&format!("{:width$}  {}", text(&h["name"]), text(&h["what"]))))
    }

    fn describe(&self, name: &str) -> Res<()> {
        let e = match endpoint(name) {
            Ok(e) => e,
            Err(f) => {
                let Ok(r) = resource(name) else { return Err(f) };
                let c = catalog();
                let actions: Vec<&String> =
                    c.actions.iter().filter(|(_, rs)| rs.iter().any(|x| x == "*" || x == r)).map(|(a, _)| a).collect();
                if self.out.format != Format::Table {
                    return line(&json!({ "type": r, "fields": c.resources[r], "actions": actions }).to_string());
                }
                line(&format!(
                    "{r}\n\nFields: {}\n\nActions: {}",
                    c.resources[r].join(", "),
                    actions.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ))?;
                return line("\nIn place of an id, client, project, invoice, category and service take a name: client=\"Acme Inc.\"");
            }
        };
        let names = |ps: &[catalog::Param]| -> Vec<Value> {
            ps.iter()
                .map(|p| if p.choices.is_empty() { json!({ "name": p.name }) } else { json!({ "name": p.name, "choices": p.choices }) })
                .collect()
        };
        let v = json!({ "name": e.name, "request": format!("{} {}", e.method, e.path), "what": e.doc, "path": names(&e.params), "query": names(&e.query), "body": e.body, "upload": e.upload });
        if self.out.format != Format::Table {
            return line(
                &Value::Object(
                    v.as_object()
                        .unwrap()
                        .iter()
                        .filter(|(_, x)| !x.is_null() && **x != json!([]) && **x != json!(false))
                        .map(|(k, x)| (k.clone(), x.clone()))
                        .collect(),
                )
                .to_string(),
            );
        }
        line(&format!("{}\n{} {}\n\n{}\n", e.name, e.method, e.path, e.doc))?;
        for (what, ps) in [("Path", &e.params), ("Query", &e.query)] {
            for p in ps {
                let choices: Vec<String> = p.choices.iter().map(text).collect();
                line(&format!(
                    "  {what:5}  {}{}",
                    p.name,
                    if choices.is_empty() { String::new() } else { format!(": {}", choices.join(", ")) }
                ))?;
            }
        }
        let required: Vec<&str> =
            e.body.as_ref().and_then(|b| b["required"].as_array()).into_iter().flatten().filter_map(Value::as_str).collect();
        for (k, s) in e.body.as_ref().and_then(|b| b["properties"].as_object()).into_iter().flatten() {
            let kind = s["enum"]
                .as_array()
                .map(|c| c.iter().map(text).collect::<Vec<_>>().join(", "))
                .unwrap_or_else(|| s["type"].as_str().unwrap_or("").to_string());
            line(&format!("  Body   {k}{} {kind}", if required.contains(&k.as_str()) { " (required)" } else { "" }))?;
        }
        if e.upload {
            line("  Body   file=@path (required)")?;
        }
        Ok(())
    }

    fn plans(&self, all: bool) -> Res<()> {
        let mut ps = Plan::all(false)?;
        if all {
            ps.extend(Plan::all(true)?);
        }
        let rows = ps
            .iter()
            .map(|p| Ok(json!({ "id": p.id, "state": p.state()?, "steps": p.steps.len(), "title": p.title, "created": p.created })))
            .collect::<Res<Vec<_>>>()?;
        self.out.show(&json!({ "data": rows }), "")
    }

    // ---- sign-in and rules ----

    fn login(&self, url: &str, stdin: bool, business: Option<String>) -> Res<()> {
        let url = api::clean_base(url)?;
        let name = self.cli.profile.clone().unwrap_or_else(|| url.split("://").nth(1).unwrap_or("default").to_string());
        let token = if stdin {
            read("-")?
        } else if let Ok(t) = std::env::var("BOSBOOKS_TOKEN") {
            t
        } else {
            eprintln!("Make a token in BosBooks (Settings, API tokens). A read-only one can never change anything.");
            rpassword::prompt_password("Token: ")?
        };
        let token = token.trim().to_string();
        let mut api = Api::new(&url, Some(token.clone()), business.clone())?;
        api.verbose = self.cli.verbose;
        let v = api.get("/api/auth/session")?;
        if v["authenticated"] != json!(true) {
            return Err(Fail::new(Exit::Auth, "bad_token", "BosBooks didn't accept that token"));
        }
        config::save_token(&name, &url, &token)?;
        let mut c = Config::load()?;
        let mut policy = c.profiles.get(&name).filter(|p| p.url == url).map(|p| p.policy.clone()).unwrap_or_default();
        policy.read_only |= self.cli.read_only;
        c.profiles.insert(name.clone(), Profile { url, business, policy });
        c.current = Some(name.clone());
        c.save()?;
        line(&format!("Signed in to {} as {} (profile {name}).", text(&v["business"]["name"]), text(&v["user"]["email"])))
    }

    fn profiles(&self, use_: Option<&str>) -> Res<()> {
        let mut c = Config::load()?;
        if let Some(n) = use_ {
            if !c.profiles.contains_key(n) {
                return Err(Fail::usage(format!("there is no profile named {n}")));
            }
            c.current = Some(n.into());
            c.save()?;
        }
        let rows: Vec<Value> = c
            .profiles
            .iter()
            .map(|(n, p)| json!({ "name": n, "url": p.url, "current": c.current.as_ref() == Some(n), "readOnly": p.policy.read_only }))
            .collect();
        self.out.show(&json!({ "data": rows }), "")
    }

    fn policy(&self, read_only: Option<&str>, max: &[String], approval: Option<ApprovalArg>) -> Res<()> {
        let mut c = Config::load()?;
        let (name, mut p) = c.pick(self.cli.profile.as_deref())?;
        let changes = read_only.is_some() || !max.is_empty() || approval.is_some();
        if changes {
            if !c.profiles.contains_key(&name) {
                return Err(Fail::usage("rules belong to a saved sign-in: run bosbooks login first"));
            }
            let mut new = p.policy.clone();
            if let Some(r) = read_only {
                new.read_only = r == "on";
            }
            for m in max {
                if m == "none" {
                    new.max_amount.clear();
                    continue;
                }
                let (cur, amount) = m.split_once('=').ok_or_else(|| Fail::usage(format!("{m:?} should be like USD=500")))?;
                let amount: Decimal = amount
                    .parse()
                    .ok()
                    .filter(|d: &Decimal| !d.is_sign_negative())
                    .ok_or_else(|| Fail::usage(format!("{amount:?} isn't an amount")))?;
                if cur.len() != 3 {
                    return Err(Fail::usage(format!("{cur:?} isn't a currency code")));
                }
                new.max_amount.insert(cur.to_uppercase(), amount);
            }
            if let Some(a) = approval {
                new.approval = match a {
                    ApprovalArg::Plan => Approval::Plan,
                    ApprovalArg::Human => Approval::Human,
                };
            }
            // Loosening a rule takes a person, so an agent that hits one can't just lift it here.
            if new.looser_than(&p.policy) {
                if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
                    return Err(Fail::new(Exit::Refused, "needs_person", "loosening a rule needs a person at a terminal"));
                }
                eprint!("This loosens the rules for {name}. Type yes: ");
                let mut s = String::new();
                std::io::stdin().read_line(&mut s)?;
                if !s.trim().eq_ignore_ascii_case("yes") {
                    return Err(Fail::new(Exit::Refused, "declined", "nothing changed"));
                }
            }
            p.policy = new;
            c.profiles.insert(name.clone(), p.clone());
            c.save()?;
        }
        let limits: Vec<String> = p.policy.max_amount.iter().map(|(c, d)| format!("{c} {d}")).collect();
        self.out.show(&json!({ "profile": name, "readOnly": p.policy.read_only, "limits": if limits.is_empty() { "none".into() } else { limits.join(", ") }, "approval": p.policy.approval }), "")
    }
}

fn first_sentence(doc: &str) -> String {
    let one = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    // Most start with the route, which `describe` shows: "POST /api/x: what it does".
    let one = match one.split_once(": ") {
        Some((route, what)) if route.contains("/api/") => what[..1].to_uppercase() + &what[1..],
        _ => one,
    };
    let end = one.find(". ").map_or(one.len(), |i| i + 1);
    let s: String = one[..end].chars().take(140).collect();
    if s.len() < end { format!("{s}…") } else { s }
}

fn read(file: &str) -> Res<String> {
    if file == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    std::fs::read_to_string(file).map_err(|e| Fail::usage(format!("can't read {file}: {e}")))
}

/// `--data` first, then `key=value`, which wins.
fn fields(data: &Option<String>, values: &[String]) -> Res<Fields> {
    let mut out: Fields = vec![];
    if let Some(d) = data {
        let s = if d == "-" {
            read("-")?
        } else if let Some(f) = d.strip_prefix('@') {
            read(f)?
        } else {
            d.clone()
        };
        match serde_json::from_str(&s) {
            Ok(Value::Object(o)) => out.extend(o),
            Ok(_) => return Err(Fail::usage("--data must be a JSON object")),
            Err(e) => return Err(Fail::usage(format!("--data isn't valid JSON: {e}"))),
        }
    }
    for (k, v) in pairs(values)? {
        out.retain(|(n, _)| *n != k);
        out.push((k, v));
    }
    Ok(out)
}

//! Turning what was asked into steps: single changes, batches, and the month's work.

use crate::api::{Api, encode};
use crate::books::{Period, id_of, label, lean_rows, resolve};
use crate::catalog::{Endpoint, catalog, check_field, resource};
use crate::fail::{Fail, Res};
use crate::out::money;
use crate::plan::{Check, Probe, Step, decimal, labels_in, random_id, text};
use jiff::civil::Date;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

pub type Fields = Vec<(String, Value)>;

// ---- single changes -------------------------------------------------------------------------

/// Record types whose amounts are money in the books.
const MONEY: &[&str] = &[
    "invoices",
    "payments",
    "expenses",
    "creditNotes",
    "bills",
    "billPayments",
    "otherIncome",
    "otherIncomes",
    "retainers",
    "recurringProfiles",
    "manualJournalEntries",
    "checkoutLinks",
    "bankTransactions",
];
/// Actions that move or bill money.
const MONEY_ACTIONS: &[&str] = &[
    "apply_credit",
    "refund_credit",
    "delete_refund",
    "convert_to_invoice",
    "generate_invoice",
    "generate_now",
    "invoice_excess",
    "duplicate",
    "undelete",
];
/// Actions that only set something, so a repeat changes nothing more.
const REPEATABLE: &[&str] = &["mark_sent", "archive", "restore", "undelete", "accept", "decline", "mark_billed", "mark_unbilled"];

fn money_val(v: &Value) -> Option<Decimal> {
    decimal(v).or_else(|| decimal(&v["amount"]))
}

fn lines_amount(lines: &[Value]) -> Option<Decimal> {
    if lines.is_empty() {
        return None;
    }
    let (mut debits, mut credits, mut saw_dc) = (Decimal::ZERO, Decimal::ZERO, false);
    let (mut sum, mut saw_regular) = (Decimal::ZERO, false);
    for l in lines {
        let d = ["debit", "debitAmount", "debit_amount"].iter().find_map(|k| money_val(&l[*k]));
        let c = ["credit", "creditAmount", "credit_amount"].iter().find_map(|k| money_val(&l[*k]));
        if d.is_some() || c.is_some() {
            saw_dc = true;
            debits += d.unwrap_or_default().abs();
            credits += c.unwrap_or_default().abs();
            continue;
        }
        let unit = ["unitCost", "unitCostAmount", "unit_cost", "rate"].iter().find_map(|k| money_val(&l[*k]));
        let qty = ["qty", "quantity"].iter().find_map(|k| decimal(&l[*k])).unwrap_or(Decimal::ONE);
        let one = unit.map(|u| (u * qty).abs()).or_else(|| money_val(&l["amount"]).map(|a| a.abs()))?;
        saw_regular = true;
        sum += one;
    }
    if saw_dc && !saw_regular {
        Some(debits.max(credits))
    } else if saw_dc {
        Some(sum + debits.max(credits))
    } else {
        Some(sum)
    }
}

/// The amount a body states: its own, its lines', or every amount inside it.
fn amount_in(body: &Value) -> Option<Decimal> {
    let parsed_lines: Option<Value> = body
        .get("linesJson")
        .or_else(|| body.get("lines_json"))
        .and_then(|v| v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).or_else(|| Some(v.clone())));
    let raw_lines = body
        .get("lines")
        .or_else(|| body.get("details"))
        .or_else(|| body.get("entries"))
        .or(parsed_lines.as_ref())
        .filter(|v| !v.is_null());
    let own = money_val(&body["amount"]);
    if let Some(v) = raw_lines {
        let lines = v.as_array().and_then(|a| lines_amount(a))?;
        return Some(match own {
            Some(a) if a.abs() > lines => a,
            _ => lines,
        });
    }
    if let Some(a) = own {
        return Some(a);
    }
    if let Some(dc) = ["totalDebit", "totalCredit"].iter().filter_map(|k| money_val(&body[*k]).map(|a| a.abs())).max() {
        return Some(dc);
    }
    fn walk(v: &Value, sum: &mut Option<Decimal>) {
        match v {
            Value::Array(a) => a.iter().for_each(|x| walk(x, sum)),
            Value::Object(o) => o.iter().for_each(|(k, x)| match decimal(x).filter(|_| k.to_lowercase().contains("amount")) {
                Some(d) => *sum = Some(sum.unwrap_or_default() + d.abs()),
                None => walk(x, sum),
            }),
            _ => {}
        }
    }
    let mut sum = None;
    walk(body, &mut sum);
    sum
}

fn touches_money(body: &Value) -> bool {
    let Some(o) = body.as_object() else { return false };
    o.keys().any(|k| {
        let low = k.to_lowercase();
        matches!(
            low.as_str(),
            "lines"
                | "linesjson"
                | "lines_json"
                | "details"
                | "entries"
                | "discountvalue"
                | "discounttotal"
                | "depositpercentage"
                | "markuppercent"
                | "rate"
        ) || ["amount", "debit", "credit", "price", "cost"].iter().any(|w| low.contains(w))
    })
}

fn currency_in(body: &Value) -> Option<String> {
    ["currencyCode", "currency", "currency_code"].iter().find_map(|k| body[*k].as_str()).map(str::to_uppercase)
}

/// `client=Acme` as `clientSourceId`: a name wherever a record's id is asked for.
fn by_name(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "client" => ("clientSourceId", "clients"),
        "project" => ("projectSourceId", "projects"),
        "invoice" => ("invoiceSourceId", "invoices"),
        "category" => ("categorySourceId", "expenseCategories"),
        "service" => ("serviceSourceId", "services"),
        "creditNote" => ("creditNoteSourceId", "creditNotes"),
        _ => return None,
    })
}

/// Looks up names, remembering them: a batch names the same client many times.
pub struct Names<'a> {
    pub api: &'a Api,
    /// Take `id:5` as given: nothing needs the record's amount or name.
    pub quick: bool,
    seen: HashMap<(String, String), Value>,
}
impl<'a> Names<'a> {
    pub fn new(api: &'a Api) -> Self {
        Names { api, quick: false, seen: HashMap::new() }
    }
    pub fn get(&mut self, resource: &str, said: &str) -> Res<Value> {
        let key = (resource.to_string(), said.to_string());
        if let Some(v) = self.seen.get(&key) {
            return Ok(v.clone());
        }
        let v = resolve(self.api, resource, said)?;
        self.seen.insert(key, v.clone());
        Ok(v)
    }

    fn fields(&mut self, resource: Option<&str>, values: Fields) -> Res<Map<String, Value>> {
        let mut out = Map::new();
        for (k, v) in values {
            match (by_name(&k), v.as_str()) {
                (Some((field, _)), Some(s)) if s.starts_with('@') => drop(out.insert(field.into(), v)),
                (Some((field, kind)), Some(s)) => drop(out.insert(field.into(), json!(id_of(&self.get(kind, s)?)))),
                _ => {
                    if let Some(r) = resource {
                        check_field(r, &k)?;
                    }
                    out.insert(k, v);
                }
            }
        }
        Ok(out)
    }

    pub fn create(&mut self, kind: &str, values: Fields) -> Res<Step> {
        let r = resource(kind)?;
        let mut body = Value::Object(self.fields(Some(r), values)?);
        let (amount, currency) = (amount_in(&body), currency_in(&body));
        let called =
            ["organization", "title", "name", "vendor", "institutionName", "description", "notes"].iter().find_map(|k| body[*k].as_str());
        let title = format!("Create {}{}", one(r), called.map(|c| format!(" {c}")).unwrap_or_default());
        body["clientRequestId"] = json!(format!("cli-{}", random_id()));
        Ok(Step {
            title,
            money: MONEY.contains(&r),
            amount: amount.filter(|_| MONEY.contains(&r)),
            currency,
            method: "POST".into(),
            path: format!("/api/resources/{r}"),
            body,
            probe: Probe::Created { resource: r.into() },
            ..Default::default()
        })
    }

    pub fn update(&mut self, kind: &str, said: &str, values: Fields) -> Res<Step> {
        let r = resource(kind)?;
        let mut body = Value::Object(self.fields(Some(r), values)?);
        if body.as_object().is_some_and(Map::is_empty) {
            return Err(Fail::usage("nothing to change: add key=value"));
        }
        let (id, name, mut record) = self.target(r, said)?;
        let path = format!("/api/resources/{r}/{id}");
        if !said.starts_with('@') {
            // Someone else's edit after this read makes the server refuse the change (409).
            let mut v = self.api.get(&path)?;
            let version = Some(&v["version"]).filter(|x| !x.is_null()).unwrap_or(&v["data"]["version"]).clone();
            if !version.is_null() && body.get("expectedVersion").is_none() {
                body["expectedVersion"] = version;
            }
            record = Some(v["data"].take());
        }
        let is_money = MONEY.contains(&r);
        let amount = amount_in(&body).filter(|_| is_money);
        Ok(Step {
            title: format!("Change {} {}", one(r), record.as_ref().map_or(name, |v| label(r, v))),
            money: amount.is_some() || (is_money && touches_money(&body)),
            amount,
            currency: currency_in(&body).or_else(|| record.as_ref().and_then(currency_in)),
            method: "PUT".into(),
            probe: Probe::Reflects { path: path.clone() },
            path,
            body,
            ..Default::default()
        })
    }

    pub fn delete(&mut self, kind: &str, said: &str) -> Res<Step> {
        let r = resource(kind)?;
        // Always look first: once it is gone, a wrong id and a lost answer look the same.
        self.quick = false;
        let (id, name, record) = self.target(r, said)?;
        let path = format!("/api/resources/{r}/{id}");
        let rec = record.unwrap_or(Value::Null);
        Ok(Step {
            title: format!("Delete {} {name}", one(r)),
            money: MONEY.contains(&r),
            amount: decimal(&rec["amount"]).filter(|_| MONEY.contains(&r)),
            currency: currency_in(&rec),
            method: "DELETE".into(),
            probe: Probe::Gone { path: path.clone() },
            path,
            ..Default::default()
        })
    }

    pub fn action(&mut self, action: &str, kind: &str, said: &str, values: Fields) -> Res<Step> {
        let r = resource(kind)?;
        let known = &catalog().actions;
        let action = action.replace('-', "_");
        let fits = |rs: &Vec<String>| rs.iter().any(|x| x == "*" || x == r);
        if !known.get(&action).is_some_and(fits) {
            let can: Vec<&str> = known.iter().filter(|(_, rs)| fits(rs)).map(|(a, _)| a.as_str()).collect();
            return Err(Fail::usage(format!("{r} can't {action}")).hint(format!("They can: {}", can.join(", "))));
        }
        let mut body = Value::Object(self.fields(None, values)?);
        let (id, name, record) = if said == "all" { ("all".to_string(), "all".to_string(), None) } else { self.target(r, said)? };
        let rec = record.unwrap_or(Value::Null);
        let moves =
            (MONEY_ACTIONS.contains(&action.as_str()) || (action == "restore" && MONEY.contains(&r))) && body["preview"] != json!(true);
        let probe = if action == "apply_credit" {
            if body.get("requestId").is_none() {
                body["requestId"] = json!(format!("cli-{}", random_id()));
            }
            Probe::Replay
        } else if REPEATABLE.contains(&action.as_str()) {
            Probe::Replay
        } else {
            Probe::Nothing
        };
        Ok(Step {
            title: format!("{} {} {name}", action.replace('_', " "), one(r)),
            money: moves,
            // What it states, else the whole record's; time and retainers state nothing.
            amount: amount_in(&body)
                .or_else(|| decimal(&rec["amount"]).filter(|_| MONEY.contains(&r) || r == "estimates"))
                .filter(|_| moves),
            currency: currency_in(&body).or_else(|| currency_in(&rec)),
            method: "POST".into(),
            path: format!("/api/resources/{r}/{id}/actions/{action}"),
            body,
            probe,
            ..Default::default()
        })
    }

    /// Any endpoint. Generic record endpoints get the same care as the commands for them.
    pub fn call(&mut self, e: &Endpoint, values: Fields) -> Res<Step> {
        let take = |values: &mut Fields, k: &str| -> Res<String> {
            let i = values.iter().position(|(n, _)| n == k).ok_or_else(|| Fail::usage(format!("{} needs {k}=…", e.name)))?;
            Ok(text(&values.remove(i).1))
        };
        let by_id = |s: String| if s.starts_with('@') || s == "all" { s } else { format!("id:{s}") };
        let mut values = values;
        match e.name.as_str() {
            "resources.create" => {
                let r = take(&mut values, "resource")?;
                return self.create(&r, values);
            }
            "resources.update" => {
                let (r, id) = (take(&mut values, "resource")?, take(&mut values, "sourceId")?);
                return self.update(&r, &by_id(id), values);
            }
            "resources.delete" => {
                let (r, id) = (take(&mut values, "resource")?, take(&mut values, "sourceId")?);
                return self.delete(&r, &by_id(id));
            }
            "resources.action" => {
                let (r, id, a) = (take(&mut values, "resource")?, take(&mut values, "sourceId")?, take(&mut values, "action")?);
                return self.action(&a, &r, &by_id(id), values);
            }
            _ => {}
        }
        if e.takes_request_id() && !values.iter().any(|(k, _)| k == "requestId") {
            values.push(("requestId".into(), json!(format!("cli-{}", random_id()))));
        }
        let (mut path, query, body) = e.place(values)?;
        for (i, (k, v)) in query.iter().enumerate() {
            path.push_str(&format!("{}{}={}", if i == 0 { '?' } else { '&' }, encode(k), encode(v)));
        }
        let low = e.path.to_lowercase();
        let moves = [
            "refund",
            "charge",
            "/pay",
            "credit",
            "transfer",
            "checkout",
            "create-expense",
            "create-income",
            "bulk",
            "/autopay",
            "/tax-payments",
            "/mark-bill-payment",
            "/expenses/recurring",
        ]
        .iter()
        .any(|w| low.contains(w))
            || matches!(
                e.name.as_str(),
                "expenses.create"
                    | "expenses.delete"
                    | "expenses.drafts.save"
                    | "expenses.mileage.create"
                    | "expenses.mileage.update"
                    | "expenses.mileage.delete"
            );
        let amount = amount_in(&body);
        let probe = if e.takes_request_id() || e.method == "PUT" || e.name == "banking.transactions.unmatch" {
            Probe::Replay
        } else if e.name == "banking.transactions.match" {
            let has_id = !body["sourceId"].is_null() && body["sourceId"] != "";
            let has_type = !body["type"].is_null() && body["type"] != "";
            if body["type"] != "transfer" && has_id {
                Probe::Shows {
                    check: Check {
                        path: path.clone(),
                        at: "/transaction/match/sourceId".into(),
                        is: body["sourceId"].clone(),
                        what: "the match".into(),
                    },
                }
            } else if has_type {
                Probe::Shows {
                    check: Check {
                        path: path.clone(),
                        at: "/transaction/match/type".into(),
                        is: body["type"].clone(),
                        what: "the match".into(),
                    },
                }
            } else {
                Probe::Nothing
            }
        } else {
            Probe::Nothing
        };
        Ok(Step {
            title: format!("{} {}", e.name, path.split('/').skip(3).collect::<Vec<_>>().join("/")),
            money: moves || amount.is_some(),
            amount,
            currency: currency_in(&body),
            method: e.method.clone(),
            path,
            body,
            probe,
            ..Default::default()
        })
    }

    /// Path part, name for people, and the record unless an earlier step makes it.
    fn target(&mut self, r: &str, said: &str) -> Res<(String, String, Option<Value>)> {
        if said.starts_with('@') {
            return Ok((said.to_string(), said.to_string(), None));
        }
        if let (true, Some(id)) = (self.quick, said.strip_prefix("id:")) {
            return Ok((encode(id), id.to_string(), None));
        }
        let rec = self.get(r, said)?;
        Ok((encode(&id_of(&rec)), label(r, &rec), Some(rec)))
    }
}

/// `invoices` as `invoice`, for a title.
fn one(r: &str) -> String {
    let spaced: String = r.chars().flat_map(|c| if c.is_uppercase() { vec![' ', c.to_ascii_lowercase()] } else { vec![c] }).collect();
    match spaced.strip_suffix("ies") {
        Some(s) => format!("{s}y"),
        None => spaced.strip_suffix('s').map(str::to_string).unwrap_or(spaced),
    }
}

// ---- batch ----------------------------------------------------------------------------------

/// One line of a batch file:
/// `{"create":"clients","as":"acme","with":{…}}`, `{"update":"invoices","id":"@inv","with":{…}}`,
/// `{"delete":"items","id":"id:4"}`, `{"do":"mark_sent","on":"invoices","id":"@inv","with":{…}}` or
/// `{"call":"banking.transactions.match","with":{…}}`.
pub fn batch(api: &Api, lines: &str) -> Res<Vec<Step>> {
    let mut names = Names::new(api);
    let mut steps: Vec<Step> = vec![];
    let mut known: HashSet<String> = HashSet::new();
    for (n, line) in lines.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let at = |mut f: Fail| {
            f.message = format!("line {}: {}", n + 1, f.message);
            f
        };
        let v: Value = serde_json::from_str(line).map_err(|e| at(Fail::usage(format!("not JSON: {e}"))))?;
        let Value::Object(o) = &v else { return Err(at(Fail::usage("each line must be a JSON object"))) };
        if let Some(k) = o.keys().find(|k| !["create", "update", "delete", "do", "on", "call", "id", "as", "with"].contains(&k.as_str())) {
            return Err(at(Fail::usage(format!("{k:?} isn't part of a batch line")).hint("Put the record's own fields inside \"with\".")));
        }
        let get = |k: &str| match &v[k] {
            Value::Null => Err(at(Fail::usage(format!("{k:?} is missing")))),
            x => Ok(text(x)),
        };
        let with: Fields = v["with"].as_object().map(|w| w.iter().map(|(k, x)| (k.clone(), x.clone())).collect()).unwrap_or_default();
        let step = if v.get("create").is_some() {
            names.create(&get("create")?, with)
        } else if v.get("update").is_some() {
            names.update(&get("update")?, &get("id")?, with)
        } else if v.get("delete").is_some() {
            names.delete(&get("delete")?, &get("id")?)
        } else if v.get("do").is_some() {
            names.action(&get("do")?, &get("on")?, &get("id")?, with)
        } else if v.get("call").is_some() {
            crate::catalog::endpoint(&get("call")?).and_then(|e| {
                if e.method == "GET" || e.upload {
                    Err(Fail::usage(format!("{} can't be a batch step", e.name)))
                } else {
                    names.call(e, with)
                }
            })
        } else {
            Err(Fail::usage("the line needs create, update, delete, do or call"))
        };
        let mut step = step.map_err(at)?;
        if let Some(missing) = step.needs().iter().find(|l| !known.contains(*l)) {
            return Err(at(Fail::usage(format!("@{missing} isn't the \"as\" of an earlier line"))));
        }
        if let Some(l) = v["as"].as_str() {
            if labels_of(&json!(format!("@{l}"))) != [l] {
                return Err(at(Fail::usage(format!("{l:?}: a label is letters, digits, - and _"))));
            }
            if !known.insert(l.to_string()) {
                return Err(at(Fail::usage(format!("two lines are called {l:?}"))));
            }
            step.label = Some(l.to_string());
        }
        steps.push(step);
    }
    order(&mut steps);
    Ok(steps)
}

fn labels_of(v: &Value) -> Vec<String> {
    let mut out = vec![];
    labels_in(v, &mut out);
    out
}

/// What each step must wait for, so the rest can run side by side. A create waits for the records
/// it names and for changes to them; a change to a labelled record waits for everything before it
/// that names that record; any other change waits for all before it and holds up all after it.
/// Numbered documents are made in the file's order, so their numbers follow it.
fn order(steps: &mut [Step]) {
    let mut wall: Option<usize> = None;
    let mut made: HashMap<String, usize> = HashMap::new();
    let mut changed: HashMap<String, usize> = HashMap::new();
    let mut named: HashMap<String, Vec<usize>> = HashMap::new();
    let mut last_numbered: HashMap<String, usize> = HashMap::new();
    for (i, s) in steps.iter_mut().enumerate() {
        let needs = s.needs();
        let creates = matches!(s.probe, Probe::Created { .. });
        let mut after: HashSet<usize> = wall.into_iter().collect();
        if !creates && needs.is_empty() {
            after.extend(0..i);
            wall = Some(i);
        }
        for l in &needs {
            after.extend(made.get(l));
            after.extend(changed.get(l));
            if !creates {
                after.extend(named.get(l).into_iter().flatten());
                changed.insert(l.clone(), i);
            }
            named.entry(l.clone()).or_default().push(i);
        }
        if let Probe::Created { resource } = &s.probe
            && ["invoices", "estimates", "creditNotes", "bills"].contains(&resource.as_str())
        {
            after.extend(last_numbered.insert(resource.clone(), i));
        }
        if let Some(l) = &s.label {
            made.insert(l.clone(), i);
        }
        let mut after: Vec<usize> = after.into_iter().collect();
        after.sort_unstable();
        s.after = Some(after);
    }
}

// ---- the month's work -----------------------------------------------------------------------

pub type Planned = (Vec<Step>, Vec<String>);

fn check(path: String, at: &str, is: Value, what: String) -> Check {
    Check { path, at: at.into(), is, what }
}

/// An invoice for each client's unbilled time and expenses in the period.
pub fn invoices(api: &Api, client: Option<&str>, p: Period, format: &str, expenses: bool) -> Res<Planned> {
    let only = client.map(|c| resolve(api, "clients", c)).transpose()?;
    let (from, to) = (p.from.to_string(), p.to.to_string());
    let v = api.preview("/api/resources/timeEntries/all/actions/unbilled_summary", &json!({ "dateFrom": from, "dateTo": to }))?;
    let mut steps = vec![];
    let mut left = vec![];
    for c in v["clients"].as_array().into_iter().flatten() {
        let (id, name) = (text(&c["clientSourceId"]), text(&c["clientName"]));
        if only.as_ref().is_some_and(|o| id_of(o) != id) {
            continue;
        }
        let mut body = json!({
            "clientSourceId": id, "dateFrom": from, "dateTo": to, "format": format,
            "includeExpenses": if expenses { "all" } else { "none" }, "preview": true,
        });
        let answer = match api.preview("/api/resources/timeEntries/all/actions/generate_invoice", &body) {
            Ok(a) if a["ok"] != json!(false) => a,
            Ok(a) => {
                left.push(format!("{name}: {}", text(&a["error"])));
                continue;
            }
            Err(f) if matches!(f.status, Some(400 | 409 | 422)) => {
                left.push(format!("{name}: {}", f.message));
                continue;
            }
            Err(f) => return Err(f),
        };
        let pre = &answer["preview"];
        let billed = pre["alreadyBilled"].as_array().map_or(&[][..], Vec::as_slice);
        if !billed.is_empty() {
            let which: Vec<String> = billed.iter().map(|b| text(&b["title"])).collect();
            left.push(format!(
                "{name}: a flat-rate project is already billed in full ({}). Invoice the rest by project in BosBooks.",
                which.join(", ")
            ));
            continue;
        }
        let ids = |list: &str, one: &dyn Fn(&Value) -> Vec<String>| -> Vec<String> {
            pre[list].as_array().into_iter().flatten().flat_map(one).collect()
        };
        let time = ids("lines", &|l| l["modernTimeEntries"].as_array().into_iter().flatten().map(text).collect());
        let costs = ids("extraLines", &|l| l["expenseSourceId"].as_str().map(str::to_string).into_iter().collect());
        let extra: Decimal = pre["extraLines"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| {
                decimal(&l["amount"])
                    .unwrap_or_else(|| decimal(&l["unitCost"]).unwrap_or_default() * decimal(&l["qty"]).unwrap_or(Decimal::ONE))
            })
            .sum();
        let total = decimal(&pre["total"]).unwrap_or_default() + extra;
        if time.is_empty() && costs.is_empty() || total.is_zero() {
            // Nothing on it could show, after a lost answer, that the invoice was made.
            left.push(if total.is_zero() {
                format!("{name}: nothing billable in this period")
            } else {
                format!(
                    "{name}: {} of flat fees without time or expenses. Invoice it in BosBooks.",
                    money(total, Some(&text(&pre["currencyCode"])))
                )
            });
            continue;
        }
        let other = answer["expensesOtherCurrency"].as_u64().unwrap_or(0);
        if other > 0 {
            left.push(format!("{name}: {other} expenses in another currency aren't on the invoice"));
        }
        let cur = text(&pre["currencyCode"]);
        let taxed =
            pre["extraLines"].as_array().into_iter().flatten().chain(pre["lines"].as_array().into_iter().flatten()).any(|l| {
                ["taxRate1", "taxRate2", "taxPercent1", "taxPercent2"].iter().any(|k| decimal(&l[*k]).is_some_and(|d| !d.is_zero()))
            });
        let probe = match (time.first(), costs.first()) {
            (Some(t), _) => format!("/api/resources/timeEntries/{}", encode(t)),
            (None, Some(e)) => format!("/api/resources/expenses/{}", encode(e)),
            (None, None) => unreachable!("one of them isn't empty"),
        };
        let o = body.as_object_mut().expect("an object");
        o.shift_remove("preview");
        o.insert("expectTimeEntryIds".into(), json!(time));
        o.insert("expectExpenseIds".into(), json!(costs));
        let mut expect = vec![check("/api/resources/invoices/{id}".into(), "/data/status", json!("draft"), "its status".into())];
        let mut effect = BTreeMap::new();
        if taxed {
            left.push(format!("{name}: tax on the expense lines comes on top of {}", money(total, Some(&cur))));
        } else {
            expect.push(check("/api/resources/invoices/{id}".into(), "/data/amount", json!(total.to_string()), "its total".into()));
            effect.insert(format!("draft {cur}"), total);
        }
        let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        steps.push(Step {
            title: format!(
                "Draft an invoice for {name}: {}, {}",
                count(time.len(), "time entry", "time entries"),
                count(costs.len(), "expense", "expenses")
            ),
            amount: Some(total),
            currency: Some(cur),
            money: true,
            method: "POST".into(),
            path: "/api/resources/timeEntries/all/actions/generate_invoice".into(),
            body,
            expect,
            probe: Probe::Linked { path: probe, at: "/data/invoiceSourceId".into() },
            effect,
            ..Default::default()
        });
    }
    if let (Some(o), true) = (&only, steps.is_empty() && left.is_empty()) {
        left.push(format!("{}: nothing unbilled from {from} to {to}", label("clients", o)));
    }
    Ok((steps, left))
}

/// Every unpaid invoice. With `owed` alone BosBooks doesn't say how many there are.
const OWED: &[(&str, &str)] = &[("owed", "1"), ("to", "9999-12-31")];

/// Unused credit against what the same client owes, oldest first on both sides.
pub fn credits(api: &Api, client: Option<&str>) -> Res<Planned> {
    let only = client.map(|c| resolve(api, "clients", c)).transpose()?.map(|c| id_of(&c));
    let mut q = vec![];
    if let Some(id) = &only {
        q.push(("clientSourceId", id.as_str()));
    }
    let mut notes: Vec<Value> = lean_rows(api, "/api/resources/creditNotes", &q)?;
    notes.retain(|c| decimal(&c["remainingAmount"]).is_some_and(|d| d > Decimal::ZERO) && c["visibilityState"] != json!(1));
    notes.sort_by_key(|c| (text(&c["date"]), c["id"].as_i64()));
    let mut q = OWED.to_vec();
    if let Some(id) = &only {
        q.push(("client", id.as_str()));
    }
    let mut owed = if notes.is_empty() { vec![] } else { lean_rows(api, "/api/invoices/list", &q)? };
    owed.sort_by_key(|i| (text(&i["createDate"]), i["id"].as_i64()));
    Ok(spread(&notes, &owed))
}

fn spread(notes: &[Value], owed: &[Value]) -> Planned {
    let mut due: Vec<Decimal> = owed.iter().map(|i| decimal(&i["outstanding"]).unwrap_or_default()).collect();
    let mut steps: Vec<Step> = vec![];
    let mut left = vec![];
    // The step that last touched each client's money: the next one waits for it.
    let mut last: HashMap<String, usize> = HashMap::new();
    for c in notes {
        let (cur, client, number) = (text(&c["currencyCode"]), text(&c["clientSourceId"]), text(&c["creditNumber"]));
        let credit = format!("/api/resources/creditNotes/{}", encode(&id_of(c)));
        let mut rest = decimal(&c["remainingAmount"]).unwrap_or_default();
        for (i, inv) in owed.iter().enumerate() {
            if rest.is_zero() {
                break;
            }
            if text(&inv["clientSourceId"]) != client || text(&inv["currencyCode"]) != cur || due[i] <= Decimal::ZERO {
                continue;
            }
            let use_ = rest.min(due[i]);
            let invoice = format!("/api/resources/invoices/{}", encode(&id_of(inv)));
            let no = text(&inv["invoiceNumber"]);
            let guards = vec![
                check(credit.clone(), "/data/remainingAmount", json!(rest.to_string()), format!("credit {number}'s balance")),
                check(invoice.clone(), "/data/outstanding", json!(due[i].to_string()), format!("invoice {no}'s balance")),
            ];
            rest -= use_;
            due[i] -= use_;
            // Only the last step that touches a record says what it ends at.
            for s in steps.iter_mut() {
                s.expect.retain(|x| x.path != credit && x.path != invoice);
            }
            steps.push(Step {
                title: format!("Apply credit {number} to invoice {no} ({})", text(&inv["clientName"])),
                amount: Some(use_),
                currency: Some(cur.clone()),
                money: true,
                method: "POST".into(),
                path: format!("{invoice}/actions/apply_credit"),
                body: json!({ "creditNoteSourceId": id_of(c), "amount": use_.to_string(), "requestId": format!("cli-{}", random_id()) }),
                guards,
                expect: vec![
                    check(credit.clone(), "/data/remainingAmount", json!(rest.to_string()), format!("credit {number}'s balance")),
                    check(invoice.clone(), "/data/outstanding", json!(due[i].to_string()), format!("invoice {no}'s balance")),
                ],
                probe: Probe::Replay,
                after: Some(last.insert(client.clone(), steps.len()).into_iter().collect()),
                effect: [(format!("outstanding {cur}"), -use_)].into(),
                ..Default::default()
            });
        }
        if !rest.is_zero() {
            left.push(format!("credit {number}: {} stays unused, nothing open to put it on", money(rest, Some(&cur))));
        }
    }
    (steps, left)
}

/// How surely a bank line is a record, 0 to 100. The server only offers records with the same
/// amount, currency and direction; this adds how close the dates are and whether the name agrees.
fn score(line_date: &str, line_text: &str, date: &str, label: &str) -> u32 {
    let day = |s: &str| s.get(..10).and_then(|d| d.parse::<Date>().ok());
    let days = match (day(line_date), day(date)) {
        (Some(a), Some(b)) => a.since(b).map_or(999, |s| s.get_days().abs()),
        _ => 999,
    };
    let near = match days {
        0..=3 => 30,
        4..=7 => 20,
        8..=14 => 10,
        _ => 0,
    };
    let words = |s: &str| -> HashSet<String> {
        const COMMON: &[&str] = &[
            "payment", "expense", "invoice", "the", "and", "inc", "llc", "ltd", "ach", "transfer", "deposit", "bill", "income", "card",
            "company",
        ];
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 2 && !COMMON.contains(w) && !w.bytes().all(|b| b.is_ascii_digit()))
            .map(str::to_string)
            .collect()
    };
    50 + near + if words(line_text).is_disjoint(&words(label)) { 0 } else { 20 }
}

/// Matches bank lines to records when one fits clearly better than the others.
pub fn reconcile(api: &Api, p: Period, confidence: u32) -> Res<Planned> {
    let mut lines = vec![];
    for c in lean_rows(api, "/api/resources/bankConnections", &[])? {
        let rows = lean_rows(api, "/api/banking/transactions/list", &[("connection", &id_of(&c))])?;
        lines.extend(rows.into_iter().filter(|t| t["status"] == "unmatched" && t["date"].as_str().is_some_and(|d| p.has(d))));
    }
    let paths: Vec<String> = lines.iter().map(|t| format!("/api/banking/transactions/{}/match", encode(&id_of(t)))).collect();
    let mut found = api.get_many(&paths.iter().map(String::as_str).collect::<Vec<_>>())?;
    let offers: Vec<(String, Value)> = paths
        .into_iter()
        .map(|p| {
            let v = found.remove(&p).unwrap_or(Value::Null);
            (p, v)
        })
        .collect();
    Ok(pair(&offers, confidence))
}

fn pair(offers: &[(String, Value)], confidence: u32) -> Planned {
    let mut left = vec![];
    // (score, line, candidate): the best offers are settled first, and a record is used once.
    let mut all: Vec<(u32, usize, &Value)> = vec![];
    for (i, (_, v)) in offers.iter().enumerate() {
        let t = &v["transaction"];
        let said = format!("{} {}", text(&t["merchant"]), text(&t["description"]));
        all.extend(
            v["candidates"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| (score(&text(&t["date"]), &said, &text(&c["date"]), &text(&c["label"])), i, c)),
        );
    }
    let key = |c: &Value| (text(&c["type"]), text(&c["sourceId"]));
    let by_id: HashMap<String, usize> = offers.iter().enumerate().map(|(i, (_, v))| (text(&v["transaction"]["sourceId"]), i)).collect();
    let mut picks: BTreeMap<usize, (u32, &Value)> = BTreeMap::new();
    let mut top: HashMap<usize, &Value> = HashMap::new();
    let mut contested: HashSet<usize> = HashSet::new();
    let mut why: HashMap<usize, String> = HashMap::new();
    for (i, (_, v)) in offers.iter().enumerate() {
        let mut mine: Vec<&(u32, usize, &Value)> = all.iter().filter(|(_, l, _)| *l == i).collect();
        mine.sort_by_key(|(s, _, _)| std::cmp::Reverse(*s));
        let Some((best, _, c)) = mine.first() else {
            why.insert(i, "no record fits".into());
            continue;
        };
        top.insert(i, c);
        // Another record that fits this line, or another line that fits this record, as well.
        let rival = mine.get(1).is_some_and(|(s, _, _)| s + 10 > *best)
            || all.iter().any(|(s, l, o)| *l != i && key(o) == key(c) && s + 10 > *best);
        if rival {
            contested.insert(i);
            why.insert(i, format!("{} records or lines fit equally well", mine.len().max(2)));
        } else if *best < confidence {
            why.insert(i, format!("best guess is {} ({}), {best} of 100", text(&c["label"]), text(&c["date"])));
        } else if v["transaction"]["match"].is_null() {
            picks.insert(i, (*best, c));
        }
    }
    // One transfer request marks both accounts; drop the second side, and don't override a contested one.
    let mut covered: HashSet<usize> = HashSet::new();
    let mut dropped: Vec<(usize, String)> = vec![];
    for (&i, &(_, c)) in &picks {
        if c["type"] != "transfer" {
            continue;
        }
        let Some(&j) = by_id.get(&text(&c["sourceId"])).filter(|&&j| j != i) else { continue };
        let me = text(&offers[i].1["transaction"]["sourceId"]);
        let back = |x: &Value| x["type"] == "transfer" && text(&x["sourceId"]) == me;
        if picks.get(&j).is_some_and(|(_, cj)| back(cj)) {
            if i < j {
                covered.insert(j);
            }
        } else if !picks.contains_key(&j)
            && !contested.contains(&j)
            && offers[j].1["transaction"]["match"].is_null()
            && top.get(&j).is_some_and(|cj| back(cj))
        {
            covered.insert(j);
        } else {
            dropped.push((i, "the other side of this transfer isn't a clear match".into()));
        }
    }
    for (i, reason) in dropped {
        picks.remove(&i);
        why.insert(i, reason);
    }
    let mut steps = vec![];
    for (i, (path, v)) in offers.iter().enumerate() {
        if covered.contains(&i) {
            continue;
        }
        let t = &v["transaction"];
        let (amount, cur) = (decimal(&t["amount"]).unwrap_or_default(), text(&t["currencyCode"]));
        // The bank's sign: money leaving is positive there.
        let line = format!("{} {} {}", text(&t["date"]), text(&t["merchant"]), money(-amount, Some(&cur)));
        let Some((s, c)) = picks.get(&i) else {
            left.push(format!("{line}: {}", why.remove(&i).unwrap_or_default()));
            continue;
        };
        let id = c["sourceId"].clone();
        let transfer = c["type"] == "transfer";
        let shown = if transfer {
            check(path.clone(), "/transaction/match/type", json!("transfer"), format!("the match of {}", text(&t["merchant"])))
        } else {
            check(path.clone(), "/transaction/match/sourceId", id.clone(), format!("the match of {}", text(&t["merchant"])))
        };
        let mut guards = vec![
            check(path.clone(), "/transaction/match", Value::Null, format!("the match of {}", text(&t["merchant"]))),
            check(path.clone(), "/transaction/amount", t["amount"].clone(), format!("the amount of {}", text(&t["merchant"]))),
        ];
        if transfer && let Some(&j) = by_id.get(&text(&id)) {
            guards.push(check(
                offers[j].0.clone(),
                "/transaction/match",
                Value::Null,
                format!("the match of {}", text(&offers[j].1["transaction"]["merchant"])),
            ));
        }
        steps.push(Step {
            title: format!(
                "Match {} {} to {} ({}), {s} of 100",
                text(&t["date"]),
                text(&t["merchant"]),
                text(&c["label"]),
                text(&c["date"])
            ),
            amount: Some(amount.abs()),
            currency: Some(cur),
            method: "POST".into(),
            path: if transfer { format!("{}/transfer", path.trim_end_matches("/match")) } else { path.clone() },
            body: if transfer { json!({ "counterpartSourceId": id }) } else { json!({ "type": c["type"], "sourceId": id }) },
            guards,
            expect: vec![shown.clone()],
            probe: Probe::Shows { check: shown },
            after: Some(vec![]),
            ..Default::default()
        });
    }
    (steps, left)
}

/// How sure a bank match must be unless --confidence says otherwise.
pub const CONFIDENCE: u32 = 90;

/// Invoices, credits and bank matches as one plan.
pub fn month_end(api: &Api, p: Period, confidence: u32) -> Res<Planned> {
    let (a, b, c) = std::thread::scope(|s| {
        let a = s.spawn(|| invoices(api, None, p, "detailed", true));
        let b = s.spawn(|| credits(api, None));
        let c = reconcile(api, p, confidence);
        (a.join().expect("no panic"), b.join().expect("no panic"), c)
    });
    Ok(join(join(a?, b?), c?))
}

/// Joins plans into one; the second's step numbers move up.
pub fn join(a: Planned, b: Planned) -> Planned {
    let (mut steps, mut left) = a;
    let n = steps.len();
    steps.extend(b.0.into_iter().map(|mut s| {
        s.after = Some(s.after.map_or_else(|| (0..n).collect(), |v| v.into_iter().map(|i| i + n).collect()));
        s
    }));
    left.extend(b.1);
    (steps, left)
}

// ---- audit ----------------------------------------------------------------------------------

/// What is owed, late, drafted and unbilled: one row a currency.
pub fn status(api: &Api, today: Date) -> Res<Vec<Value>> {
    let unbilled = format!("/api/dashboard/unbilled-time?year={}", today.year());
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
        .map(|c| format!("{clients}&kpiCurrency={}", crate::api::encode(&c)))
        .collect();
    let rest = api.get_many(&others.iter().map(String::as_str).collect::<Vec<_>>())?;
    let time = got.remove(&unbilled).unwrap_or_default();
    let hours: Vec<&Value> = time["unbilledTime"]["byCurrency"].as_array().into_iter().flatten().collect();
    let rows = std::iter::once(&first)
        .chain(others.iter().filter_map(|p| rest.get(p)))
        .map(|v| {
            let k = &v["data"]["kpis"];
            let t = hours.iter().find(|h| h["currency"] == k["currency"]);
            json!({ "currency": k["currency"], "outstanding": k["outstanding"], "overdue": k["overdue"], "draft": k["draft"],
            "unbilledTime": t.map_or(json!(0), |t| t["amount"].clone()) })
        })
        .collect();
    Ok(rows)
}

/// The unpaid invoices whose due date has passed, with that date.
/// As in BosBooks, one without a due date is due the day it was made.
fn overdue(owed: &[Value], today: Date) -> Vec<(Date, &Value)> {
    let day = |v: &Value| v.as_str().and_then(|s| s.get(..10)).and_then(|s| s.parse::<Date>().ok());
    owed.iter().filter_map(|i| Some((day(&i["dueDate"]).or_else(|| day(&i["createDate"]))?, i))).filter(|(due, _)| *due < today).collect()
}

/// What needs attention. It only reads, with GET alone, so a read-only token can run it.
pub fn audit(api: &Api, today: Date) -> Res<Vec<Value>> {
    let year = today.year().to_string();
    let unbilled = format!("/api/dashboard/unbilled-time?year={year}");
    let single = api.get_many(&["/api/expenses/duplicates", "/api/reports/trial-balance", &unbilled])?;
    let lists = std::thread::scope(|s| {
        let a = s.spawn(|| {
            // Archived ones are still owed: BosBooks counts them in its totals and leaves them out here.
            let mut all = lean_rows(api, "/api/invoices/list", OWED)?;
            all.extend(lean_rows(api, "/api/invoices/list", &[OWED, &[("view", "archived")]].concat())?);
            Ok(all)
        });
        let b = s.spawn(|| lean_rows(api, "/api/resources/creditNotes", &[]));
        let c = s.spawn(|| -> Res<Vec<Value>> {
            let mut out = vec![];
            for c in lean_rows(api, "/api/resources/bankConnections", &[])? {
                out.extend(lean_rows(api, "/api/banking/transactions/list", &[("connection", &id_of(&c))])?);
            }
            Ok(out)
        });
        [a.join(), b.join(), c.join()].map(|r| r.expect("a reading thread doesn't panic"))
    });
    let [owed, notes, bank] = lists;
    let (owed, notes, bank) = (owed?, notes?, bank?);
    let mut out = vec![];
    let mut add = |check: &str, items: Vec<Value>, sums: BTreeMap<String, Decimal>, next: &str| {
        if !items.is_empty() {
            let totals: Map<String, Value> = sums.into_iter().map(|(c, d)| (c, json!(d))).collect();
            out.push(json!({ "check": check, "count": items.len(), "totals": totals, "items": items, "next": next }));
        }
    };
    let sums = |rows: &[&Value], field: &str| {
        let mut m: BTreeMap<String, Decimal> = BTreeMap::new();
        for r in rows {
            *m.entry(text(&r["currencyCode"])).or_default() += decimal(&r[field]).unwrap_or_default().abs();
        }
        m
    };

    let balance = &single["/api/reports/trial-balance"];
    let card = |name: &str| {
        balance["summaryCards"].as_array().into_iter().flatten().find(|c| c["label"] == name).and_then(|c| decimal(&c["value"]))
    };
    if let (Some(d), Some(c)) = (card("Total Debits"), card("Total Credits"))
        && d != c
    {
        add("books out of balance", vec![json!({ "debits": d, "credits": c })], BTreeMap::new(), "bosbooks report trial-balance");
    }
    let late = overdue(&owed, today);
    let items = late.iter().map(|(due, i)| json!({
        "invoice": i["invoiceNumber"], "client": i["clientName"], "due": due.to_string(), "outstanding": i["outstanding"], "currency": i["currencyCode"],
        "note": (i["visibilityState"] == json!(2)).then_some("archived"),
        "daysLate": today.since(*due).ok().map(|s| s.get_days()),
    })).collect();
    let late: Vec<&Value> = late.into_iter().map(|(_, i)| i).collect();
    add("overdue invoices", items, sums(&late, "outstanding"), "bosbooks do send_reminder invoices <number>");

    let open: Vec<&Value> = notes
        .iter()
        .filter(|c| {
            c["visibilityState"] != json!(1)
                && decimal(&c["remainingAmount"]).is_some_and(|d| d > Decimal::ZERO)
                && owed.iter().any(|i| {
                    i["visibilityState"] != json!(2) && i["clientSourceId"] == c["clientSourceId"] && i["currencyCode"] == c["currencyCode"]
                })
        })
        .collect();
    let items = open.iter().map(|c| json!({ "credit": c["creditNumber"], "clientId": c["clientSourceId"], "unused": c["remainingAmount"], "currency": c["currencyCode"] })).collect();
    add("credits not applied to open invoices", items, sums(&open, "remainingAmount"), "bosbooks credits apply --all");

    let loose: Vec<&Value> = bank.iter().filter(|t| t["status"] == "unmatched").collect();
    let items = loose.iter().map(|t| json!({ "date": t["date"], "what": t["merchant"], "amount": decimal(&t["amount"]).map(|d| -d), "currency": t["currencyCode"] })).collect();
    add("bank lines without a record", items, sums(&loose, "amount"), "bosbooks reconcile --month <period>");

    let mut dup = single["/api/expenses/duplicates"]["data"].as_array().cloned().unwrap_or_default();
    // BosBooks's own codes for a pair: nothing a reader can use.
    dup.iter_mut().filter_map(Value::as_object_mut).for_each(|o| o.retain(|k, _| k != "key" && k != "signature"));
    add("expenses entered twice", dup, BTreeMap::new(), "bosbooks call expenses.duplicates");

    let time = &single[&unbilled]["unbilledTime"];
    let clients: Vec<Value> = time["byClient"].as_array().into_iter().flatten().map(|c| json!({
        "client": c["clientName"], "hours": decimal(&c["seconds"]).map(|s| (s / Decimal::from(3600)).round_dp(2)), "amount": c["amount"], "currency": c["currency"],
    })).collect();
    let mut m: BTreeMap<String, Decimal> = BTreeMap::new();
    for c in &clients {
        *m.entry(text(&c["currency"])).or_default() += decimal(&c["amount"]).unwrap_or_default();
    }
    add(&format!("time not invoiced ({year})"), clients, m, "bosbooks invoice prepare --all --month last");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invoice_without_a_due_date_is_due_the_day_it_was_made() {
        let inv = |n: u8, made: &str, due: Value| json!({"id": n, "createDate": made, "dueDate": due});
        let owed = [
            inv(1, "2026-01-01", json!("2026-02-10")),
            inv(2, "2026-01-01", Value::Null),
            inv(3, "2026-02-01", Value::Null),
            inv(4, "2026-01-01", json!("2026-02-01")),
            inv(5, "2026-01-01", json!("2026-01-31")),
            inv(6, "2026-01-01", json!("")),
        ];
        let late: Vec<(String, i64)> =
            overdue(&owed, "2026-02-01".parse().unwrap()).iter().map(|(d, i)| (d.to_string(), i["id"].as_i64().unwrap())).collect();
        assert_eq!(late, [("2026-01-01".into(), 2), ("2026-01-31".into(), 5), ("2026-01-01".into(), 6)]);
    }

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn credits_go_oldest_first_and_never_over() {
        let note = |id: &str, client: &str, left: &str, cur: &str| json!({"id": 1, "sourceId": id, "creditNumber": id, "clientSourceId": client, "remainingAmount": left, "currencyCode": cur, "date": "2026-01-01"});
        let inv = |id: &str, client: &str, due: &str, cur: &str| json!({"id": 1, "sourceId": id, "invoiceNumber": id, "clientSourceId": client, "clientName": "C", "outstanding": due, "currencyCode": cur});
        let (steps, left) = spread(
            &[note("c1", "1", "150.10", "USD"), note("c2", "1", "100", "USD"), note("c3", "1", "9", "EUR"), note("c4", "2", "5", "USD")],
            &[inv("i1", "1", "100.05", "USD"), inv("i2", "1", "120.00", "USD"), inv("i3", "2", "7.00", "USD")],
        );
        let got: Vec<(String, String)> = steps.iter().map(|s| (s.title.clone(), s.amount.unwrap().to_string())).collect();
        assert_eq!(
            got,
            [
                ("Apply credit c1 to invoice i1 (C)".into(), "100.05".into()),
                ("Apply credit c1 to invoice i2 (C)".into(), "50.05".to_string()),
                ("Apply credit c2 to invoice i2 (C)".into(), "69.95".into()),
                ("Apply credit c4 to invoice i3 (C)".into(), "5".into()),
            ]
        );
        assert_eq!(left.len(), 2, "what stays of c2, and the euro credit: {left:?}");
        assert_eq!(steps[2].guards[1].is, json!("69.95"), "a later step expects what the earlier ones leave");
        assert_eq!(steps[1].after, Some(vec![0]));
        assert_eq!(steps[3].after, Some(vec![]), "another client's needn't wait");
        let ends: Vec<_> = steps.iter().flat_map(|s| &s.expect).filter(|c| c.path.ends_with("invoices/i2")).collect();
        assert_eq!((ends.len(), &ends[0].is), (1, &json!("0.00")));
    }

    fn line(id: &str, date: &str, said: &str, cands: &[(&str, &str, &str)]) -> (String, Value) {
        let c: Vec<Value> =
            cands.iter().map(|(id, date, label)| json!({"type": "payment", "sourceId": id, "date": date, "label": label})).collect();
        (
            format!("/t/{id}/match"),
            json!({"transaction": {"sourceId": id, "date": date, "merchant": said, "description": said, "amount": "-10.00", "currencyCode": "USD", "match": null}, "candidates": c}),
        )
    }

    #[test]
    fn only_clear_matches() {
        let near = line("a", "2026-09-17", "CRUMB CO BAKERY ACH", &[("8", "2026-09-17", "Payment — Crumb & Co. Bakery, Invoice #8")]);
        let (steps, left) = pair(std::slice::from_ref(&near), 95);
        assert_eq!((steps.len(), left.len()), (1, 0));
        assert_eq!(steps[0].body, json!({"type": "payment", "sourceId": "8"}));

        let twins = line("b", "2026-09-17", "CRUMB", &[("8", "2026-09-17", "Payment — Crumb"), ("9", "2026-09-16", "Payment — Crumb")]);
        assert_eq!(pair(&[twins], 50).0.len(), 0, "two records fit");
        let other = line("c", "2026-09-18", "CRUMB", &[("8", "2026-09-17", "Payment — Crumb & Co. Bakery, Invoice #8")]);
        assert_eq!(pair(&[near, other], 50).0.len(), 0, "two lines want one record");
        let unnamed = line("d", "2026-09-17", "DEPOSIT 123", &[("8", "2026-09-17", "Payment — Crumb")]);
        assert_eq!(pair(std::slice::from_ref(&unnamed), 95).0.len(), 0);
        assert_eq!(pair(&[unnamed], 80).0.len(), 1);
        let old = line("e", "2026-09-17", "CRUMB", &[("8", "2026-07-17", "Payment — Crumb")]);
        assert_eq!(pair(&[old], 80).0.len(), 0);
    }

    #[test]
    fn transfers_match_once_and_check_type() {
        let tx = |id: &str, said: &str, amount: &str, cands: Vec<Value>| {
            (
                format!("/t/{id}/match"),
                json!({"transaction": {"sourceId": id, "date": "2026-09-17", "merchant": said, "description": said, "amount": amount, "currencyCode": "USD", "match": null}, "candidates": cands}),
            )
        };
        let t1 = tx(
            "t1",
            "SAVINGS",
            "500.00",
            vec![json!({"type": "transfer", "sourceId": "t2", "date": "2026-09-17", "label": "Transfer to Savings"})],
        );
        let t2 = tx(
            "t2",
            "CHECKING",
            "-500.00",
            vec![json!({"type": "transfer", "sourceId": "t1", "date": "2026-09-17", "label": "Transfer from Checking"})],
        );
        let (steps, left) = pair(&[t1.clone(), t2], 90);
        assert_eq!((steps.len(), left.len()), (1, 0), "both sides are matched by one request");
        assert_eq!(steps[0].path, "/t/t1/transfer");
        assert_eq!(steps[0].body, json!({"counterpartSourceId": "t2"}));
        assert_eq!((steps[0].expect[0].at.as_str(), &steps[0].expect[0].is), ("/transaction/match/type", &json!("transfer")));
        assert!(
            matches!(&steps[0].probe, Probe::Shows { check } if check.at == "/transaction/match/type" && check.is == json!("transfer"))
        );

        // If the other side has a rival match, don't silently mark it via this side.
        let t4_contested = tx(
            "t2",
            "CHECKING",
            "-500.00",
            vec![
                json!({"type": "transfer", "sourceId": "t1", "date": "2026-09-17", "label": "Transfer from Checking"}),
                json!({"type": "payment", "sourceId": "p9", "date": "2026-09-17", "label": "Payment — Checking"}),
            ],
        );
        let (steps, left) = pair(&[t1.clone(), t4_contested], 90);
        assert_eq!((steps.len(), left.len()), (0, 2));

        // If the counterpart is outside the period, one side still plans and checks type.
        let (steps, left) = pair(&[t1], 90);
        assert_eq!((steps.len(), left.len()), (1, 0));
        assert_eq!((steps[0].expect[0].at.as_str(), &steps[0].expect[0].is), ("/transaction/match/type", &json!("transfer")));
    }

    #[test]
    fn stated_amounts() {
        assert_eq!(amount_in(&json!({"amount": "12.50"})), Some(d("12.50")));
        assert_eq!(amount_in(&json!({"lines": [{"qty": 2, "unitCost": "10.25"}, {"unitCost": 5}]})), Some(d("25.50")));
        assert_eq!(amount_in(&json!({"payments": [{"amount": 5}, {"amount": "-7"}]})), Some(d("12")), "a list can't hide a large total");
        assert_eq!(amount_in(&json!({"lines": [{"name": "no price"}]})), None);
        assert_eq!(amount_in(&json!({"notes": "x"})), None);
    }

    #[test]
    fn money_limits_cannot_be_bypassed() {
        assert_eq!(amount_in(&json!({"amount": 1, "lines": [{"name": "x", "qty": 10, "unitCost": 500}]})), Some(d("5000")));
        assert_eq!(amount_in(&json!({"amount": 1, "lines": [{"name": "no price"}]})), None);
        assert_eq!(
            amount_in(&json!({"lines": [{"accountSourceId": "1", "debit": 5000}, {"accountSourceId": "2", "credit": 5000}]})),
            Some(d("5000"))
        );
        assert_eq!(amount_in(&json!({"lines": []})), None);
        assert_eq!(amount_in(&json!({"lines": [{"qty": 2, "unitCost": {"amount": "500"}}]})), Some(d("1000")));
        assert_eq!(amount_in(&json!({"totalDebit": 5000, "totalCredit": 5000})), Some(d("5000")));

        let api = Api::new("http://127.0.0.1:1", None, None).unwrap();
        let mut names = Names::new(&api);
        let je = names
            .update(
                "manualJournalEntries",
                "@je",
                vec![("lines".into(), json!([{"accountSourceId": "1", "debit": 5000}, {"accountSourceId": "2", "credit": 5000}]))],
            )
            .unwrap();
        assert!(je.money && je.amount == Some(d("5000")));
        let unpriced = names.update("invoices", "@inv", vec![("lines".into(), json!([{"name": "x"}]))]).unwrap();
        assert!(unpriced.money && unpriced.amount.is_none());
        let note_only = names.update("invoices", "@inv", vec![("notes".into(), json!("Thanks"))]).unwrap();
        assert!(!note_only.money);

        assert!(names.action("restore", "invoices", "@inv", vec![]).unwrap().money);
        assert!(!names.action("restore", "clients", "@c", vec![]).unwrap().money);

        for (ep, args) in [
            ("invoices.retryAutoPay", vec![("sourceId".into(), json!("1"))]),
            ("expenses.delete", vec![("sourceId".into(), json!("1"))]),
            (
                "expenses.mileage.create",
                vec![("date".into(), json!("2026-01-01")), ("distance".into(), json!(100)), ("rateId".into(), json!("irs"))],
            ),
            ("expenses.drafts.save", vec![("sourceId".into(), json!("1"))]),
            ("expenses.markAsBillPayment", vec![("sourceIds".into(), json!(["1"])), ("billSourceId".into(), json!("2"))]),
            ("taxPayments.delete", vec![("sourceId".into(), json!("1"))]),
        ] {
            let e = crate::catalog::endpoint(ep).unwrap();
            assert!(names.call(e, args).unwrap().money, "{ep} must count as moving money");
        }
        let preview = crate::catalog::endpoint("expenses.mileage.preview").unwrap();
        assert!(
            !names
                .call(
                    preview,
                    vec![("date".into(), json!("2026-01-01")), ("distance".into(), json!(100)), ("rateId".into(), json!("irs"))],
                )
                .unwrap()
                .money
        );
    }

    #[test]
    fn batch_order() {
        let step = |label: Option<&str>, probe: Probe, body: Value, path: &str| Step {
            label: label.map(str::to_string),
            probe,
            body,
            path: path.into(),
            ..Default::default()
        };
        let make = |r: &str| Probe::Created { resource: r.into() };
        let mut s = vec![
            step(Some("c"), make("clients"), json!({}), "/x"),
            step(Some("i1"), make("invoices"), json!({"clientSourceId": "@c"}), "/x"),
            step(Some("i2"), make("invoices"), json!({"clientSourceId": "@c"}), "/x"),
            step(None, Probe::Replay, json!({}), "/x/@i1/actions/mark_sent"),
            step(None, make("payments"), json!({"invoiceSourceId": "@i1"}), "/x"),
            step(None, make("expenses"), json!({"clientSourceId": "@c"}), "/x"),
            step(None, Probe::Nothing, json!({}), "/x/7/actions/y"),
            step(None, make("items"), json!({}), "/x"),
        ];
        order(&mut s);
        let after: Vec<Vec<usize>> = s.into_iter().map(|s| s.after.unwrap()).collect();
        assert_eq!(after[1], [0]);
        assert_eq!(after[2], [0, 1], "invoice numbers follow the file");
        assert_eq!(after[3], [1]);
        assert_eq!(after[4], [1, 3], "a payment waits until its invoice is sent");
        assert_eq!(after[5], [0]);
        assert_eq!(after[6], [0, 1, 2, 3, 4, 5], "a change to a record by id waits for all");
        assert_eq!(after[7], [6]);
    }
}

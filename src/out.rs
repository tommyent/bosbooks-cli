//! Printing: a table for a person, compact JSON for a program, chosen by where the output goes.

use crate::fail::{Fail, Res};
use crate::plan::{Entry, Plan, decimal, text};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Format {
    Table,
    Json,
    Jsonl,
    Csv,
    /// Only the records' ids, one a line.
    Ids,
}

pub struct Out {
    pub format: Format,
    pub fields: Vec<String>,
    /// Everything the server sent, `rawJson` included.
    pub full: bool,
}

/// The columns worth showing of each record type; `--full` shows the rest.
fn columns(resource: &str) -> &'static [&'static str] {
    match resource {
        "invoices" => &[
            "sourceId",
            "invoiceNumber",
            "clientName",
            "organization",
            "createDate",
            "dueDate",
            "displayStatus",
            "currencyCode",
            "amount",
            "outstanding",
        ],
        "estimates" => {
            &["sourceId", "estimateNumber", "clientName", "organization", "createDate", "displayStatus", "currencyCode", "amount"]
        }
        "clients" => &["sourceId", "organization", "firstName", "lastName", "email", "currencyCode"],
        "payments" => &["sourceId", "invoiceSourceId", "clientSourceId", "date", "type", "currencyCode", "amount"],
        "expenses" => &["sourceId", "date", "vendor", "categoryName", "currencyCode", "amount", "billable", "invoiceSourceId"],
        "creditNotes" => &["sourceId", "creditNumber", "clientSourceId", "date", "currencyCode", "amount", "remainingAmount"],
        "timeEntries" => &["sourceId", "startedAt", "clientName", "projectName", "note", "duration", "billable", "billed"],
        "projects" => &["sourceId", "title", "clientSourceId", "projectType", "active", "complete"],
        "bankTransactions" => &["sourceId", "date", "description", "currencyCode", "amount", "status"],
        "bills" => &["sourceId", "billNumber", "vendorSourceId", "issueDate", "dueDate", "status", "currencyCode", "amount", "outstanding"],
        _ => &[],
    }
}

pub fn tty() -> bool {
    std::io::stdout().is_terminal()
}

/// Text a server or a client typed can't move the cursor or rewrite what is on screen.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c) { ' ' } else { c })
        .collect()
}

/// `1234567.5` as `1,234,567.50`, for people.
pub fn money(d: Decimal, currency: Option<&str>) -> String {
    let places = match currency.unwrap_or("") {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "XAF" | "XOF" | "PYG" | "UGX" => 0,
        "KWD" | "BHD" | "OMR" | "JOD" | "TND" | "IQD" | "LYD" => 3,
        _ => 2,
    };
    let s = format!("{:.*}", places.max(d.normalize().scale() as usize), d.abs());
    let (whole, part) = s.split_once('.').map_or((s.as_str(), None), |(w, p)| (w, Some(p)));
    let mut out = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!(
        "{}{out}{}{}",
        if d.is_sign_negative() && !d.is_zero() { "-" } else { "" },
        part.map(|p| format!(".{p}")).unwrap_or_default(),
        currency.map(|c| format!(" {c}")).unwrap_or_default()
    )
}

/// The records in an answer, wherever the endpoint put them.
fn rows(v: &Value) -> Option<Vec<Value>> {
    ["/data/rows", "/data", "/rows", "/clients", ""].iter().find_map(|p| v.pointer(p)?.as_array()).cloned()
}

pub fn line(s: &str) -> Res<()> {
    // `| head` closing the pipe is a normal end.
    match writeln!(std::io::stdout(), "{s}") {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        r => Ok(r?),
    }
}

pub fn grid(head: &[&str], body: &[Vec<String>], right: &[bool]) -> String {
    let width = |s: &str| s.chars().count();
    let mut w: Vec<usize> = head.iter().map(|h| width(h)).collect();
    for r in body {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(width(c));
        }
    }
    let render = |cells: Vec<&str>| {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let pad = " ".repeat(w[i] - width(c));
                if right.get(i) == Some(&true) { format!("{pad}{c}") } else { format!("{c}{pad}") }
            })
            .collect();
        parts.join("  ").trim_end().to_string()
    };
    let mut out = vec![];
    if head.iter().any(|h| !h.is_empty()) {
        out.push(render(head.to_vec()));
        out.push(w.iter().map(|n| "─".repeat(*n)).collect::<Vec<_>>().join("  "));
    }
    out.extend(body.iter().map(|r| render(r.iter().map(String::as_str).collect())));
    out.join("\n")
}

impl Out {
    /// Prints an answer. `resource` picks the columns.
    pub fn show(&self, v: &Value, resource: &str) -> Res<()> {
        if let (Format::Table | Format::Csv, Some(cols), Some(rs)) = (self.format, v["columns"].as_array(), v["rows"].as_array())
            && rs.iter().all(|r| r["cells"].is_array())
        {
            return self.report(v, cols, rs);
        }
        // A report is one thing with rows inside, not a list of records.
        let list = if v["columns"].is_array() { None } else { rows(v) };
        let picked: Vec<Value> = match &list {
            Some(l) => l.iter().map(|r| self.pick(r, resource, true)).collect(),
            None => vec![self.pick(v.get("data").filter(|d| d.is_object()).unwrap_or(v), resource, false)],
        };
        match self.format {
            Format::Json if self.full && self.fields.is_empty() => line(&v.to_string()),
            Format::Json => line(&match (&list, v.pointer("/data/total").or(v.get("total"))) {
                (Some(_), Some(total)) if total.as_u64() != Some(picked.len() as u64) => {
                    json!({ "rows": picked, "total": total }).to_string()
                }
                (Some(_), _) => json!(picked).to_string(),
                _ => picked[0].to_string(),
            }),
            Format::Jsonl => picked.iter().try_for_each(|r| line(&r.to_string())),
            Format::Ids => {
                let from = list.unwrap_or_else(|| vec![v.get("data").unwrap_or(v).clone()]);
                from.iter().filter_map(|r| r["sourceId"].as_str().or(r["id"].as_str())).try_for_each(|s| line(&clean(s)))
            }
            Format::Table if list.is_none() => {
                let empty = Map::new();
                let o = picked[0].as_object().unwrap_or(&empty);
                let body: Vec<Vec<String>> = o.iter().filter(|(_, x)| !x.is_null()).map(|(k, x)| vec![k.clone(), cell(x)]).collect();
                line(&grid(&["", ""], &body, &[]))
            }
            Format::Table | Format::Csv => {
                let mut head: Vec<&str> = vec![];
                for r in &picked {
                    for k in r.as_object().into_iter().flat_map(Map::keys) {
                        if !head.contains(&k.as_str()) {
                            head.push(k);
                        }
                    }
                }
                if self.format == Format::Csv {
                    line(&csv(head.iter().map(|h| h.to_string())))?;
                    return picked
                        .iter()
                        .try_for_each(|r| line(&csv(head.iter().map(|h| if r[*h].is_null() { String::new() } else { text(&r[*h]) }))));
                }
                if picked.is_empty() {
                    return line("Nothing found.");
                }
                let body: Vec<Vec<String>> = picked.iter().map(|r| head.iter().map(|h| cell(&r[*h])).collect()).collect();
                let right: Vec<bool> = head.iter().map(|h| ["amount", "outstanding", "remainingAmount", "duration"].contains(h)).collect();
                line(&grid(&head, &body, &right))?;
                match v.pointer("/data/total").and_then(Value::as_u64) {
                    Some(n) if n > picked.len() as u64 => line(&format!("\n{} of {n}. Add --all for the rest.", picked.len())),
                    _ => Ok(()),
                }
            }
        }
    }

    fn report(&self, v: &Value, cols: &[Value], rs: &[Value]) -> Res<()> {
        let head: Vec<String> = cols.iter().map(|c| clean(c["label"].as_str().unwrap_or(""))).collect();
        let body: Vec<Vec<String>> = rs
            .iter()
            .map(|r| {
                let mut row = vec![clean(r["label"].as_str().unwrap_or(""))];
                row.extend(r["cells"].as_array().into_iter().flatten().map(|c| if c.is_null() { String::new() } else { clean(&text(c)) }));
                row.resize(head.len(), String::new());
                row
            })
            .collect();
        if self.format == Format::Csv {
            line(&csv(head.into_iter()))?;
            return body.into_iter().try_for_each(|r| line(&csv(r.into_iter())));
        }
        line(&format!("{}\n{}\n", clean(&text(&v["title"])), clean(&text(&v["subtitle"]))))?;
        let right: Vec<bool> = (0..head.len()).map(|i| i > 0).collect();
        line(&grid(&head.iter().map(String::as_str).collect::<Vec<_>>(), &body, &right))
    }

    fn pick(&self, r: &Value, resource: &str, in_list: bool) -> Value {
        let Value::Object(o) = r else { return r.clone() };
        if !self.fields.is_empty() {
            return Value::Object(
                self.fields
                    .iter()
                    .map(|f| (f.clone(), r.pointer(&format!("/{}", f.replace('.', "/"))).cloned().unwrap_or(Value::Null)))
                    .collect(),
            );
        }
        if self.full {
            return r.clone();
        }
        let cols = columns(resource);
        if in_list && !cols.is_empty() {
            return Value::Object(cols.iter().filter_map(|c| Some((c.to_string(), o.get(*c)?.clone()))).collect());
        }
        Value::Object(
            o.iter()
                .filter(|(k, x)| *k != "rawJson" && !k.ends_with("Json") && !x.is_null() && !(in_list && (x.is_object() || x.is_array())))
                .map(|(k, x)| (k.clone(), x.clone()))
                .collect(),
        )
    }

    /// A plan, as a person reviews it.
    pub fn plan(&self, p: &Plan) -> Res<()> {
        let state = p.state()?;
        if self.format != Format::Table {
            let mut v = serde_json::to_value(p).expect("plain data");
            v["code"] = json!(p.code());
            v["state"] = json!(state);
            if !self.full {
                // What a reviewer needs; `--full` adds the requests and checks.
                v["steps"] = p
                    .steps
                    .iter()
                    .map(|s| {
                        let mut o = Map::new();
                        o.insert("title".into(), json!(s.title));
                        if let Some(a) = s.amount {
                            o.insert("amount".into(), json!(a));
                        }
                        if let Some(c) = &s.currency {
                            o.insert("currency".into(), json!(c));
                        }
                        Value::Object(o)
                    })
                    .collect();
            }
            v["changes"] = json!(effects(p));
            v["next"] = match state {
                "done" | "empty" => Value::Null,
                "ready" => json!(format!("bosbooks plan apply {} --approve {}", p.id, p.code())),
                _ => json!(format!("bosbooks plan apply {}", p.id)),
            };
            return line(&v.to_string());
        }
        // An empty plan isn't saved, so it has no id to give.
        line(&if p.steps.is_empty() {
            format!("{}\n", clean(&p.title))
        } else {
            format!("{}   (plan {}, {state})\n", clean(&p.title), p.id)
        })?;
        let journal = p.journal()?;
        let done: Vec<usize> = journal.iter().filter_map(|e| if let Entry::Done { step, .. } = e { Some(*step) } else { None }).collect();
        let body: Vec<Vec<String>> = p
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                vec![
                    if done.contains(&i) { "✓".into() } else { (i + 1).to_string() },
                    clean(&s.title),
                    s.amount.map_or(String::new(), |a| money(a, s.currency.as_deref())),
                ]
            })
            .collect();
        line(&if body.is_empty() { "Nothing to do.".into() } else { grid(&["", "", ""], &body, &[true, false, true]) })?;
        let fx = effects(p);
        if !fx.is_empty() {
            line("\nWhat changes:")?;
            for (k, d) in fx {
                let (what, cur) = k.split_once(' ').unwrap_or((&k, ""));
                line(&format!("  {what} {}{}", if d.is_sign_negative() { "" } else { "+" }, money(d, Some(cur))))?;
            }
        }
        if !p.left_out.is_empty() {
            line("\nLeft for you:")?;
            p.left_out.iter().try_for_each(|n| line(&format!("  • {}", clean(n))))?;
        }
        match state {
            _ if p.steps.is_empty() => Ok(()),
            "done" => line("\nApplied."),
            "ready" => line(&format!("\nNothing has been changed. To apply it: bosbooks plan apply {} --approve {}", p.id, p.code())),
            _ => line(&format!("\nStarted, not finished. To finish it: bosbooks plan apply {}", p.id)),
        }
    }
}

pub fn effects(p: &Plan) -> BTreeMap<String, Decimal> {
    let mut out: BTreeMap<String, Decimal> = BTreeMap::new();
    for s in &p.steps {
        for (k, d) in &s.effect {
            *out.entry(k.clone()).or_default() += *d;
        }
    }
    out
}

fn cell(v: &Value) -> String {
    let s = clean(&match v {
        Value::Null => String::new(),
        Value::Array(a) => format!("{} items", a.len()),
        Value::Object(_) => "…".into(),
        _ => text(v),
    });
    if s.chars().count() > 48 { format!("{}…", s.chars().take(47).collect::<String>()) } else { s }
}

/// A spreadsheet runs a cell that starts with one of these, so such text gets a quote in front.
fn csv(cells: impl Iterator<Item = String>) -> String {
    cells
        .map(|c| {
            let c = if c.starts_with(['=', '+', '-', '@', '\t', '\r']) && decimal(&json!(c)).is_none() { format!("'{c}") } else { c };
            if c.contains([',', '"', '\n', '\r']) { format!("\"{}\"", c.replace('"', "\"\"")) } else { c }
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub fn error(f: &Fail, json: bool) {
    if json {
        eprintln!("{}", f.json());
    } else {
        eprintln!("✗ {}", clean(&f.message));
        if let Some(h) = &f.hint {
            eprintln!("  {}", clean(h));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_for_people() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(money(d("1234567.5"), Some("USD")), "1,234,567.50 USD");
        assert_eq!(money(d("-200"), Some("JPY")), "-200 JPY");
        assert_eq!(money(d("1.005"), Some("KWD")), "1.005 KWD");
        assert_eq!(money(d("0"), None), "0.00");
        assert_eq!(money(d("1000"), Some("USD")), "1,000.00 USD");
    }

    #[test]
    fn csv_is_safe_in_a_spreadsheet() {
        let row = |a: &[&str]| csv(a.iter().map(|s| s.to_string()));
        assert_eq!(row(&["=HYPERLINK(1)", "-12.50", "a,b", "say \"hi\""]), "'=HYPERLINK(1),-12.50,\"a,b\",\"say \"\"hi\"\"\"");
    }

    #[test]
    fn text_cannot_drive_the_terminal() {
        assert_eq!(clean("a\u{1b}[2Jb\u{202e}c"), "a [2Jb c");
    }
}

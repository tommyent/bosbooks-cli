//! Reading the books: names and numbers in place of ids, whole lists, and periods.

use crate::api::{Api, encode};
use crate::catalog::closest;
use crate::fail::{Exit, Fail, Res};
use crate::plan::text;
use jiff::ToSpan;
use jiff::civil::Date;
use serde_json::Value;
use std::collections::HashSet;

/// Every row of a list that comes in pages, whichever of the API's two shapes it has. A list that
/// changed between two pages is refused: a row missing or twice would make a wrong plan.
pub fn all_rows(api: &Api, path: &str, query: &[(&str, &str)]) -> Res<Vec<Value>> {
    read_rows(api, path, query, |_| {})
}

/// The same without what is nested in a row (an invoice's lines and its raw copy, most of its
/// size), which would be over 100 MB for a few thousand invoices.
pub fn lean_rows(api: &Api, path: &str, query: &[(&str, &str)]) -> Res<Vec<Value>> {
    read_rows(api, path, query, |r| {
        if let Value::Object(o) = r {
            *o = std::mem::take(o).into_iter().filter(|(_, v)| !v.is_object() && !v.is_array() && !v.is_null()).collect();
        }
    })
}

fn read_rows(api: &Api, path: &str, query: &[(&str, &str)], trim: fn(&mut Value)) -> Res<Vec<Value>> {
    const PAGE: usize = 200;
    let changed = || {
        Fail::new(Exit::Conflict, "list_changed", format!("{path} changed while it was read; nothing was sent"))
            .hint("Run the command again.")
    };
    let mut out: Vec<Value> = vec![];
    let mut total: Option<u64> = None;
    loop {
        let (limit, offset) = (PAGE.to_string(), out.len().to_string());
        let mut q = query.to_vec();
        q.extend([("limit", limit.as_str()), ("offset", offset.as_str())]);
        let mut v = api.get_q(path, &q)?;
        let slot = if v["data"].is_array() { "/data" } else { "/data/rows" };
        let Some(Value::Array(mut rows)) = v.pointer_mut(slot).map(Value::take) else {
            return Err(Fail::new(Exit::Server, "shape", format!("{path} didn't answer with a list")));
        };
        if let Some(t) = v["data"]["total"].as_u64() {
            if total.is_some_and(|prev| prev != t) {
                return Err(changed());
            }
            total = Some(t);
        }
        let n = rows.len();
        rows.iter_mut().for_each(trim);
        out.extend(rows);
        if n < PAGE {
            let mut seen = HashSet::new();
            let twice = out
                .iter()
                .map(|r| (r["sourceId"].as_str(), r["id"].as_i64()))
                .filter(|(s, id)| s.is_some() || id.is_some())
                .any(|k| !seen.insert(k));
            if twice || total.is_some_and(|t| t != out.len() as u64) {
                return Err(changed());
            }
            return Ok(out);
        }
    }
}

/// What a person calls a record of this type: the fields to match, best first.
fn names(r: &Value) -> Vec<String> {
    let mut out: Vec<String> =
        ["organization", "title", "name", "categoryName", "institutionName", "accountName", "email", "vendorName", "vendor"]
            .iter()
            .filter_map(|k| r[*k].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    let person = format!("{} {}", r["firstName"].as_str().unwrap_or(""), r["lastName"].as_str().unwrap_or(""));
    if !person.trim().is_empty() {
        out.push(person.trim().to_string());
    }
    out
}

fn number(resource: &str, r: &Value) -> Option<String> {
    let key = match resource {
        "invoices" => "invoiceNumber",
        "estimates" => "estimateNumber",
        "creditNotes" => "creditNumber",
        "bills" => "billNumber",
        _ => return None,
    };
    r[key].as_str().map(str::to_string)
}

pub fn label(resource: &str, r: &Value) -> String {
    number(resource, r).or_else(|| names(r).into_iter().next()).unwrap_or_else(|| text(&r["sourceId"]))
}

/// The one record `said` means, or a refusal that lists what it could be. It never guesses: a
/// typo gets a suggestion, not somebody else's invoice.
pub fn resolve(api: &Api, resource: &str, said: &str) -> Res<Value> {
    let by_id = |id: &str| -> Res<Option<Value>> {
        match api.get(&format!("/api/resources/{resource}/{}", encode(id))) {
            Ok(mut v) => Ok(Some(v["data"].take()).filter(|d| !d.is_null())),
            Err(f) if f.status == Some(404) => Ok(None),
            Err(f) => Err(f),
        }
    };
    let missing = |hint: String| Fail::new(Exit::NotFound, "not_found", format!("no {resource} record matches {said:?}")).hint(hint);
    if let Some(id) = said.strip_prefix("id:") {
        return by_id(id)?.ok_or_else(|| missing(format!("See them with: bosbooks list {resource}")));
    }
    if said.trim().is_empty() {
        return Err(Fail::usage(format!("which {resource} record? The name is empty")));
    }
    let rows = match resource {
        "clients" => {
            let mut v = api.get_q("/api/clients/pick", &[("q", said), ("limit", "50")])?;
            serde_json::from_value(v["data"].take()).unwrap_or_default()
        }
        _ => all_rows(api, &format!("/api/resources/{resource}"), &[("q", said)])?,
    };
    let mut hits = matches(resource, &rows, said);
    // An id is what lists print, so it works bare too, unless it is also another record's number.
    if !said.contains(' ')
        && let Some(r) = by_id(said)?
        && !hits.iter().any(|h| h["sourceId"] == r["sourceId"])
    {
        hits.push(r);
    }
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => {
            let all = all_rows(api, &format!("/api/resources/{resource}"), &[])?;
            let known: Vec<String> = all.iter().map(|r| label(resource, r)).collect();
            let near = closest(said, known.iter().map(String::as_str), 3);
            Err(missing(if near.is_empty() {
                format!("See them with: bosbooks list {resource}")
            } else {
                format!("Did you mean {}?", near.join(" or "))
            }))
        }
        n => {
            let list: Vec<String> = hits.iter().take(6).map(|r| format!("{} (id:{})", label(resource, r), text(&r["sourceId"]))).collect();
            Err(Fail::new(Exit::NotFound, "ambiguous", format!("{said:?} fits {n} {resource} records"))
                .hint(format!("Say which, by id: {}", list.join(", "))))
        }
    }
}

/// Exact names and numbers win; else every word must start a word of the name.
fn matches(resource: &str, rows: &[Value], said: &str) -> Vec<Value> {
    let low = said.trim().to_lowercase();
    let zeros = |s: &str| s.trim_start_matches('0').to_string();
    let exact: Vec<Value> = rows
        .iter()
        .filter(|r| {
            number(resource, r)
                .is_some_and(|n| n.to_lowercase() == low || (low.bytes().all(|b| b.is_ascii_digit()) && zeros(&n) == zeros(&low)))
                || names(r).iter().any(|n| n.to_lowercase() == low)
        })
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
    };
    let want = words(said);
    if want.is_empty() {
        return vec![];
    }
    rows.iter()
        .filter(|r| {
            names(r).iter().any(|n| {
                let have = words(n);
                want.iter().all(|w| have.iter().any(|h| h.starts_with(w.as_str())))
            })
        })
        .cloned()
        .collect()
}

pub fn id_of(r: &Value) -> String {
    text(&r["sourceId"])
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Period {
    pub from: Date,
    pub to: Date,
}

impl Period {
    /// `last`, `this`, `2026-11`, or `2026-11-01..2026-11-15`, by the business's calendar.
    pub fn parse(s: &str, today: Date) -> Res<Period> {
        let month = |d: Date| Period { from: d.first_of_month(), to: d.last_of_month() };
        let bad = || Fail::usage(format!("{s:?} isn't a period: use last, this, 2026-11 or 2026-11-01..2026-11-15"));
        match s {
            "this" => return Ok(month(today)),
            "last" => return Ok(month(today.first_of_month().checked_sub(1.day()).map_err(|_| bad())?)),
            _ => {}
        }
        if let Some((a, b)) = s.split_once("..") {
            let p = Period { from: a.parse().map_err(|_| bad())?, to: b.parse().map_err(|_| bad())? };
            return if p.from <= p.to { Ok(p) } else { Err(bad()) };
        }
        format!("{s}-01").parse().map(month).map_err(|_| bad())
    }
    pub fn has(&self, date: &str) -> bool {
        date.get(..10).and_then(|d| d.parse::<Date>().ok()).is_some_and(|d| self.from <= d && d <= self.to)
    }
}

/// Today where the business is, not where this computer is.
pub fn today(api: &Api) -> Res<Date> {
    let v = api.get("/api/business-profile")?;
    let now = jiff::Timestamp::from_second(api.server_time()?).unwrap_or_else(|_| jiff::Timestamp::now());
    let zone = v["timezone"].as_str().and_then(|z| jiff::tz::TimeZone::get(z).ok()).unwrap_or_else(jiff::tz::TimeZone::system);
    Ok(now.to_zoned_datetime(zone).date())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn periods() {
        let today: Date = "2027-01-15".parse().unwrap();
        let p = |s: &str| Period::parse(s, today).map(|p| format!("{}..{}", p.from, p.to));
        assert_eq!(p("last").unwrap(), "2026-12-01..2026-12-31");
        assert_eq!(p("this").unwrap(), "2027-01-01..2027-01-31");
        assert_eq!(p("2028-02").unwrap(), "2028-02-01..2028-02-29");
        assert_eq!(p("2026-11-05..2026-11-06").unwrap(), "2026-11-05..2026-11-06");
        for bad in ["2026-13", "2026-11-09..2026-11-01", "yesterday", ""] {
            assert!(p(bad).is_err(), "{bad}");
        }
        assert!(Period::parse("last", today).unwrap().has("2026-12-31T23:59:59"));
        assert!(!Period::parse("last", today).unwrap().has("2027-01-01"));
    }

    #[test]
    fn names_never_guess() {
        let rows = [
            json!({"sourceId": "7", "organization": "Crumb & Co. Bakery", "firstName": "Lena", "lastName": "Fischer"}),
            json!({"sourceId": "3", "organization": "Umbrella Labs", "email": "elena@example.com"}),
            json!({"sourceId": "4", "organization": "Umbrella Labs West"}),
        ];
        let ids = |s: &str| matches("clients", &rows, s).iter().map(id_of).collect::<Vec<_>>();
        assert_eq!(ids("umbrella labs"), ["3"], "an exact name wins over a longer one");
        assert_eq!(ids("umb"), ["3", "4"], "not Crumb");
        assert_eq!(ids("lena fischer"), ["7"]);
        assert_eq!(ids("bakery crumb"), ["7"]);
        assert!(ids("umbrela").is_empty());
        assert!(ids("&").is_empty());
        let inv = [json!({"sourceId": "5", "invoiceNumber": "0000012"}), json!({"sourceId": "12", "invoiceNumber": "0000120"})];
        assert_eq!(matches("invoices", &inv, "12").iter().map(id_of).collect::<Vec<_>>(), ["5"]);
    }
}

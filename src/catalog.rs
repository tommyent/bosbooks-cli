//! Every endpoint of the BosBooks API, from catalog.json, which tools/gen-catalog.ts writes out of
//! the server's own code. Nothing here is typed by hand.

use crate::api::{Query, encode};
use crate::fail::{Exit, Fail, Res};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Deserialize)]
pub struct Catalog {
    pub bosbooks: String,
    pub endpoints: Vec<Endpoint>,
    /// Record types of /api/resources and their fields.
    pub resources: BTreeMap<String, Vec<String>>,
    /// Other names the server reads from a record's body (`unitCost` for `unitCostAmount`).
    accepted: Vec<String>,
    pub actions: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
pub struct Endpoint {
    pub name: String,
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub doc: String,
    pub params: Vec<Param>,
    pub query: Vec<Param>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default)]
    pub upload: bool,
}

#[derive(Deserialize)]
pub struct Param {
    pub name: String,
    #[serde(default)]
    pub also: Vec<String>,
    #[serde(default, rename = "enum")]
    pub choices: Vec<Value>,
}

pub fn catalog() -> &'static Catalog {
    static C: OnceLock<Catalog> = OnceLock::new();
    C.get_or_init(|| serde_json::from_str(include_str!("../catalog.json")).expect("catalog.json is generated"))
}

pub fn endpoint(name: &str) -> Res<&'static Endpoint> {
    let all = &catalog().endpoints;
    let wanted = name.replace(' ', ".");
    all.iter().find(|e| e.name.eq_ignore_ascii_case(&wanted) || format!("{} {}", e.method, e.path) == name).ok_or_else(|| {
        let near: Vec<&str> = find(name).iter().take(4).map(|e| e.name.as_str()).collect();
        let f = Fail::new(Exit::Usage, "no_endpoint", format!("there is no endpoint called {name}"));
        f.hint(if near.is_empty() { "Search with: bosbooks find <words>".into() } else { format!("Close: {}", near.join(", ")) })
    })
}

/// The record type as the API spells it: `invoice`, `Invoices` and `credit-notes` all work.
pub fn resource(name: &str) -> Res<&'static str> {
    let plain = |s: &str| s.to_lowercase().replace(['-', '_', ' '], "");
    let want = plain(name);
    let all = &catalog().resources;
    let singular = |s: &str| s.strip_suffix("ies").map(|x| format!("{x}y")).or(s.strip_suffix('s').map(str::to_string)).unwrap_or(s.into());
    all.keys().find(|k| plain(k) == want).or_else(|| all.keys().find(|k| singular(&plain(k)) == want)).map(String::as_str).ok_or_else(
        || {
            let near = closest(name, all.keys().map(String::as_str), 3);
            Fail::new(Exit::Usage, "no_type", format!("there is no record type called {name}")).hint(format!("Close: {}", near.join(", ")))
        },
    )
}

/// Endpoints that fit the words, best first.
pub fn find(words: &str) -> Vec<&'static Endpoint> {
    // What people call things, where the API uses another word.
    const ALSO: &[(&str, &str)] = &[
        ("download", "pdf"),
        ("email", "send"),
        ("deposit", "bank"),
        ("bank", "banking"),
        ("tax", "taxpayments"),
        ("staff", "team"),
        ("employee", "team"),
        ("vendor", "bills"),
        ("receipt", "expenses"),
        ("money", "payments"),
        ("customer", "client"),
        ("quote", "estimate"),
        ("proposal", "estimate"),
        ("undo", "restore"),
        ("hours", "time"),
    ];
    let mut want: Vec<(String, i32)> = vec![];
    for w in words.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 1) {
        if ["the", "an", "to", "of", "for", "my", "in", "on", "with", "all", "and", "how", "do"].contains(&w) {
            continue;
        }
        let stem =
            if w.len() > 4 { w.trim_end_matches("ing").trim_end_matches('s').to_string() } else { w.trim_end_matches('s').to_string() };
        want.extend(ALSO.iter().filter(|(a, _)| stem.starts_with(a)).map(|(_, b)| (b.to_string(), 1)));
        want.push((stem, 2));
    }
    let mut hits: Vec<(i32, &Endpoint)> = catalog()
        .endpoints
        .iter()
        .filter_map(|e| {
            let (name, path, doc) = (e.name.to_lowercase(), e.path.to_lowercase(), e.doc.to_lowercase());
            let mut matched = 0;
            let score: i32 = want
                .iter()
                .map(|(w, weight)| {
                    let s =
                        6 * name.contains(w.as_str()) as i32 + 3 * path.contains(w.as_str()) as i32 + 2 * doc.contains(w.as_str()) as i32;
                    matched += (s > 0) as i32;
                    s * weight
                })
                .sum();
            // The client's own portal and public links come after what staff use.
            let other = (e.path.starts_with("/api/portal") || e.path.starts_with("/api/public") || e.path.starts_with("/api/admin")) as i32;
            (score > 0).then_some((score + 8 * matched - 12 * other - name.len() as i32 / 8, e))
        })
        .collect();
    hits.sort_by_key(|(s, e)| (-s, e.name.as_str()));
    hits.into_iter().map(|(_, e)| e).collect()
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.to_lowercase().chars().collect(), b.to_lowercase().chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut last = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (last + (x != y) as usize).min(row[j] + 1).min(row[j + 1] + 1);
            last = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// The names nearest to a mistyped one, nearest first; none when nothing is near.
pub fn closest<'a>(to: &str, names: impl Iterator<Item = &'a str>, n: usize) -> Vec<&'a str> {
    let part = to.to_lowercase();
    let mut all: Vec<(usize, &str)> = names
        .map(|s| {
            let low = s.to_lowercase();
            let d = distance(to, s);
            // A name of several words may be meant by one of them: "umbrela" for "Umbrella Labs".
            let d = low.split_whitespace().map(|w| distance(&part, w) + 1).min().unwrap_or(d).min(d);
            (if part.len() > 2 && (low.contains(&part) || part.contains(&low)) { d.min(2) } else { d }, s)
        })
        .filter(|(d, _)| *d <= 2.max(to.chars().count() / 3))
        .collect();
    all.sort();
    all.into_iter().take(n).map(|(_, s)| s).collect()
}

/// `key=value` (text, or true/false/null) or `key:=json`.
pub fn pairs(args: &[String]) -> Res<Vec<(String, Value)>> {
    args.iter()
        .map(|a| {
            let eq = a.find('=').ok_or_else(|| Fail::usage(format!("{a:?} should be key=value, or key:=json")))?;
            let (k, v) = (&a[..eq], &a[eq + 1..]);
            if let Some(k) = k.strip_suffix(':') {
                let v = serde_json::from_str(v).map_err(|e| Fail::usage(format!("{k}:= isn't valid JSON: {e}")))?;
                return Ok((k.to_string(), v));
            }
            if k.is_empty() {
                return Err(Fail::usage(format!("{a:?} has no name before the =")));
            }
            let v = match v {
                "true" => json!(true),
                "false" => json!(false),
                "null" => Value::Null,
                _ => json!(v),
            };
            Ok((k.to_string(), v))
        })
        .collect()
}

/// Refuses a name a record type doesn't have: the server would ignore it without a word.
pub fn check_field(resource: &str, key: &str) -> Res<()> {
    let c = catalog();
    let columns = &c.resources[resource];
    if columns.is_empty() || columns.iter().any(|f| f == key) || c.accepted.iter().any(|f| f == key) {
        return Ok(());
    }
    let near = closest(key, columns.iter().chain(&c.accepted).map(String::as_str), 3);
    Err(Fail::new(Exit::Usage, "no_field", format!("{resource} has no field called {key}, and BosBooks would ignore it")).hint(
        if near.is_empty() { format!("See its fields: bosbooks describe {resource}") } else { format!("Close: {}", near.join(", ")) },
    ))
}

impl Endpoint {
    fn fields(&self) -> Option<&Map<String, Value>> {
        self.body.as_ref()?.get("properties")?.as_object()
    }

    /// Whether the body carries a request id the server remembers with the record.
    pub fn takes_request_id(&self) -> bool {
        self.fields().is_some_and(|f| f.contains_key("requestId"))
    }

    /// Sorts named values into the path, the query and the body.
    pub fn place(&self, values: Vec<(String, Value)>) -> Res<(String, Query, Value)> {
        let mut path = self.path.clone();
        let mut query = vec![];
        let mut body = Map::new();
        for (k, v) in values {
            let slot = format!("{{{k}}}");
            if path.contains(&slot) {
                let p = self.params.iter().find(|p| p.name == k);
                check_choice(&k, &v, p.map_or(&[], |p| &p.choices))?;
                let v = crate::plan::text(&v);
                // `@name` is filled in when the earlier step has run.
                path = path.replace(&slot, &if crate::plan::is_label(&v) { v } else { encode(&v) });
            } else if let Some(q) = self.query.iter().find(|q| q.name == k || q.also.contains(&k)) {
                check_choice(&k, &v, &q.choices)?;
                query.push((k, if v == json!(true) { "1".into() } else { crate::plan::text(&v) }));
            } else if self.method == "GET" || self.method == "DELETE" {
                let known = self.params.iter().chain(&self.query).map(|p| p.name.as_str());
                let near = closest(&k, known, 3);
                return Err(Fail::new(Exit::Usage, "no_parameter", format!("{} takes no {k}", self.name)).hint(if near.is_empty() {
                    format!("See what it takes: bosbooks describe {}", self.name)
                } else {
                    format!("Close: {}", near.join(", "))
                }));
            } else {
                body.insert(k.clone(), self.typed(&k, v)?);
            }
        }
        if let Some(missing) = path.split('/').find(|p| p.starts_with('{')) {
            return Err(Fail::usage(format!("{} needs {}=…", self.name, missing.trim_matches(['{', '}']))));
        }
        let missing: Vec<&str> = self
            .body
            .as_ref()
            .and_then(|b| b["required"].as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            // Some schemas ask for the path's own id as well; the route fills that in.
            .filter(|r| !body.contains_key(*r) && !self.params.iter().any(|p| p.name == *r))
            .collect();
        if !missing.is_empty() {
            return Err(
                Fail::usage(format!("{} needs {}", self.name, missing.join(", "))).hint(format!("See: bosbooks describe {}", self.name))
            );
        }
        Ok((path, query, if self.method == "GET" || self.method == "DELETE" { Value::Null } else { Value::Object(body) }))
    }

    /// The value as the server's schema wants it: `limit=5` is a number where a number is asked for.
    fn typed(&self, key: &str, v: Value) -> Res<Value> {
        let Some(fields) = self.fields() else { return Ok(v) };
        let Some(schema) = fields.get(key) else {
            if fields.is_empty() {
                return Ok(v);
            }
            let near = closest(key, fields.keys().map(String::as_str), 3);
            return Err(Fail::new(Exit::Usage, "no_field", format!("{} takes no {key}", self.name)).hint(format!(
                "It takes: {}",
                if near.is_empty() { fields.keys().cloned().collect::<Vec<_>>().join(", ") } else { near.join(", ") }
            )));
        };
        check_choice(key, &v, schema["enum"].as_array().map_or(&[], Vec::as_slice))?;
        let types: Vec<&str> = match &schema["type"] {
            Value::String(t) => vec![t],
            _ => schema["anyOf"].as_array().into_iter().flatten().filter_map(|s| s["type"].as_str()).collect(),
        };
        match (&v, types.as_slice()) {
            (Value::String(s), ["number" | "integer"]) => serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_number)
                .ok_or_else(|| Fail::usage(format!("{key} must be a number, not {s:?}"))),
            (Value::String(s), ["array"]) => Ok(s.split(',').map(|x| json!(x.trim())).collect()),
            _ => Ok(v),
        }
    }
}

fn check_choice(key: &str, v: &Value, choices: &[Value]) -> Res<()> {
    if choices.is_empty() || v.is_null() || choices.contains(v) {
        return Ok(());
    }
    // A report's accounting method can be added to its name (`profit-loss:cash`).
    if v.as_str().and_then(|s| s.split(':').next()).is_some_and(|s| choices.contains(&json!(s))) {
        return Ok(());
    }
    let all: Vec<String> = choices.iter().map(crate::plan::text).collect();
    Err(Fail::usage(format!("{key} can't be {}", crate::plan::text(v))).hint(format!("Choose one of: {}", all.join(", "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalogue_is_whole() {
        let c = catalog();
        assert!(c.endpoints.len() > 350);
        let names: std::collections::HashSet<_> = c.endpoints.iter().map(|e| &e.name).collect();
        assert_eq!(names.len(), c.endpoints.len(), "every endpoint has its own name");
    }

    #[test]
    fn finds_by_intent() {
        for (words, name) in [
            ("refund a payment", "payments.refund"),
            ("match a bank deposit", "banking.transactions.match"),
            ("download invoice pdf", "documents.invoice"),
            ("duplicate expenses", "expenses.duplicates"),
            ("invite a team member", "team.invite"),
            ("roll webhook secret", "webhooks.rollSecret"),
        ] {
            let top: Vec<_> = find(words).into_iter().take(3).map(|e| e.name.as_str()).collect();
            assert!(top.contains(&name), "{words}: {top:?}");
        }
    }

    #[test]
    fn places_values() {
        let e = endpoint("banking.transactions.match").unwrap();
        let (path, _, body) = e.place(pairs(&["transactionId=a/b".into(), "type=payment".into(), "sourceId=9".into()]).unwrap()).unwrap();
        assert_eq!(path, "/api/banking/transactions/a%2Fb/match");
        assert_eq!(body, json!({"type": "payment", "sourceId": "9"}));
        let wrong = |a: &[&str]| e.place(pairs(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()).unwrap_err();
        assert!(wrong(&["transactionId=1", "type=paymnt"]).hint.unwrap().contains("payment"));
        assert!(wrong(&["transactionId=1", "type=payment", "sourceid=1"]).hint.unwrap().contains("sourceId"));
        assert!(wrong(&["type=payment"]).message.contains("transactionId"));
        assert_eq!(
            e.place(pairs(&["transactionId=@t1".into(), "type=payment".into()]).unwrap()).unwrap().0,
            "/api/banking/transactions/@t1/match"
        );
        let e = endpoint("payments.refund").unwrap();
        assert_eq!(e.place(pairs(&["sourceId=19".into()]).unwrap()).unwrap().0, "/api/payments/19/refund");
    }

    #[test]
    fn typos_are_caught() {
        assert!(check_field("invoices", "clientSourceId").is_ok());
        assert!(check_field("items", "unitCost").is_ok(), "a name the server accepts beside the column's");
        assert!(check_field("invoices", "clientSorceId").unwrap_err().hint.unwrap().contains("clientSourceId"));
        assert_eq!(resource("credit-note").unwrap(), "creditNotes");
        assert_eq!(resource("time_entries").unwrap(), "timeEntries");
        assert_eq!(closest("umbrela", ["Umbrella Labs", "Initech"].into_iter(), 3), ["Umbrella Labs"]);
        assert!(resource("invoces").unwrap_err().hint.unwrap().contains("invoices"));
    }
}

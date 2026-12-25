//! The built CLI against a small stand-in for BosBooks that can lose answers. The rules it follows
//! were read off the real server; tools/live-test.py checks the same things on a real install.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Books {
    clients: Vec<Value>,
    client_contacts: Vec<Value>,
    payments: Vec<Value>,
    owed_invoices: Vec<Value>,
    /// How many unpaid invoices it says there are, when that isn't how many it hands out.
    owed_total: Option<usize>,
    /// Remove row 0 from `owed_invoices` after serving page 1 (simulates a concurrent payment).
    owed_shrink_after_first: bool,
    credits_applied: Vec<Value>,
    bank_match: Value,
    invoice_doc: Option<Value>,
    last_upload: Option<(String, Option<String>, usize, Vec<u8>)>,
    outstanding: f64,
    credit: f64,
    /// Every write that arrived.
    writes: Vec<String>,
    /// How many more answers to writes get lost, after the write is done.
    lose: usize,
    /// How many more writes get lost on the way.
    drop: usize,
}

struct Server {
    url: String,
    books: Arc<Mutex<Books>>,
    home: PathBuf,
}

fn now() -> String {
    let p = Command::new("date").args(["-u", "+%a, %d %b %Y %H:%M:%S GMT|%Y-%m-%d %H:%M:%S"]).output().unwrap();
    String::from_utf8(p.stdout).unwrap().trim().to_string()
}

fn answer(b: &mut Books, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let stamp = now().split('|').nth(1).unwrap().to_string();
    let invoice = |b: &Books| json!({"id": 1, "sourceId": "1", "invoiceNumber": "0000001", "clientSourceId": "1", "clientName": "Acme Inc.", "currencyCode": "USD", "createDate": "2026-01-01", "outstanding": format!("{:.2}", b.outstanding)});
    let note = |b: &Books| json!({"id": 1, "sourceId": "9", "creditNumber": "0000009", "clientSourceId": "1", "currencyCode": "USD", "date": "2026-01-01", "remainingAmount": format!("{:.2}", b.credit)});
    let first = query.contains("offset=0") || !query.contains("offset=");
    match (method, path) {
        ("GET", "/api/health") => (200, json!({"ok": true})),
        ("GET", "/api/clients/pick") => (200, json!({"data": b.clients})),
        ("GET", "/api/resources/clients") => (200, json!({"data": if first { b.clients.clone() } else { vec![] }})),
        ("GET", "/api/resources/clientContacts") => (200, json!({"data": if first { b.client_contacts.clone() } else { vec![] }})),
        ("GET", "/api/resources/payments") => (200, json!({"data": if first { b.payments.clone() } else { vec![] }})),
        ("POST", "/api/resources/clients" | "/api/resources/payments") => {
            let list = if path.ends_with("clients") { &mut b.clients } else { &mut b.payments };
            let mut r = body.clone();
            let id = list.len() as i64 + 1;
            r["id"] = json!(id);
            r["sourceId"] = json!(id.to_string());
            r["updatedAt"] = json!(stamp);
            r.as_object_mut().unwrap().remove("clientRequestId");
            list.push(r.clone());
            (201, json!({"ok": true, "data": r}))
        }
        ("GET", "/api/invoices/list") => {
            if b.owed_invoices.is_empty() {
                (200, json!({"data": {"rows": [invoice(b)], "total": 1}}))
            } else {
                let param = |k: &str| {
                    query.split('&').find_map(|p| p.split_once('=').filter(|(a, _)| *a == k).and_then(|(_, v)| v.parse::<usize>().ok()))
                };
                let offset = param("offset").unwrap_or(0);
                let limit = param("limit").unwrap_or(30);
                let rows: Vec<Value> = b.owed_invoices.iter().skip(offset).take(limit).cloned().collect();
                let n = rows.len();
                // With `owed` alone BosBooks says how many are on the page, else how many there are.
                let total = if query.contains("to=") { b.owed_total.unwrap_or(b.owed_invoices.len()) } else { n };
                if offset == 0 && b.owed_shrink_after_first && !b.owed_invoices.is_empty() {
                    b.owed_invoices.remove(0);
                    b.owed_shrink_after_first = false;
                }
                (200, json!({"data": {"rows": rows, "total": total}}))
            }
        }
        ("GET", "/api/resources/creditNotes") => (200, json!({"data": [note(b)]})),
        ("GET", "/api/resources/invoices/1") => (200, json!({"data": b.invoice_doc.clone().unwrap_or_else(|| invoice(b))})),
        ("PUT", "/api/resources/invoices/1") => {
            let mut cur = b.invoice_doc.clone().unwrap_or_else(|| invoice(b));
            if let Some(exp) = body.get("expectedVersion")
                && cur.get("version").is_some_and(|v| v != exp)
            {
                return (409, json!({"ok": false, "error": "Record changed on the server"}));
            }
            if let Some(o) = body.as_object() {
                for (k, v) in o {
                    if k == "expectedVersion" {
                        continue;
                    }
                    if k == "currencyCode" {
                        cur[k] = json!(v.as_str().unwrap_or("").to_uppercase());
                    } else if k == "lines" {
                        cur[k] = json!(
                            v.as_array()
                                .into_iter()
                                .flatten()
                                .map(|l| {
                                    let rate = |a: &str, b: &str| {
                                        l.get(a)
                                            .filter(|x| !x.is_null())
                                            .or_else(|| l.get(b).filter(|x| !x.is_null()))
                                            .map_or_else(|| "0".to_string(), |x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
                                    };
                                    json!({
                                        "name": l["name"],
                                        "description": if l["description"] == "" { Value::Null } else { l["description"].clone() },
                                        "quantity": l["qty"].to_string(),
                                        "unitCostAmount": format!("{:.2}", l["unitCost"].as_f64().unwrap_or(0.0)),
                                        "taxName1": if l["taxName1"] == "" { Value::Null } else { l["taxName1"].clone() },
                                        "taxRate1": rate("taxPercent1", "taxRate1"),
                                        "taxName2": if l["taxName2"] == "" { Value::Null } else { l["taxName2"].clone() },
                                        "taxRate2": rate("taxPercent2", "taxRate2"),
                                    })
                                })
                                .collect::<Vec<_>>()
                        );
                    } else if v == "" {
                        cur[k] = Value::Null;
                    } else {
                        cur[k] = v.clone();
                    }
                }
            }
            cur["version"] = json!(cur["version"].as_i64().unwrap_or(0) + 1);
            b.invoice_doc = Some(cur.clone());
            (200, json!({"ok": true, "data": cur}))
        }
        ("GET", "/api/resources/creditNotes/9") => (200, json!({"data": note(b)})),
        ("GET", "/api/clients/list") => (200, json!({"data": {"kpis": {"currency": "USD", "outstanding": b.outstanding, "draft": 0}}})),
        ("POST", "/api/resources/invoices/1/actions/apply_credit") => {
            if !b.credits_applied.iter().any(|c| c["requestId"] == body["requestId"]) {
                let amount: f64 = body["amount"].as_str().unwrap().parse().unwrap();
                b.outstanding -= amount;
                b.credit -= amount;
                b.credits_applied.push(body.clone());
            }
            (200, json!({"ok": true, "data": invoice(b)}))
        }
        ("POST", p) if p.ends_with("/send_by_email") => (200, json!({"ok": true})),
        ("GET", "/api/banking/transactions/tx1/match") => (200, json!({"transaction": {"sourceId": "tx1", "match": b.bank_match}})),
        ("POST", "/api/banking/transactions/tx1/match") => {
            b.bank_match = json!({
                "type": body["type"],
                "sourceId": body.get("sourceId").cloned().unwrap_or(Value::Null),
                "label": body["type"],
            });
            (200, json!({"ok": true, "transaction": {"sourceId": "tx1", "match": b.bank_match}}))
        }
        ("POST", "/api/resources/timeEntries/all/actions/generate_invoice") => (
            200,
            json!({"ok": true, "preview": {"total": "150.00", "currencyCode": "USD", "lines": [{"name": "Dev", "qty": 3, "unitCost": 50}]}}),
        ),
        ("POST", "/api/expenses/duplicates/check") => {
            (200, json!({"ok": true, "data": [{"sourceId": "9", "vendor": "Acme", "amount": "42.00"}]}))
        }
        ("POST", "/api/projects/7/files" | "/api/portal/projects/7/files") => (201, json!({"ok": true, "fileSourceId": "f1"})),
        _ => (404, json!({"ok": false, "error": "Not found"})),
    }
}

fn serve(mut s: TcpStream, books: &Mutex<Books>) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        let mut content_type = String::new();
        let mut x_filename = None;
        loop {
            let mut h = String::new();
            r.read_line(&mut h).unwrap();
            if h.trim().is_empty() {
                break;
            }
            let low = h.to_lowercase();
            if let Some(n) = low.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            } else if let Some((_, v)) = h.split_once(':') {
                let k = low.split(':').next().unwrap_or("");
                if k == "content-type" {
                    content_type = v.trim().to_string();
                } else if k == "x-filename" {
                    x_filename = Some(v.trim().to_string());
                }
            }
        }
        let mut raw_body = vec![0; length];
        r.read_exact(&mut raw_body).unwrap();
        let body: Value = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);
        let mut parts = line.split(' ');
        let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
        let (status, v) = {
            let mut b = books.lock().unwrap();
            if method != "GET" {
                if b.drop > 0 {
                    b.drop -= 1;
                    return;
                }
                b.writes.push(format!("{method} {path}"));
                if path.contains("/files") {
                    b.last_upload = Some((content_type, x_filename, length, raw_body));
                }
            }
            let a = answer(&mut b, method, path, &body);
            if method != "GET" && b.lose > 0 {
                b.lose -= 1;
                return;
            }
            a
        };
        let v = v.to_string();
        let date = now();
        let date = date.split('|').next().unwrap();
        if write!(s, "HTTP/1.1 {status} X\r\nDate: {date}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{v}", v.len())
            .is_err()
        {
            return;
        }
    }
}

impl Server {
    fn start(name: &str, books: Books) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let books = Arc::new(Mutex::new(books));
        let shared = books.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let b = shared.clone();
                std::thread::spawn(move || serve(s, &b));
            }
        });
        // Cargo empties nothing here between runs, so each run gets its own folder.
        let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        Server { url, books, home }
    }

    fn run(&self, args: &[&str], stdin: &str) -> (i32, Value) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_bosbooks"))
            .args(args)
            .env("BOSBOOKS_URL", &self.url)
            .env("BOSBOOKS_TOKEN", "test")
            .env("BOSBOOKS_HOME", &self.home)
            .env_remove("BOSBOOKS_PROFILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        let text = if o.stdout.is_empty() { o.stderr } else { o.stdout };
        let text = String::from_utf8(text).unwrap();
        (o.status.code().unwrap(), serde_json::from_str(text.lines().last().unwrap_or("null")).unwrap_or(json!(text)))
    }

    fn books(&self) -> std::sync::MutexGuard<'_, Books> {
        self.books.lock().unwrap()
    }
}

#[test]
fn a_lost_answer_never_makes_two() {
    let s = Server::start("lost", Books { lose: 1, ..Default::default() });
    let (code, r) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!((code, &r["sourceId"]), (0, &json!("1")), "{r}");
    assert_eq!(s.books().clients.len(), 1);
    // The same again, on purpose, is a second client even when its answer is lost as well.
    s.books().lose = 1;
    let (code, r) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!((code, &r["sourceId"]), (0, &json!("2")), "{r}");
    assert_eq!(s.books().clients.len(), 2);
}

#[test]
fn a_request_lost_on_the_way_is_sent_again() {
    let s = Server::start("dropped", Books { drop: 1, ..Default::default() });
    let (code, r) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!(code, 0, "{r}");
    assert_eq!(s.books().clients.len(), 1);
}

#[test]
fn a_dead_connection_ends_and_the_same_command_finishes_it() {
    let s = Server::start("dead", Books { drop: 3, ..Default::default() });
    let (code, r) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!((code, &r["error"]["maybeApplied"]), (8, &json!(true)), "{r}");
    let (code, _) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!(code, 0);
    assert_eq!(s.books().clients.len(), 1);
}

#[test]
fn an_email_is_never_sent_twice_on_a_guess() {
    let s = Server::start("email", Books { lose: 1, ..Default::default() });
    let mail = ["do", "send_by_email", "invoices", "id:1"];
    let (code, r) = s.run(&mail, "");
    assert_eq!((code, &r["error"]["code"]), (8, &json!("unknown_outcome")), "{r}");
    let (code, _) = s.run(&mail, "");
    assert_eq!((code, s.books().writes.len()), (8, 1), "asking again doesn't send it either");
    let (_, plans) = s.run(&["plan", "list"], "");
    let id = plans[0]["id"].as_str().unwrap().to_string();
    assert_eq!(s.run(&["plan", "settle", &id, "1", "not-done"], "").0, 0);
    assert_eq!(s.run(&["plan", "apply", &id], "").0, 0);
    assert_eq!(s.books().writes.len(), 2, "sent again once a person said it hadn't gone out");
}

fn owing() -> Books {
    Books {
        outstanding: 100.0,
        credit: 30.25,
        clients: vec![json!({"id": 1, "sourceId": "1", "organization": "Acme Inc."})],
        ..Default::default()
    }
}

#[test]
fn credit_plan_review_apply_verify() {
    let s = Server::start("credit", owing());
    let (code, p) = s.run(&["credits", "apply", "acme"], "");
    assert_eq!((code, &p["steps"][0]["amount"], &p["changes"]["outstanding USD"]), (0, &json!("30.25"), &json!("-30.25")), "{p}");
    let (id, ok) = (p["id"].as_str().unwrap(), p["code"].as_str().unwrap());
    assert_eq!(s.run(&["plan", "apply", id], "").1["error"]["code"], "needs_approval");
    assert_eq!(s.run(&["plan", "apply", id, "--approve", "12345678"], "").1["error"]["code"], "wrong_code");
    assert_eq!(s.run(&["--read-only", "plan", "apply", id, "--approve", ok], "").1["error"]["code"], "read_only");
    assert!(s.books().writes.is_empty(), "nothing was sent so far");
    s.books().lose = 1;
    let (code, r) = s.run(&["plan", "apply", id, "--approve", ok], "");
    assert_eq!((code, &r["verified"]), (0, &json!(true)), "{r}");
    assert_eq!(s.books().outstanding, 69.75);
    assert_eq!(s.run(&["plan", "apply", id, "--approve", ok], "").1["error"]["code"], "already_done");
}

#[test]
fn a_plan_another_program_is_applying_can_be_read_but_not_applied() {
    let s = Server::start("held", owing());
    let (_, p) = s.run(&["credits", "apply", "--all"], "");
    let (id, ok) = (p["id"].as_str().unwrap(), p["code"].as_str().unwrap());
    let held = std::fs::File::create(s.home.join("plans").join(format!("{id}.lock"))).unwrap();
    held.try_lock().unwrap();
    let (code, r) = s.run(&["plan", "apply", id, "--approve", ok], "");
    assert_eq!((code, &r["error"]["code"]), (6, &json!("running")), "{r}");
    let (code, r) = s.run(&["plan", "discard", id], "");
    assert_eq!((code, &r["error"]["code"]), (6, &json!("running")), "{r}");
    assert!(s.books().writes.is_empty());
    assert_eq!(s.run(&["plan", "show", id], "").0, 0);
    drop(held);
    let (code, r) = s.run(&["plan", "apply", id, "--approve", ok], "");
    assert_eq!((code, &r["verified"]), (0, &json!(true)), "{r}");
    assert!(!s.home.join("plans").join(format!("{id}.lock")).exists());
    let (code, r) = s.run(&["plan", "discard", id], "");
    assert_eq!((code, &r["error"]["code"]), (5, &json!("plan_started")), "{r}");
    assert!(!s.home.join("plans").join(format!("{id}.lock")).exists());
}

#[test]
fn a_plan_the_books_have_outrun_sends_nothing() {
    let s = Server::start("stale", owing());
    let (_, p) = s.run(&["credits", "apply", "--all"], "");
    let id = p["id"].as_str().unwrap();
    s.books().outstanding = 80.0;
    let (code, r) = s.run(&["plan", "apply", id, "--approve", p["code"].as_str().unwrap()], "");
    assert_eq!((code, &r["error"]["code"]), (6, &json!("stale")), "{r}");
    assert!(s.books().writes.is_empty());
    assert_eq!(s.run(&["plan", "discard", id], "").0, 0);
    for ext in ["json", "log", "lock"] {
        assert!(!s.home.join("plans").join(format!("{id}.{ext}")).exists(), "{ext} left behind");
    }
}

#[test]
fn an_edited_plan_needs_a_new_review() {
    let s = Server::start("edited", owing());
    let (_, p) = s.run(&["credits", "apply", "--all"], "");
    let file = s.home.join("plans").join(format!("{}.json", p["id"].as_str().unwrap()));
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("\"30.25\"", "\"99.00\"")).unwrap();
    let (code, r) = s.run(&["plan", "apply", p["id"].as_str().unwrap(), "--approve", p["code"].as_str().unwrap()], "");
    assert_eq!((code, &r["error"]["code"]), (5, &json!("wrong_code")), "{r}");
}

#[test]
fn a_batch_keeps_its_order_and_names() {
    let s = Server::start("batch", Books { lose: 3, ..Default::default() });
    let lines = r#"{"create":"clients","as":"c","with":{"organization":"Acme Inc."}}
{"create":"payments","with":{"client":"@c","amount":5,"date":"2026-01-02"}}
{"create":"payments","with":{"client":"@c","amount":5,"date":"2026-01-02"}}"#;
    let (_, p) = s.run(&["batch", "-"], lines);
    let (code, r) = s.run(&["plan", "apply", p["id"].as_str().unwrap(), "--approve", p["code"].as_str().unwrap()], "");
    assert_eq!((code, &r["done"]), (0, &json!(3)), "{r}");
    let b = s.books();
    assert_eq!((b.clients.len(), b.payments.len()), (1, 2), "two equal payments stay two");
    assert!(b.payments.iter().all(|p| p["clientSourceId"] == "1"));
}

#[test]
fn credits_read_past_200_owed_invoices() {
    // Newest first, as BosBooks returns `/api/invoices/list?owed=1`; oldest sits past page 1.
    let mut owed = vec![];
    for i in 0..205 {
        let day = format!("{:04}-{:02}-{:02}", 2026 - i / 300, 12 - (i % 300) / 28, 28 - (i % 28));
        owed.push(json!({
            "id": 1000 - i,
            "sourceId": (1000 - i).to_string(),
            "invoiceNumber": format!("{:07}", 1000 - i),
            "clientSourceId": "1",
            "clientName": "Acme Inc.",
            "currencyCode": "USD",
            "createDate": day,
            "outstanding": "100.00",
        }));
    }
    owed[204]["createDate"] = json!("2020-01-01");
    owed[204]["invoiceNumber"] = json!("OLDEST");
    let s = Server::start("owed-pages", Books { owed_invoices: owed, credit: 25.0, ..Default::default() });
    let (code, p) = s.run(&["credits", "apply", "--all"], "");
    assert_eq!(code, 0, "{p}");
    assert!(p["steps"][0]["title"].as_str().unwrap_or("").contains("OLDEST"), "missed page 2: {p}");
}

#[test]
fn a_list_that_is_short_or_repeats_makes_no_plan() {
    let row = |id: &str| json!({"id": 1, "sourceId": id, "invoiceNumber": id, "clientSourceId": "1", "clientName": "Acme Inc.", "currencyCode": "USD", "createDate": "2026-01-01", "outstanding": "100.00"});
    for (name, rows, total) in [("short", vec![row("1"), row("2")], 3), ("twice", vec![row("1"), row("1")], 2)] {
        let s = Server::start(name, Books { owed_invoices: rows, owed_total: Some(total), credit: 25.0, ..Default::default() });
        let (code, p) = s.run(&["credits", "apply", "--all"], "");
        assert_eq!((code, &p["error"]["code"]), (6, &json!("list_changed")), "{name}: {p}");
    }
}

#[test]
fn a_list_that_shrinks_between_pages_makes_no_plan() {
    let make = |n: usize| {
        (0..n)
            .map(|i| {
                json!({
                    "id": 1000 - i,
                    "sourceId": (1000 - i).to_string(),
                    "invoiceNumber": format!("{:07}", 1000 - i),
                    "clientSourceId": "1",
                    "clientName": "Acme Inc.",
                    "currencyCode": "USD",
                    "createDate": "2026-01-01",
                    "outstanding": "100.00",
                })
            })
            .collect()
    };
    for (name, count) in [("shrink-skip", 205), ("shrink-exact-page", 200)] {
        let s =
            Server::start(name, Books { owed_invoices: make(count), owed_shrink_after_first: true, credit: 25.0, ..Default::default() });
        let (code, p) = s.run(&["credits", "apply", "--all"], "");
        assert_eq!((code, &p["error"]["code"]), (6, &json!("list_changed")), "{name}: {p}");
    }
}

#[test]
fn child_resources_with_shared_source_id_still_list_all() {
    let rows = vec![
        json!({"id": 1, "clientSourceId": "1", "sourceId": "primary", "firstName": "Alice", "email": "alice@example.com"}),
        json!({"id": 2, "clientSourceId": "2", "sourceId": "primary", "firstName": "Bob", "email": "bob@example.com"}),
    ];
    let s = Server::start("contacts-ok", Books { client_contacts: rows.clone(), ..Default::default() });
    let (code, r) = s.run(&["list", "clientContacts", "--all"], "");
    assert_eq!((code, r.as_array().map(Vec::len)), (0, Some(2)), "{r}");

    let dup = vec![rows[0].clone(), rows[0].clone()];
    let s = Server::start("contacts-dup", Books { client_contacts: dup, ..Default::default() });
    let (code, r) = s.run(&["list", "clientContacts", "--all"], "");
    assert_eq!((code, &r["error"]["code"]), (6, &json!("list_changed")), "{r}");
}

#[test]
fn dropped_bank_mark_without_source_id_is_retried() {
    let s = Server::start("drop-mark", Books { drop: 1, ..Default::default() });
    let (code, r) = s.run(&["call", "banking.transactions.match", "transactionId=tx1", "type=owner_equity"], "");
    assert_eq!(code, 0, "{r}");
    assert_eq!(s.books().writes.len(), 1, "dropped mark must be retried, not reported done");
    assert_eq!(s.books().bank_match["type"], "owner_equity");
}

#[test]
fn lost_answer_on_update_with_lines_and_normalizations_recovers() {
    let doc = json!({
        "id": 1,
        "sourceId": "1",
        "invoiceNumber": "0000001",
        "currencyCode": "EUR",
        "notes": "old",
        "version": 1,
        "lines": [{"name": "Old", "description": "x", "quantity": "1", "unitCostAmount": "10.00"}],
    });
    let s = Server::start("update-reflects", Books { invoice_doc: Some(doc), lose: 1, ..Default::default() });
    let (code, r) = s.run(
        &[
            "update",
            "invoices",
            "id:1",
            "notes=",
            "currencyCode=usd",
            r#"lines:=[{"name":"Design","description":"","qty":2,"unitCost":50}]"#,
        ],
        "",
    );
    assert_eq!(code, 0, "lost-answer update must recover instead of 409ing: {r}");
    assert_eq!(s.books().writes.len(), 1, "must not resend a saved edit");
}

#[test]
fn a_dry_run_of_plan_apply_sends_nothing() {
    let s = Server::start("dry-apply", Books { outstanding: 100.0, credit: 25.0, ..Default::default() });
    let (_, p) = s.run(&["credits", "apply", "--all"], "");
    let (id, code) = (p["id"].as_str().unwrap(), p["code"].as_str().unwrap());
    let (exit, r) = s.run(&["--dry-run", "plan", "apply", id, "--approve", code], "");
    assert_eq!((exit, s.books().writes.len()), (0, 0), "{r}");
    assert_eq!(r["steps"], p["steps"], "it shows the plan");
    assert_eq!(s.run(&["plan", "apply", id, "--approve", code], "").0, 0, "and the plan is still there to apply");
}

#[test]
fn a_tax_change_that_never_arrived_is_sent_again() {
    let line = json!({"name": "Work", "description": null, "quantity": "1", "unitCostAmount": "100.00", "taxName1": "Sales Tax", "taxRate1": "5", "taxRate2": "0"});
    for (n, sent) in
        [r#"{"name":"Work","qty":1,"unitCost":100,"taxName1":"Sales Tax","taxPercent1":8}"#, r#"{"name":"Work","qty":1,"unitCost":100}"#]
            .into_iter()
            .enumerate()
    {
        let doc = json!({"id": 1, "sourceId": "1", "invoiceNumber": "0000001", "currencyCode": "USD", "version": 1, "lines": [line]});
        let s = Server::start(&format!("tax-{n}"), Books { invoice_doc: Some(doc), drop: 1, ..Default::default() });
        let (code, r) = s.run(&["update", "invoices", "id:1", &format!("lines:=[{sent}]")], "");
        assert_eq!(code, 0, "{r}");
        assert_eq!(s.books().writes.len(), 1, "the old tax isn't the new one: {sent}");
    }
}

#[test]
fn lost_answer_on_update_with_tax_rate_recovers() {
    let old = json!({"name": "Work", "description": null, "quantity": "1", "unitCostAmount": "100.00", "taxName1": "Sales Tax", "taxRate1": "5", "taxRate2": "0"});
    let doc = json!({"id": 1, "sourceId": "1", "invoiceNumber": "0000001", "currencyCode": "USD", "version": 1, "lines": [old]});
    let s = Server::start("tax-rate-lost", Books { invoice_doc: Some(doc), lose: 1, ..Default::default() });
    let (code, r) = s
        .run(&["update", "invoices", "id:1", r#"lines:=[{"name":"Work","qty":1,"unitCost":100,"taxName1":"Sales Tax","taxRate1":8}]"#], "");
    assert_eq!(code, 0, "lost-answer update using taxRate1 must recover instead of 409ing: {r}");
    assert_eq!(s.books().writes.len(), 1, "must not resend a saved edit");
}

#[test]
fn human_approval_keeps_saved_plan_and_does_not_link_missing_upload_plan() {
    let s = Server::start("human-approval", Books::default());
    std::fs::create_dir_all(&s.home).unwrap();
    let cfg = json!({
        "current": "default",
        "profiles": {
            "default": { "url": s.url, "policy": { "approval": "human" } }
        }
    });
    std::fs::write(s.home.join("config.json"), cfg.to_string()).unwrap();

    let (code, r) = s.run(&["create", "clients", "organization=Acme Inc."], "");
    assert_eq!((code, &r["error"]["code"]), (5, &json!("needs_person")), "{r}");
    let hint = r["error"]["hint"].as_str().unwrap_or("");
    let id = hint.split("bosbooks plan apply ").nth(1).unwrap_or("").trim();
    assert!(!id.is_empty(), "expected plan apply hint: {r}");
    let (show_code, shown) = s.run(&["plan", "show", id], "");
    assert_eq!((show_code, shown["id"].as_str()), (0, Some(id)), "plan named in hint must exist: {shown}");

    let upload_file = s.home.join("receipt.txt");
    std::fs::write(&upload_file, "hi").unwrap();
    let arg = format!("file=@{}", upload_file.display());
    let (up_code, up_r) = s.run(&["call", "files.upload", &arg], "");
    assert_eq!((up_code, &up_r["error"]["code"]), (5, &json!("needs_person")), "{up_r}");
    let up_hint = up_r["error"]["hint"].as_str().unwrap_or("");
    assert!(!up_hint.contains("plan apply"), "upload hint must not point to an unsaved plan: {up_r}");
}

#[test]
fn non_get_commands_keep_nested_objects_and_arrays_in_output() {
    let s = Server::start("nested-out", Books::default());
    let (code, r) = s.run(&["call", "banking.transactions.match", "transactionId=tx1", "type=owner_equity"], "");
    assert_eq!((code, &r["transaction"]["match"]["type"]), (0, &json!("owner_equity")), "{r}");

    let (code, r) = s.run(&["do", "generate_invoice", "timeEntries", "all", "clientSourceId=1", "preview:=true"], "");
    assert_eq!((code, &r["preview"]["total"], &r["preview"]["lines"][0]["name"]), (0, &json!("150.00"), &json!("Dev")), "{r}");

    let (code, r) = s.run(&["call", "expenses.duplicateCheck", "vendor=Acme", "amount=42", "date=2026-01-01"], "");
    assert_eq!((code, &r[0]["sourceId"]), (0, &json!("9")), "{r}");

    let (code, r) = s.run(&["update", "invoices", "id:1", r#"lines:=[{"name":"Design","description":"","qty":2,"unitCost":50}]"#], "");
    assert_eq!((code, &r["lines"][0]["name"]), (0, &json!("Design")), "{r}");
}

#[test]
fn portal_project_file_upload_with_query_uses_raw_body() {
    let s = Server::start("portal-upload", Books::default());
    std::fs::create_dir_all(&s.home).unwrap();
    let f = s.home.join("plan & notes.txt");
    std::fs::write(&f, b"hello project").unwrap();
    let arg = format!("file=@{}", f.display());
    let (code, r) = s.run(&["call", "portal.projectFileUpload", "projectSourceId=7", "forPost=true", &arg], "");
    assert_eq!(code, 0, "{r}");
    let (ct, name, len, bytes) = s.books().last_upload.clone().expect("upload received");
    assert_eq!(ct, "application/octet-stream", "must send raw body, not multipart");
    assert_eq!(name.as_deref(), Some("plan%20%26%20notes.txt"));
    assert_eq!((len, bytes.as_slice()), (13, b"hello project".as_slice()));
}

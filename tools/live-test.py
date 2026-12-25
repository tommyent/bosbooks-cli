#!/usr/bin/env python3
"""Tries the CLI on a real BosBooks and checks the books afterwards.

It writes test records, so only point it at a throwaway install:

    BOSBOOKS_URL=http://127.0.0.1:5173 BOSBOOKS_TOKEN=... tools/live-test.py path/to/bosbooks

One that isn't on this computer also needs BOSBOOKS_TEST_SITE=<its host name>. The test changes only
records it made itself, and gives its clients no email address.

Between the CLI and the server sits a proxy that loses the answer to the first try of every
write, and takes out the request ids the server only remembers for a while.
"""
import http.client, json, os, random, re, signal, subprocess, sys, tempfile, threading, time, urllib.error, urllib.parse, urllib.request, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

URL, TOKEN, CLI = os.environ["BOSBOOKS_URL"].rstrip("/"), os.environ["BOSBOOKS_TOKEN"], os.path.abspath(sys.argv[1])
HOST = urllib.parse.urlparse(URL)
if HOST.hostname not in ("127.0.0.1", "localhost", os.environ.get("BOSBOOKS_TEST_SITE")):
    sys.exit("this test writes records: set BOSBOOKS_TEST_SITE to the host name if that is a throwaway install")
CONNECT = http.client.HTTPSConnection if HOST.scheme == "https" else http.client.HTTPConnection
TAG = "T" + uuid.uuid4().hex[:6]
TMP = tempfile.TemporaryDirectory()
fails = []


def api(method, path, body=None):
    r = urllib.request.Request(URL + path, method=method, data=None if body is None else json.dumps(body).encode(),
                               headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json", "User-Agent": "bosbooks-live-test"})
    try:
        with urllib.request.urlopen(r, timeout=60) as x:
            return json.loads(x.read() or b"null")
    except urllib.error.HTTPError as e:
        raise SystemExit(f"setup failed: {method} {path}: {e.code} {e.read()[:300]}")


def make(kind, **body):
    return api("POST", f"/api/resources/{kind}", body)["data"]


def get(kind, id):
    return api("GET", f"/api/resources/{kind}/{urllib.parse.quote(id, safe='')}")["data"]


def rows(kind):
    return api("GET", f"/api/resources/{kind}?limit=5000")["data"]


class Lossy(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    seen, lock, writes, lose, slow = set(), threading.Lock(), 0, True, 0

    def log_message(self, *a):
        pass

    def any(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        lost = False
        if self.command != "GET" and b'"preview":true' not in body and "unbilled_summary" not in self.path:
            body = re.sub(rb',"clientRequestId":"[^"]*"|"clientRequestId":"[^"]*",', b"", body)
            with self.lock:
                Lossy.writes += 1
                lost = Lossy.lose and (self.command, self.path, body) not in self.seen
                self.seen.add((self.command, self.path, body))
            time.sleep(Lossy.slow)
        up = CONNECT(HOST.hostname, HOST.port, timeout=60)
        up.request(self.command, self.path, body or None, {k: v for k, v in self.headers.items() if k.lower() in ("accept", "authorization", "content-type", "user-agent", "x-bosbooks-business")})
        r = up.getresponse()
        data = r.read()
        self.close_connection = True
        if lost:
            return self.connection.close()
        self.send_response(r.status)
        self.send_header("Content-Type", r.getheader("Content-Type") or "")
        self.send_header("Content-Length", str(len(data)))
        try:
            self.end_headers()
            self.wfile.write(data)
        except BrokenPipeError:
            pass  # the test killed the CLI

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = any


proxy = ThreadingHTTPServer(("127.0.0.1", 0), Lossy)
threading.Thread(target=proxy.serve_forever, daemon=True).start()


def env(home="main", direct=False, **more):
    return {**os.environ, "BOSBOOKS_URL": URL if direct else f"http://127.0.0.1:{proxy.server_port}", "BOSBOOKS_HOME": f"{TMP.name}/{home}", **more}


def run(*args, stdin="", **kw):
    p = subprocess.run([CLI, *args], env=env(**kw), input=stdin, capture_output=True, text=True, timeout=120)
    text = p.stdout if p.returncode == 0 or p.stdout.strip() else p.stderr
    try:
        return p.returncode, json.loads(text.strip().splitlines()[-1])
    except (ValueError, IndexError):
        return p.returncode, {"text": p.stdout, "error": {"message": p.stderr}}


def check(what, ok, seen=""):
    print(("ok    " if ok else "FAIL  ") + what + ("" if ok else f"\n      {json.dumps(seen)[:900]}"), flush=True)
    if not ok:
        fails.append(what)


def apply(plan, *more, **kw):
    return run("plan", "apply", plan["id"], "--approve", plan["code"], *more, **kw)


def client(name, currency="USD"):
    return make("clients", organization=f"{TAG} {name}", currencyCode=currency)["sourceId"]


def invoice(client, amount, day, currency="USD"):
    return make("invoices", clientSourceId=client, createDate=day, status="sent", currencyCode=currency, lines=[{"name": "Work", "qty": 1, "unitCost": amount}])


# ---- the month's work, with every first answer lost ----

acme = client("Acme")
older, newer = invoice(acme, 100.05, "2026-09-01"), invoice(acme, 120, "2026-10-01")
notes = [make("creditNotes", clientSourceId=acme, amount=a, currencyCode="USD", date="2026-08-01") for a in (150.10, 100)]
code, plan = run("credits", "apply", f"{TAG} Acme", "--oldest-first")
check("credits: plans three steps and sends nothing", code == 0 and [s["amount"] for s in plan["steps"]] == ["100.05", "50.05", "69.95"] and get("creditNotes", notes[0]["sourceId"])["remainingAmount"] == "150.10", plan)
code, r = run("plan", "apply", plan["id"], "--approve", "00000000")
check("a wrong code is refused", code == 5 and r["error"]["code"] == "wrong_code", r)
code, r = run("plan", "apply", plan["id"])
check("no code and no terminal is refused", code == 5 and r["error"]["code"] == "needs_approval", r)
code, r = apply(plan)
left = [get("creditNotes", n["sourceId"])["remainingAmount"] for n in notes] + [get("invoices", i["sourceId"])["outstanding"] for i in (older, newer)]
check("credits: applied once each though every answer was lost, and verified", code == 0 and r["verified"] and left == ["0.00", "30.05", "0.00", "0.00"], [r, left])
before = Lossy.writes
code, r = apply(plan)
check("applying it again sends nothing", code == 6 and Lossy.writes == before, r)

time_client, project = client("Hours"), None
project = make("projects", title=f"{TAG} Site", clientSourceId=time_client, projectType="hourly_rate", billingMethod="project_rate", rateAmount=100)["sourceId"]
entries = [make("timeEntries", clientSourceId=time_client, projectSourceId=project, startedAt=f"2026-11-0{d}T15:00:00", duration=5400, billable=True, isLogged=True, note=f"Day {d}") for d in (3, 4)]
cost = make("expenses", clientSourceId=time_client, amount=45.5, currencyCode="USD", date="2026-11-05", vendor=f"{TAG} Print", billable=True)
cost_only = client("Costs")
make("expenses", clientSourceId=cost_only, amount=12.34, currencyCode="USD", date="2026-11-05", vendor=f"{TAG} Courier", billable=True)
count = len(rows("invoices"))
plans = [run("invoice", "prepare", f"{TAG} {n}", "--month", "2026-11")[1] for n in ("Hours", "Costs")]
check("invoice: the plan has the right totals", [p["steps"][0]["amount"] for p in plans] == ["345.5", "12.34"] or [float(p["steps"][0]["amount"]) for p in plans] == [345.5, 12.34], plans)
stale = plans[0]
results = [apply(p) for p in plans]
check("invoice: one each though the answers were lost, totals verified", all(c == 0 and r["verified"] and r["recovered"] == 1 for c, r in results) and len(rows("invoices")) == count + 2, results)

pay_client = client("Bakery")
# Amounts of this run's own: an earlier run's lines would otherwise fit too.
one, two, both = (random.randrange(10_000, 900_000) / 100 for _ in range(3))
pays = [make("payments", invoiceSourceId=invoice(pay_client, a, "2026-10-01")["sourceId"], amount=a, date="2026-10-05", type="Bank Transfer", currencyCode="USD") for a in (one, two)]
twin = [make("payments", invoiceSourceId=invoice(pay_client, both, "2026-10-01")["sourceId"], amount=both, date="2026-10-05", type="Bank Transfer", currencyCode="USD") for _ in range(2)]
csv = f"Date,Description,Amount\n2026-10-06,{TAG} BAKERY ACH,{one}\n2026-10-06,{TAG} BAKERY ACH,{two}\n2026-10-06,{TAG} BAKERY ACH,{both}\n2026-10-07,{TAG} RENT,-5.55\n"
bank = api("POST", "/api/banking/import-statement", {"content": csv, "filename": "bank.csv", "institutionName": f"{TAG} Bank", "accountName": "Checking", "autoConvertExpenses": False})
lines = {t["amount"]: t["id"] for t in bank["transactions"]}
code, plan = run("reconcile", "--month", "2026-10")
mine = [s for s in plan["steps"] if TAG in s["title"]]
check("reconcile: takes the clear matches and leaves the payment that fits twice", len(mine) == 2 and any(TAG in l and "equally well" in l for l in plan["left_out"]), plan)
if len(mine) != len(plan["steps"]):
    sys.exit("stopped: the site has bank lines of its own for 2026-10, and this test changes only its own")
code, r = apply(plan)
matched = [api("GET", f"/api/banking/transactions/{urllib.parse.quote(i, safe='')}/match")["transaction"]["match"] for i in lines.values()]
check("reconcile: both matched to the right payment, verified", code == 0 and r["verified"] and sorted(m["sourceId"] for m in matched if m) == sorted(p["sourceId"] for p in pays), [r, matched])

# ---- the books change between review and apply ----

shaky = client("Shaky")
inv = invoice(shaky, 50, "2026-10-01")
make("creditNotes", clientSourceId=shaky, amount=50, currencyCode="USD", date="2026-08-01")
_, plan = run("credits", "apply", f"{TAG} Shaky")
make("payments", invoiceSourceId=inv["sourceId"], amount=20, date="2026-10-05", type="Cash", currencyCode="USD")
before = Lossy.writes
code, r = apply(plan)
check("a changed balance stops the plan before anything is sent", code == 6 and r["error"]["code"] == "stale" and Lossy.writes == before, r)
more = client("More hours")
p2 = make("projects", title=f"{TAG} App", clientSourceId=more, projectType="hourly_rate", billingMethod="project_rate", rateAmount=100)["sourceId"]
log = lambda d: make("timeEntries", clientSourceId=more, projectSourceId=p2, startedAt=f"2026-11-0{d}T15:00:00", duration=3600, billable=True, isLogged=True, note=f"Day {d}")
log(3)
_, plan = run("invoice", "prepare", f"{TAG} More", "--month", "2026-11")
log(4)
count = len(rows("invoices"))
code, r = apply(plan)
check("time logged after the review stops the invoice", code == 6 and len(rows("invoices")) == count, r)

# ---- a batch, stopped in the middle and finished ----

Lossy.lose = False
batch = [{"create": "clients", "as": "c", "with": {"organization": f"{TAG} Batch"}}]
for n in range(6):
    batch += [{"create": "invoices", "as": f"i{n}", "with": {"client": "@c", "createDate": f"2026-0{n + 1}-01", "lines": [{"name": f"Month {n + 1}", "qty": 1, "unitCost": 10 + n}]}},
              {"do": "mark_sent", "on": "invoices", "id": f"@i{n}"},
              {"create": "payments", "with": {"invoice": f"@i{n}", "amount": 5, "date": "2026-10-02", "type": "Cash"}},
              {"create": "expenses", "with": {"vendor": f"{TAG} Shop {n}", "amount": 3 + n, "date": "2026-10-02", "currencyCode": "USD"}}]
text = "\n".join(map(json.dumps, batch))
code, plan = run("batch", "-", stdin=text)
check("batch: planned", code == 0 and len(plan["steps"]) == 25, plan)
Lossy.lose, Lossy.slow = True, 0.05
p = subprocess.Popen([CLI, "plan", "apply", plan["id"], "--approve", plan["code"]], env=env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
start = Lossy.writes
while Lossy.writes < start + 12 and p.poll() is None:
    time.sleep(0.01)
p.send_signal(signal.SIGKILL)
p.wait()
Lossy.slow = 0
time.sleep(0.5)
code, shown = run("plan", "show", plan["id"])
check("batch: killed in the middle", shown.get("state") in ("unknown", "unfinished"), shown)
code, r = run("plan", "apply", plan["id"])
bc = [c for c in rows("clients") if c["organization"] == f"{TAG} Batch"]
bi = [i for i in rows("invoices") if bc and i["clientSourceId"] == bc[0]["sourceId"]]
be = [e for e in rows("expenses") if (e["vendor"] or "").startswith(f"{TAG} Shop")]
sound = len(bc) == 1 and len(bi) == 6 and len(be) == 6 and all(i["paidAmount"] == "5.00" for i in bi)
check("batch: finished with every record exactly once", code == 0 and r["verified"] and sound, [r, len(bc), len(bi), len(be), [i["paidAmount"] for i in bi]])
bi.sort(key=lambda i: i["createDate"])
check("batch: invoice numbers follow the file", [i["invoiceNumber"] for i in bi] == sorted(i["invoiceNumber"] for i in bi), [i["invoiceNumber"] for i in bi])
for bad, why in [({"create": "invoices", "with": {"client": "@nobody"}}, "nobody"), ({"create": "clients", "with": {"organisation": "x"}}, "organization"), ({"creat": "x"}, "creat")]:
    code, r = run("batch", "-", stdin=json.dumps(bad))
    check(f"batch: a mistake is named before anything is sent ({why})", code == 2 and why in json.dumps(r), r)

# ---- rules ----

before = Lossy.writes
for args in [("create", "clients", "organization=x"), ("--read-only", "plan", "apply", plan["id"])]:
    code, r = run(*args, BOSBOOKS_READ_ONLY="1")
    check(f"read-only refuses {args[0]}", code in (5, 6) and Lossy.writes == before, r)
port = proxy.server_port


def rules(home, policy):
    os.makedirs(f"{TMP.name}/{home}", exist_ok=True)
    with open(f"{TMP.name}/{home}/config.json", "w") as f:
        json.dump({"current": "t", "profiles": {"t": {"url": f"http://127.0.0.1:{port}", "policy": policy}}}, f)


rules("limit", {"max_amount": {"USD": "100"}})
exp = lambda amount, cur="USD": ("create", "expenses", f"vendor={TAG} Limit", f"amount={amount}", "date=2026-12-01", f"currencyCode={cur}")
before = Lossy.writes
tries = [exp("100.01"), exp("1", "EUR"), ("create", "expenses", f"vendor={TAG} Limit", "date=2026-12-01"), ("create", "invoices", f"clientSourceId={acme}", 'lines:=[{"name":"x","qty":3,"unitCost":50}]'),
         ("call", "payments.refund", f"sourceId={pays[0]['sourceId']}"), ("do", "convert_to_invoice", "estimates", "id:1"), ("delete", "payments", f"id:{pays[0]['sourceId']}")]
for a in tries:
    code, r = run(*a, home="limit")
    check(f"over the limit: {' '.join(a[:3])[:60]}", code == 5 and r["error"]["code"] == "over_limit", r)
check("nothing over the limit was sent", Lossy.writes == before)
code, r = run(*exp("100"), home="limit")
check("an amount at the limit goes through", code == 0, r)
code, r = run("policy", "--max", "USD=5000", home="limit")
check("raising a limit needs a person", code == 5, r)
code, r = run("policy", "--max", "USD=50", home="limit")
check("lowering one doesn't", code == 0 and "50" in r["limits"], r)
rules("human", {"approval": "human"})
code, r = run("create", "clients", f"organization={TAG} Human", home="human")
check("with human approval, even one change needs a person", code == 5 and r["error"]["code"] == "needs_person", r)

# ---- names, versions, deletes ----

code, r = run("get", "invoices", older["invoiceNumber"].lstrip("0"), direct=True)
check("a number with its zeros left out", code in (0, 4) and (code == 0 and r["sourceId"] == older["sourceId"] or r["error"]["code"] == "ambiguous"), r)
code, r = run("get", "client", f"{TAG}")
check("an unclear name is refused with the choices", code == 4 and r["error"]["code"] == "ambiguous", r)
code, r = run("update", "clients", f"{TAG} Acme", "note=Hello")
check("update by name, answer lost", code == 0 and get("clients", acme)["note"] == "Hello", r)
code, r = run("delete", "expenses", f"id:{cost_only}x")
check("deleting what isn't there says so", code == 4, r)
gone = make("expenses", amount=1, currencyCode="USD", date="2026-12-01", vendor=f"{TAG} Gone")["sourceId"]
code, r = run("delete", "expenses", f"id:{gone}")
check("delete, answer lost", code == 0 and not any(e["sourceId"] == gone for e in rows("expenses")), r)
code, r = run("audit")
check("audit reads the books", code == 0 and any("overdue" in f["check"] for f in r), r)
# An archived invoice is still owed: BosBooks counts it in its totals and leaves it out of its list.
filed = invoice(client("Filed away"), 33, "2026-01-05")
api("POST", f"/api/resources/invoices/{filed['sourceId']}/actions/archive", {})
late = next(f for f in run("audit")[1] if f["check"] == "overdue invoices")["totals"]["USD"]
says = next(s for s in run("status")[1] if s["currency"] == "USD")["overdue"]
check("audit and BosBooks agree on what is overdue, archived invoices included", float(late) == float(says), (late, says))
pdf = f"{TMP.name}/x.pdf"
code, r = run("pdf", "invoice", f"id:{older['sourceId']}", "-o", pdf)
check("pdf", code == 0 and open(pdf, "rb").read(5) == b"%PDF-", r)

# Over 10 MB BosBooks takes a project file only as the raw body.
big, back = f"{TMP.name}/Übergabe & plan.txt", f"{TMP.name}/back.txt"
with open(big, "w") as f:
    f.write("Made-up line for a big file.\n" * 400_000)
code, r = run("call", "projects.files.post", f"sourceId={project}", f"file=@{big}", direct=True)
check("an 11 MB project file goes up under its own name", code == 0 and r["filename"] == "Übergabe & plan.txt", r)
code, _ = run("call", "attachments.locate", f"sourceId={project}", f"fileSourceId={r.get('fileSourceId')}", "-o", back, direct=True)
check("and comes back the same", code == 0 and open(big, "rb").read() == open(back, "rb").read())

print(f"\n{'FAILED: ' + '; '.join(fails) if fails else 'All passed.'}")
sys.exit(bool(fails))

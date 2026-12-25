//! HTTP to one BosBooks install. The one question every write must answer is "can this have
//! happened?", so every failure says so (`maybe_applied`).

use crate::fail::{Exit, Fail, Res};
use serde_json::Value;
use std::io::Read;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

pub struct Api {
    agent: ureq::Agent,
    pub base: String,
    token: Option<String>,
    pub business: Option<String>,
    pub read_only: bool,
    pub verbose: bool,
    /// Ask for documents as PDF; the server sends a web page otherwise.
    pub pdf: bool,
    /// The server's clock at its last answer (Unix seconds).
    clock: std::sync::atomic::AtomicI64,
}

pub struct Answer {
    pub content_type: String,
    pub filename: Option<String>,
    pub bytes: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> Res<Value> {
        if self.bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.bytes).map_err(|_| {
            Fail::new(Exit::Server, "not_json", format!("the server answered with {} instead of JSON", self.content_type))
                .hint("Check the address: a sign-in page or proxy may be answering for BosBooks.")
        })
    }
}

pub type Query = Vec<(String, String)>;

/// `POST /api/x` bodies.
pub enum Body<'a> {
    None,
    Json(&'a Value),
    File { path: &'a str, fields: Query },
}

/// The largest answer kept in memory (a full backup or export).
const MAX_ANSWER: u64 = 2 * 1024 * 1024 * 1024;

/// Long enough for 50 MB on a slow connection.
const UPLOAD_TIME: Duration = Duration::from_secs(900);

/// Percent-encodes one path segment or query value.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `https://host[:port]`, or why not. Plain http only reaches this computer, because the token
/// would otherwise cross the network readable.
pub fn clean_base(url: &str) -> Res<String> {
    let url = url.trim().trim_end_matches('/');
    let bad = |m: &str| Fail::new(Exit::Usage, "bad_url", format!("{url}: {m}"));
    let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("the address must start with https://"))?;
    if rest.contains('@') || rest.contains('?') || rest.contains('#') || rest.contains('/') || rest.is_empty() {
        return Err(bad("use only the address of the install, such as https://books.example.com"));
    }
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => rest.split(':').next().unwrap_or(""),
    };
    match scheme {
        "https" => Ok(url.to_string()),
        "http" if matches!(host, "localhost" | "127.0.0.1" | "::1") => Ok(url.to_string()),
        "http" => Err(bad("plain http would send your token unencrypted; use https")),
        _ => Err(bad("only https addresses work")),
    }
}

impl Api {
    pub fn new(base: &str, token: Option<String>, business: Option<String>) -> Res<Api> {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirect would carry the token somewhere it wasn't meant for.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(120)))
            .user_agent(concat!("bosbooks-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Ok(Api { agent, base: clean_base(base)?, token, business, read_only: false, verbose: false, pdf: false, clock: Default::default() })
    }

    pub fn get(&self, path: &str) -> Res<Value> {
        self.send("GET", path, &vec![], Body::None)?.json()
    }

    /// Asks for the time only when no answer has said it yet.
    pub fn server_time(&self) -> Res<i64> {
        let known = || Some(self.clock.load(Relaxed)).filter(|t| *t > 0);
        if known().is_none() {
            self.get("/api/health")?;
        }
        known().ok_or_else(|| Fail::new(Exit::Server, "no_clock", "the server's answers carry no date"))
    }

    pub fn get_q(&self, path: &str, query: &[(&str, &str)]) -> Res<Value> {
        let q = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.send("GET", path, &q, Body::None)?.json()
    }

    /// A POST that only reads (a preview). Read-only mode allows it; a read-only token does not.
    pub fn preview(&self, path: &str, body: &Value) -> Res<Value> {
        self.exchange("POST", path, &vec![], Body::Json(body), true)?.json()
    }

    pub fn send(&self, method: &str, path: &str, query: &Query, body: Body) -> Res<Answer> {
        self.exchange(method, path, query, body, method == "GET")
    }

    fn exchange(&self, method: &str, path: &str, query: &Query, body: Body, reads: bool) -> Res<Answer> {
        if self.read_only && !reads {
            return Err(Fail::new(Exit::Refused, "read_only", format!("read-only mode: {method} {path} was not sent")));
        }
        let mut url = format!("{}{path}", self.base);
        for (i, (k, v)) in query.iter().enumerate() {
            url.push(if i == 0 { '?' } else { '&' });
            url.push_str(&format!("{}={}", encode(k), encode(v)));
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = self.once(method, &url, &body, reads);
            let wait = match &result {
                Ok(_) => None,
                Err((_, retry)) => *retry,
            };
            match (result, wait) {
                (Err((_, _)), Some(wait)) if attempt < 4 => {
                    std::thread::sleep(wait.max(Duration::from_millis(200 * attempt)));
                }
                (result, _) => return result.map_err(|(f, _)| f),
            }
        }
    }

    /// One try. The Duration says it is safe to try again: a read, or a write the server refused
    /// before running it (429).
    #[allow(clippy::type_complexity)]
    fn once(&self, method: &str, url: &str, body: &Body, reads: bool) -> Result<Answer, (Fail, Option<Duration>)> {
        let started = std::time::Instant::now();
        let mut req = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("Accept", if self.pdf { "application/pdf, application/json" } else { "application/json, */*" });
        if let Some(t) = &self.token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        if let Some(b) = &self.business {
            req = req.header("X-BosBooks-Business", b);
        }
        let stop = |f: Fail| (f, None);
        let built = |e: ureq::http::Error| (Fail::new(Exit::Usage, "bad_request", e.to_string()), None);
        let sent = match body {
            Body::None if method == "GET" || method == "DELETE" => self.agent.run(req.body(()).map_err(built)?),
            Body::None => self.agent.run(req.header("Content-Type", "application/json").body("{}".to_string()).map_err(built)?),
            Body::Json(v) => self.agent.run(req.header("Content-Type", "application/json").body(v.to_string()).map_err(built)?),
            // Project files may be up to 50 MB, which BosBooks takes only as the raw body.
            Body::File { path, .. } if url.split('?').next().is_some_and(|u| u.contains("/projects/") && u.ends_with("/files")) => {
                let cant = |e: std::io::Error| stop(Fail::new(Exit::Usage, "file", format!("can't read {path}: {e}")));
                let file = std::fs::File::open(path).map_err(cant)?;
                let name = std::path::Path::new(path).file_name().unwrap_or_default().to_string_lossy();
                let req =
                    req.header("Content-Type", "application/octet-stream").header("X-Filename", encode(&name)).body(file).map_err(built)?;
                self.agent.run(self.agent.configure_request(req).timeout_global(Some(UPLOAD_TIME)).build())
            }
            Body::File { path, fields } => {
                let mut form = ureq::unversioned::multipart::Form::new();
                for (k, v) in fields {
                    form = form.text(k, v);
                }
                form = form.file("file", path).map_err(|e| stop(Fail::new(Exit::Usage, "file", format!("can't read {path}: {e}"))))?;
                let mut post = self.agent.post(url).config().timeout_global(Some(UPLOAD_TIME)).build().header("Accept", "application/json");
                if let Some(t) = &self.token {
                    post = post.header("Authorization", format!("Bearer {t}"));
                }
                if let Some(b) = &self.business {
                    post = post.header("X-BosBooks-Business", b);
                }
                post.send(form)
            }
        };
        let mut res = match sent {
            Ok(r) => r,
            Err(e) => {
                let never_sent = never_sent(&e);
                let mut f = Fail::new(Exit::Network, "network", format!("{method} {}: {e}", self.short(url)));
                f.maybe_applied = !reads && !never_sent;
                return Err((f, (reads || never_sent).then_some(Duration::from_millis(200))));
            }
        };
        let status = res.status().as_u16();
        let header = |n: &str| res.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        let content_type = header("content-type").unwrap_or_default();
        if let Some(t) = header("date").and_then(|d| jiff::fmt::rfc2822::parse(&d).ok()) {
            self.clock.store(t.timestamp().as_second(), Relaxed);
        }
        let retry_after = header("retry-after").and_then(|s| s.parse::<u64>().ok());
        let filename =
            header("content-disposition").and_then(|d| d.split("filename=\"").nth(1).and_then(|r| r.split('"').next()).map(str::to_string));
        let mut bytes = Vec::new();
        if let Err(e) = res.body_mut().as_reader().take(MAX_ANSWER).read_to_end(&mut bytes) {
            // The server answered and the answer was cut off: a write has most likely happened.
            let mut f = Fail::new(Exit::Network, "network", format!("the answer was cut off: {e}"));
            f.maybe_applied = !reads;
            return Err((f, reads.then_some(Duration::from_millis(200))));
        }
        if self.verbose {
            eprintln!("{method} {} → {status} in {} ms, {} bytes", self.short(url), started.elapsed().as_millis(), bytes.len());
        }
        if (200..300).contains(&status) {
            return Ok(Answer { content_type, filename, bytes });
        }
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let said = json["error"].as_str().or(json["message"].as_str()).map(str::to_string);
        let known = said.is_some();
        let message = said.unwrap_or_else(|| format!("the server answered {status}"));
        let mut f = Fail::new(Exit::of_status(status), "server", message);
        f.status = Some(status);
        f.details = Box::new(json);
        // 5xx: the work may be done and only the answer lost. A JSON 503 is BosBooks saying a
        // feature isn't set up, before it does anything.
        f.maybe_applied = !reads && status >= 500 && !(status == 503 && known);
        if status == 401 {
            f = f.hint("Sign in again with: bosbooks login <address>");
        } else if (300..400).contains(&status) {
            f = f.hint("The address redirects. Sign in with the address it redirects to.");
        }
        let again = status == 429 || (reads && matches!(status, 502..=504));
        let wait = retry_after.map_or(Duration::from_millis(300), Duration::from_secs);
        Err((f, (again && wait <= Duration::from_secs(20)).then_some(wait)))
    }

    /// The address without the host, for messages.
    fn short<'a>(&self, url: &'a str) -> &'a str {
        let path = url.strip_prefix(&self.base).unwrap_or(url);
        path.split('?').next().unwrap_or(path)
    }
}

/// True when the request can't have reached the server. Anything doubtful is false.
fn never_sent(e: &ureq::Error) -> bool {
    use ureq::Error as E;
    match e {
        E::HostNotFound | E::ConnectionFailed | E::BadUri(_) | E::Tls(_) | E::Rustls(_) => true,
        E::Timeout(t) => matches!(t, ureq::Timeout::Resolve | ureq::Timeout::Connect),
        E::Io(io) => io.kind() == std::io::ErrorKind::ConnectionRefused,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_addresses() {
        assert_eq!(clean_base("https://books.example.com/").unwrap(), "https://books.example.com");
        assert!(clean_base("http://localhost:5173").is_ok());
        assert!(clean_base("http://[::1]:5173").is_ok());
        for bad in [
            "http://books.example.com",
            "http://localhost.example.com",
            "http://localhost@evil.example",
            "https://user:pw@books.example.com",
            "https://books.example.com/app",
            "ftp://x",
            "books.example.com",
        ] {
            assert!(clean_base(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn encodes_segments() {
        assert_eq!(encode("a/b c&é"), "a%2Fb%20c%26%C3%A9");
    }
}

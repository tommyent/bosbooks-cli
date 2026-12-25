//! One error type, with a fixed exit code and, where there is one, the next thing to do.

use serde_json::{Value, json};

pub type Res<T> = Result<T, Fail>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Other = 1,
    Usage = 2,
    Auth = 3,
    /// No such record, or a name that fits several.
    NotFound = 4,
    /// A rule said no: read-only, an amount limit, a missing approval.
    Refused = 5,
    /// The books changed since they were read.
    Conflict = 6,
    Server = 7,
    /// Couldn't reach the server, or can't tell whether a change was made.
    Network = 8,
}

impl Exit {
    pub fn of_status(status: u16) -> Exit {
        match status {
            400 | 413 | 415 | 422 => Exit::Usage,
            401 | 403 => Exit::Auth,
            404 | 410 => Exit::NotFound,
            409 | 412 => Exit::Conflict,
            _ => Exit::Server,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Fail {
    pub exit: Exit,
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    pub status: Option<u16>,
    pub details: Box<Value>,
    /// A write whose outcome isn't known: it must not be sent again before checking.
    pub maybe_applied: bool,
}

impl Fail {
    pub fn new(exit: Exit, code: &'static str, message: impl Into<String>) -> Fail {
        Fail { exit, code, message: message.into(), hint: None, status: None, details: Box::new(Value::Null), maybe_applied: false }
    }
    pub fn usage(message: impl Into<String>) -> Fail {
        Fail::new(Exit::Usage, "usage", message)
    }
    pub fn hint(mut self, hint: impl Into<String>) -> Fail {
        self.hint = Some(hint.into());
        self
    }

    pub fn json(&self) -> Value {
        let mut e = json!({ "code": self.code, "exit": self.exit as u8, "message": self.message });
        if let Some(h) = &self.hint {
            e["hint"] = json!(h);
        }
        if let Some(s) = self.status {
            e["status"] = json!(s);
        }
        if self.maybe_applied {
            e["maybeApplied"] = json!(true);
        }
        // What the server added beside its message (`code`, `alreadyBilled` …).
        if let Value::Object(d) = &*self.details {
            let extra: serde_json::Map<_, _> =
                d.iter().filter(|(k, _)| *k != "ok" && *k != "error").map(|(k, v)| (k.clone(), v.clone())).collect();
            if !extra.is_empty() {
                e["details"] = Value::Object(extra);
            }
        }
        json!({ "error": e })
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Fail {
        Fail::new(Exit::Other, "io", e.to_string())
    }
}

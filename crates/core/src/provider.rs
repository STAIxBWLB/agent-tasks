//! The gws-backed provider. Selected only by `task_management.provider: gws`
//! with an absolute `gws_binary`. It drives the configured Google Workspace
//! CLI with the argument shape the desktop uses (Maru 6c66d26,
//! src-tauri/src/today_outbox.rs `gws_args`), bounds every call with a
//! timeout and keeps its receipts in a local file under the workspace lock.
//!
//! Nothing from the client's stdout or stderr is copied into records,
//! reports or errors: it can carry tokens, account names or task content.
//! Only a fixed outcome class and the exit code are recorded.
use crate::storage::atomic;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) const RECEIPTS: &str = ".maru/today/gws-receipts.json";
const SCHEMA: &str = "atask.gws-receipts.v1";
pub(crate) const DEFAULT_TIMEOUT: u64 = 30;
pub(crate) const MAX_TIMEOUT: u64 = 300;

/// How one provider call ended, mapped onto the outbox's recognized states.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Called {
    /// The provider confirmed the effect. Carries the remote ID.
    Done(String),
    /// Not settled. `status` and `error` are written to the record as is.
    /// `previous attempt failed` is the recognized no-effect value that an
    /// explicit `google retry` may release. A `provider_outcome_unknown:`
    /// error keeps the record held until a person reconciles it.
    Failed { status: &'static str, error: String },
}

/// The recognized no-effect value (see outbox.rs `uncertain`).
pub(crate) const NO_EFFECT: &str = "previous attempt failed";
const UNKNOWN: &str = "provider_outcome_unknown:";
/// Not recognized on purpose: replaying cannot fix a missing remote object,
/// so the record stays held for a person instead of retrying.
const NOT_FOUND: &str = "provider_rejected_not_found: the remote object or list does not exist. Inspect it with google status and reconcile the note";

pub(crate) struct Gws {
    bin: PathBuf,
    timeout: Duration,
    file: PathBuf,
    receipts: BTreeMap<String, Value>,
}

impl Gws {
    pub(crate) fn open(bin: &str, timeout: Option<u64>, file: PathBuf) -> Result<Self> {
        let bin = PathBuf::from(bin);
        ensure!(
            bin.is_absolute() && bin.is_file(),
            "task_management.gws_binary must be an absolute path to an executable file when provider is gws"
        );
        let secs = timeout.unwrap_or(DEFAULT_TIMEOUT);
        ensure!(
            (1..=MAX_TIMEOUT).contains(&secs),
            "task_management.gws_timeout_seconds must be between 1 and {MAX_TIMEOUT}"
        );
        let receipts = match fs::read(&file) {
            Ok(raw) => {
                let v: Value = serde_json::from_slice(&raw).context(
                    "invalid gws receipt file. Restore .maru/today/gws-receipts.json from backup before replay",
                )?;
                ensure!(
                    v["schema"] == SCHEMA && v["receipts"].is_object(),
                    "unknown gws receipt schema. Restore .maru/today/gws-receipts.json before replay"
                );
                serde_json::from_value(v["receipts"].clone())?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                return Err(e).context(
                    "cannot read .maru/today/gws-receipts.json. Check its permissions before replay",
                );
            }
        };
        Ok(Self {
            bin,
            timeout: Duration::from_secs(secs),
            file,
            receipts,
        })
    }

    pub(crate) fn receipt(&self, id: &str) -> Option<&Value> {
        self.receipts.get(id)
    }

    pub(crate) fn save(&self) -> Result<()> {
        atomic(
            &self.file,
            &serde_json::to_vec_pretty(&json!({"schema":SCHEMA,"receipts":self.receipts}))?,
            !self.file.exists(),
        )
        .context("cannot persist the gws receipt. The call may have taken effect: reconcile before replay")
    }

    /// Run one call. A confirmed effect is recorded in memory together with
    /// its intent; the caller saves it before settling anything locally.
    pub(crate) fn call(&mut self, record: &Value, intent: String) -> Called {
        let key = record["id"].as_str().unwrap().to_owned();
        let existing = record["googleTaskId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let outcome = self.run(&args(record));
        let called = match outcome {
            Run::Spawn => Called::Failed {
                status: "retryNeeded",
                error: NO_EFFECT.into(),
            },
            Run::Timeout => unknown(format!(
                "gws did not finish within {}s and was stopped",
                self.timeout.as_secs()
            )),
            Run::Exit {
                code: Some(0),
                stdout,
                ..
            } => {
                if existing.is_empty() {
                    match created_id(&stdout) {
                        Some(id) => Called::Done(id),
                        None => unknown("gws succeeded without a readable result ID".into()),
                    }
                } else {
                    Called::Done(existing)
                }
            }
            Run::Exit {
                code,
                stdout,
                stderr,
            } => classify(code, &[stdout.as_slice(), stderr.as_slice()].concat()),
        };
        if let Called::Done(id) = &called {
            self.receipts
                .insert(key, json!({"intent":intent,"result":id}));
        }
        called
    }

    fn run(&self, args: &[String]) -> Run {
        let Ok(mut child) = Command::new(&self.bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return Run::Spawn;
        };
        // Drain both pipes so a chatty client cannot block on a full pipe.
        let mut readers = [
            child.stdout.take().map(drain),
            child.stderr.take().map(drain),
        ];
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        // A killed client can leave grandchildren holding the pipes. Do not
        // wait for them: the timeout bounds the whole call.
        let Some(status) = status else {
            return Run::Timeout;
        };
        // A descendant can keep a pipe open after gws exits. The same
        // deadline bounds collecting its output.
        while readers.iter().flatten().any(|h| !h.is_finished()) {
            if Instant::now() >= deadline {
                return Run::Timeout;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let [stdout, stderr] = readers.each_mut().map(|reader| {
            reader
                .take()
                .and_then(|handle| handle.join().ok())
                .unwrap_or_default()
        });
        Run::Exit {
            code: status.code(),
            stdout,
            stderr,
        }
    }
}

enum Run {
    Spawn,
    Timeout,
    Exit {
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn unknown(detail: String) -> Called {
    Called::Failed {
        status: "authBlocked",
        error: format!("{UNKNOWN} {detail}. Check the provider for this record before replay"),
    }
}

// Only definite rejections count as no effect. Anything else, including a
// signal or a server error, may have been applied and stays held.
fn classify(code: Option<i32>, out: &[u8]) -> Called {
    let text = String::from_utf8_lossy(out).to_lowercase();
    let has = |needle: &str| text.contains(needle);
    let Some(code) = code else {
        return unknown("gws was terminated by a signal".into());
    };
    // A disabled API is a 403 that re-authenticating cannot fix.
    if has("accessnotconfigured") {
        return Called::Failed {
            status: "retryNeeded",
            error: NO_EFFECT.into(),
        };
    }
    if has("\"code\": 401")
        || has("\"code\":401")
        || has("\"code\": 403")
        || has("\"code\":403")
        || has("unauthenticated")
        || has("invalid_grant")
        || has("login required")
        || has("auth_required")
    {
        return Called::Failed {
            status: "authBlocked",
            error: NO_EFFECT.into(),
        };
    }
    // Same terms as the desktop's is_terminal_error.
    if has("404")
        || has("not found")
        || has("notfound")
        || has("\"code\": 410")
        || has("\"code\":410")
        || has("resource has been deleted")
    {
        return Called::Failed {
            status: "retryNeeded",
            error: NOT_FOUND.into(),
        };
    }
    if has("\"code\": 400") || has("\"code\":400") || has("invalid argument") {
        return Called::Failed {
            status: "retryNeeded",
            error: NO_EFFECT.into(),
        };
    }
    unknown(format!("gws exited with status {code}"))
}

fn created_id(out: &[u8]) -> Option<String> {
    let mut stream = serde_json::Deserializer::from_slice(out).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    value["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn s(v: &str) -> String {
    v.to_owned()
}

/// Same argument shape as the desktop's gws_args.
pub(crate) fn args(r: &Value) -> Vec<String> {
    let op = r["op"].as_str().unwrap_or_default();
    let id = r["googleTaskId"].as_str().unwrap_or_default();
    let mut a: Vec<String>;
    if op.starts_with("calendar") {
        let cal = r["calendarId"].as_str().unwrap_or_default();
        let c = &r["calendar"];
        let body = json!({
            "summary": c["summary"],
            "start": {"dateTime": c["startIso"], "timeZone": c["timeZone"]},
            "end": {"dateTime": c["endIso"], "timeZone": c["timeZone"]},
        })
        .to_string();
        let target = json!({"calendarId": cal, "eventId": id}).to_string();
        a = match (op, id.is_empty()) {
            ("calendarUpsert", true) => vec![
                s("calendar"),
                s("events"),
                s("insert"),
                s("--params"),
                json!({"calendarId": cal}).to_string(),
                s("--json"),
                body,
            ],
            ("calendarUpsert", false) => vec![
                s("calendar"),
                s("events"),
                s("patch"),
                s("--params"),
                target,
                s("--json"),
                body,
            ],
            _ => vec![
                s("calendar"),
                s("events"),
                s("delete"),
                s("--params"),
                target,
            ],
        };
    } else {
        let list = r["googleTaskListId"]
            .as_str()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or("@default");
        let params = json!({"tasklist": list, "task": id}).to_string();
        let p = &r["payload"];
        let body = |clear: bool| {
            let mut b = json!({"title": p["title"], "notes": p["notes"]});
            match &p["due"] {
                Value::Null if clear => b["due"] = Value::Null,
                Value::Null => {}
                due => b["due"] = due.clone(),
            }
            b.to_string()
        };
        a =
            match (op, id.is_empty()) {
                ("upsert", true) => vec![
                    s("tasks"),
                    s("tasks"),
                    s("insert"),
                    s("--params"),
                    json!({"tasklist": list}).to_string(),
                    s("--json"),
                    body(false),
                ],
                ("upsert", false) => vec![
                    s("tasks"),
                    s("tasks"),
                    s("patch"),
                    s("--params"),
                    params,
                    s("--json"),
                    body(true),
                ],
                ("complete" | "reopen", _) => {
                    vec![
                s("tasks"), s("tasks"), s("update"), s("--params"), params,
                s("--json"),
                json!({"status": if op == "complete" { "completed" } else { "needsAction" }})
                    .to_string(),
            ]
                }
                _ => vec![s("tasks"), s("tasks"), s("delete"), s("--params"), params],
            };
    }
    a.extend([s("--format"), s("json")]);
    a
}

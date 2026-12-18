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

/// Recognized lastError values a gws call can leave (outbox.rs `uncertain`
/// accepts exactly these as "nothing was applied"; every other value holds):
///
/// - `NO_EFFECT`: the request was rejected before any change. A person fixes
///   the cause, then `google retry ID` releases it.
/// - `RATE_LIMITED`: a rate or quota limit refused the request. Nothing was
///   applied; `google retry ID` later releases it.
///
/// Deliberately unrecognized, so the record stays held for a person:
/// `provider_outcome_unknown:`, `NOT_FOUND` and `PERMISSION_DENIED`.
pub(crate) const NO_EFFECT: &str = "previous attempt failed";
pub(crate) const RATE_LIMITED: &str =
    "provider rate limited. Nothing was applied. Wait, then run google retry with this id";

/// Whether a lastError value is a recognized no-effect failure.
pub(crate) fn no_effect(error: &str) -> bool {
    matches!(error, NO_EFFECT | RATE_LIMITED)
}
const UNKNOWN: &str = "provider_outcome_unknown:";
/// Not recognized on purpose: replaying cannot fix a missing remote object,
/// so the record stays held for a person instead of retrying.
/// Not recognized on purpose: retrying cannot fix a missing permission.
const PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this event or calendar. Ask the calendar owner for edit access (\"Make changes to events\"), or for an event you do not organize, change it from the organizer's account. Then reconcile the record";
/// Tasks has no shared owner to ask: a denial means the gws login lacks the
/// Tasks write scope or the list is not the account's own.
const TASKS_PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this task list. Sign in to gws again granting the Google Tasks scope (https://www.googleapis.com/auth/tasks), and check googleTaskListId names one of the account's own lists. Then reconcile the record";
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

    pub(crate) fn stage(&mut self, id: &str, intent: String, result: &str) {
        self.receipts
            .insert(id.to_owned(), json!({"intent":intent,"result":result}));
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
            Run::Timeout { stopped: true } => unknown(format!(
                "gws did not finish within {}s and it and its child processes were stopped",
                self.timeout.as_secs()
            )),
            Run::Timeout { stopped: false } => unknown(format!(
                "gws did not finish within {}s and stopping its child processes could not be confirmed, so a client may still be running. Check for gws or node processes before any recovery",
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
            } => classify(
                code,
                &[stdout.as_slice(), stderr.as_slice()].concat(),
                record["op"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("calendar"),
            ),
        };
        if let Called::Done(id) = &called {
            self.receipts
                .insert(key, json!({"intent":intent,"result":id}));
        }
        called
    }

    fn run(&self, args: &[String]) -> Run {
        let mut command = Command::new(&self.bin);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The npm launcher runs the real client as its child. A group of its
        // own lets a timeout stop every process the call started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        // Start suspended so the job object holds the launcher before it can
        // run any code or start its client; resume only after assignment.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            windows_sys::Win32::System::Threading::CREATE_SUSPENDED,
        );
        // Ctrl-C reaches only the terminal's foreground group, which the
        // client left. Catch it for the call so the client group is stopped
        // too; the record already holds the unknown outcome on disk.
        #[cfg(unix)]
        let guard = interrupt::Guard::install();
        let Ok(mut child) = command.spawn() else {
            return Run::Spawn;
        };
        // Windows has no process groups to signal. The suspended launcher is
        // put in a kill-on-close job, which then tracks every descendant,
        // including ones that outlive the launcher. If that fails the
        // launcher never ran, so nothing was sent.
        #[cfg(windows)]
        let job = match job::Job::attach(&child) {
            Some(job) if job::resume(&child) => Some(job),
            other => {
                if let Some(job) = &other {
                    job.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
                return Run::Spawn;
            }
        };
        // Drain both pipes so a chatty client cannot block on a full pipe.
        let mut readers = [
            child.stdout.take().map(drain),
            child.stderr.take().map(drain),
        ];
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            #[cfg(unix)]
            if let Some(signal) = interrupt::pending() {
                kill_tree(&mut child);
                guard.reraise(signal);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => break None,
            }
        };
        // A killed client can leave grandchildren holding the pipes. Do not
        // wait for them: the timeout bounds the whole call.
        let Some(status) = status else {
            return Run::Timeout {
                stopped: kill_tree(
                    &mut child,
                    #[cfg(windows)]
                    &job,
                ),
            };
        };
        // A descendant can keep a pipe open after gws exits. The same
        // deadline bounds collecting its output.
        while readers.iter().flatten().any(|h| !h.is_finished()) {
            #[cfg(unix)]
            if let Some(signal) = interrupt::pending() {
                kill_tree(&mut child);
                guard.reraise(signal);
            }
            if Instant::now() >= deadline {
                return Run::Timeout {
                    stopped: kill_tree(
                        &mut child,
                        #[cfg(windows)]
                        &job,
                    ),
                };
            }
            thread::sleep(Duration::from_millis(20));
        }
        #[cfg(unix)]
        drop(guard);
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

/// Stop the client and everything it started, and report whether that is
/// confirmed. Unix signals the process group created at spawn through the
/// absolute `/bin/kill` (no PATH lookup), waits a bounded time for it and
/// checks that the group is gone. Windows terminates the job object.
fn kill_tree(child: &mut std::process::Child, #[cfg(windows)] job: &Option<job::Job>) -> bool {
    #[cfg(unix)]
    let stopped = {
        let group = format!("-{}", child.id());
        let signal = |args: &[&str]| {
            let Ok(mut helper) = Command::new("/bin/kill")
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return None;
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match helper.try_wait() {
                    Ok(Some(status)) => return Some(status.success()),
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    _ => {
                        let _ = helper.kill();
                        let _ = helper.wait();
                        return None;
                    }
                }
            }
        };
        let sent = signal(&["-KILL", "--", &group]) == Some(true);
        let _ = child.kill();
        let _ = child.wait();
        // `kill -0` on the group fails once no member is left.
        let deadline = Instant::now() + Duration::from_secs(2);
        sent && loop {
            match signal(&["-0", "--", &group]) {
                Some(false) => break true,
                Some(true) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => break false,
            }
        }
    };
    #[cfg(windows)]
    let stopped = {
        let stopped = job.as_ref().is_some_and(job::Job::terminate);
        let _ = child.kill();
        let _ = child.wait();
        stopped
    };
    #[cfg(not(any(unix, windows)))]
    let stopped = {
        let _ = child.kill();
        let _ = child.wait();
        false
    };
    stopped
}

#[cfg(unix)]
mod interrupt {
    //! SIGINT, SIGTERM and SIGHUP during one gws call. The handler only
    //! stores the signal number (async-signal-safe); the polling loop then
    //! stops the client group and re-delivers the signal with the previous
    //! disposition restored, so atask still ends as the user asked.
    use std::sync::atomic::{AtomicI32, Ordering};

    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    static PENDING: AtomicI32 = AtomicI32::new(0);

    extern "C" fn record(signal: libc::c_int) {
        PENDING.store(signal, Ordering::SeqCst);
    }

    pub(super) fn pending() -> Option<libc::c_int> {
        match PENDING.load(Ordering::SeqCst) {
            0 => None,
            signal => Some(signal),
        }
    }

    pub(super) struct Guard {
        previous: Vec<(libc::c_int, libc::sigaction)>,
    }

    impl Guard {
        pub(super) fn install() -> Self {
            PENDING.store(0, Ordering::SeqCst);
            let mut previous = Vec::new();
            for signal in SIGNALS {
                // SAFETY: sigaction with a zeroed, then filled struct and a
                // handler that only performs an atomic store.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = record as extern "C" fn(libc::c_int) as usize;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(signal, &action, &mut old) == 0 {
                        // A signal ignored before (nohup) stays ignored.
                        if old.sa_sigaction == libc::SIG_IGN {
                            libc::sigaction(signal, &old, std::ptr::null_mut());
                        } else {
                            previous.push((signal, old));
                        }
                    }
                }
            }
            Self { previous }
        }

        /// Restore the previous handlers and deliver `signal` again. Falls
        /// back to exiting with the shell's 128+N code if it returns.
        pub(super) fn reraise(self, signal: libc::c_int) -> ! {
            drop(self);
            // SAFETY: plain signal delivery to this process.
            unsafe {
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            for (signal, old) in &self.previous {
                // SAFETY: restoring the disposition saved at install.
                unsafe {
                    libc::sigaction(*signal, old, std::ptr::null_mut());
                }
            }
        }
    }
}

#[cfg(windows)]
mod job {
    //! A kill-on-close job object around one gws call. windows-sys is
    //! already in the build through tempfile; this only names it directly.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    };

    /// Resume the main thread of a child created with CREATE_SUSPENDED.
    /// std does not keep the thread handle, so find the process's only
    /// thread in a snapshot. False when it cannot be resumed.
    pub(super) fn resume(child: &std::process::Child) -> bool {
        let pid = child.id();
        // SAFETY: snapshot and thread handles are owned here and closed
        // before returning; THREADENTRY32 is sized as the API requires.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot.is_null() || snapshot as isize == -1 {
                return false;
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed = ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                    break;
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            resumed
        }
    }

    pub(super) struct Job(HANDLE);

    impl Job {
        /// None when the job cannot be set up; the timeout then reports the
        /// cleanup as unconfirmed.
        pub(super) fn attach(child: &std::process::Child) -> Option<Self> {
            // SAFETY: plain Win32 calls on handles this function owns or
            // borrows from a live Child; the job handle is closed on drop.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let job = Self(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let assigned = AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE);
                (set != 0 && assigned != 0).then_some(job)
            }
        }

        pub(super) fn terminate(&self) -> bool {
            // SAFETY: self.0 is a valid job handle until drop.
            unsafe { TerminateJobObject(self.0, 1) != 0 }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closing the handle this Job owns; kill-on-close stops
            // anything still in the job.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

enum Run {
    Spawn,
    Timeout {
        stopped: bool,
    },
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
fn classify(code: Option<i32>, out: &[u8], calendar: bool) -> Called {
    let text = String::from_utf8_lossy(out).to_lowercase();
    let has = |needle: &str| text.contains(needle);
    let Some(code) = code else {
        return unknown("gws was terminated by a signal".into());
    };
    // A structured server error may have been applied. It wins over any
    // other text in the output, so a stray warning cannot release it.
    if has("\"code\": 5") || has("\"code\":5") {
        return unknown(format!(
            "gws reported a server error and exited with status {code}"
        ));
    }
    // Classify a 403 by its reason first: only credential failures mean
    // re-authenticate. A disabled API is a 403 that signing in cannot fix.
    if has("accessnotconfigured") {
        return Called::Failed {
            status: "retryNeeded",
            error: NO_EFFECT.into(),
        };
    }
    if has("ratelimitexceeded")
        || has("userratelimitexceeded")
        || has("quotaexceeded")
        || has("\"code\": 429")
        || has("\"code\":429")
    {
        return Called::Failed {
            status: "retryNeeded",
            error: RATE_LIMITED.into(),
        };
    }
    if has("\"code\": 401")
        || has("\"code\":401")
        || has("unauthenticated")
        || has("invalid_grant")
        || has("invalid_credentials")
        || has("autherror")
        || has("login required")
        || has("auth_required")
    {
        return Called::Failed {
            status: "authBlocked",
            error: NO_EFFECT.into(),
        };
    }
    // Any other 403 (forbiddenForNonOrganizer, insufficientPermissions,
    // requiredAccessLevel, forbidden) is a permission the account lacks.
    if has("\"code\": 403") || has("\"code\":403") || has("forbidden") {
        return Called::Failed {
            status: "retryNeeded",
            error: if calendar {
                PERMISSION_DENIED.into()
            } else {
                TASKS_PERMISSION_DENIED.into()
            },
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

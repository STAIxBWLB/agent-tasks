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
    sync::{Arc, Mutex},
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
    /// A signal arrived before the client was started. Nothing was sent.
    NotSent,
}

/// Recognized lastError values a gws call can leave (outbox.rs `uncertain`
/// accepts exactly these as "nothing was applied"; every other value holds):
///
/// - `NO_EFFECT`: the request was rejected before any change. A person fixes
///   the cause, then `google retry ID` releases it.
/// - `RATE_LIMITED`, `API_DISABLED`, `SIGN_IN`, `NOT_STARTED`: the same, for a
///   cause with its own remedy. Nothing was applied; `google retry ID` later
///   releases it.
///
/// Deliberately unrecognized, so the record stays held for a person:
/// `provider_outcome_unknown:`, `NOT_FOUND` and `PERMISSION_DENIED`.
pub(crate) const NO_EFFECT: &str = "previous attempt failed";
pub(crate) const RATE_LIMITED: &str =
    "provider rate limited. Nothing was applied. Wait, then run google retry with this id";

const API_DISABLED: &str = "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project, wait a few minutes, then run google retry with this id";
const SIGN_IN: &str = "provider login expired. Nothing was applied. Sign in to gws again, then run google retry with this id";
const NOT_STARTED: &str = "gws could not be started. Nothing was applied. Check task_management.gws_binary, then run google retry with this id";

/// Whether a lastError value is a recognized no-effect failure.
pub(crate) fn no_effect(error: &str) -> bool {
    matches!(
        error,
        NO_EFFECT | RATE_LIMITED | API_DISABLED | SIGN_IN | NOT_STARTED
    )
}
/// In an unknown outcome: the client was not confirmed stopped, so recovery
/// starts by checking for it.
pub(crate) const STRAY: &str = "a client may still be running";
const UNKNOWN: &str = "provider_outcome_unknown:";
/// Not recognized on purpose: retrying cannot fix a missing permission.
const PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this event or calendar. Ask the calendar owner for edit access (\"Make changes to events\"), or for an event you do not organize, change it from the organizer's account. Then reconcile the record";
/// The login itself lacks the Calendar write scope, whoever owns the event.
const CALENDAR_SCOPE_DENIED: &str = "provider_permission_denied: the gws login may not write to Google Calendar. Sign in to gws again granting the Google Calendar scope (https://www.googleapis.com/auth/calendar), and check the account may edit this calendar. Then reconcile the record";
/// Tasks has no shared owner to ask: a denial means the gws login lacks the
/// Tasks write scope or the list is not the account's own.
const TASKS_PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this task list. Sign in to gws again granting the Google Tasks scope (https://www.googleapis.com/auth/tasks), and check googleTaskListId names one of the account's own lists. Then reconcile the record";
/// Not recognized on purpose: replaying cannot fix a missing remote object,
/// so the record stays held for a person instead of retrying.
const NOT_FOUND: &str = "provider_rejected_not_found: the remote object or list does not exist. Inspect it with google status and reconcile the note";

pub(crate) struct Gws {
    bin: PathBuf,
    timeout: Duration,
    file: PathBuf,
    receipts: BTreeMap<String, Value>,
    /// Installed by the first call and kept until the drain ends, so a
    /// signal during any call, its cleanup or the local saves after it is
    /// never lost. Dropping it delivers the signal.
    #[cfg(unix)]
    guard: Option<interrupt::Guard>,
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
            #[cfg(unix)]
            guard: None,
        })
    }

    /// Hold signals from here to the end of the drain. Call it before the
    /// marker of a call is saved, so that an interrupt between the two cannot
    /// leave a marker for a call that never started.
    pub(crate) fn arm(&mut self) {
        #[cfg(unix)]
        self.guard.get_or_insert_with(interrupt::Guard::install);
    }

    /// Whether a signal arrived since the first call. The drain must save
    /// what it knows and stop before dispatching anything else.
    pub(crate) fn interrupted(&self) -> bool {
        #[cfg(unix)]
        return self.guard.is_some() && interrupt::pending();
        #[cfg(not(unix))]
        false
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
        // Ctrl-C reaches only the terminal's foreground group, which the
        // client leaves. Catch it so the client group is stopped too; the
        // record already holds the unknown outcome on disk.
        self.arm();
        // The signal may have arrived while the caller saved its marker.
        if self.interrupted() {
            return Called::NotSent;
        }
        let outcome = self.run(&args(record));
        let called = match outcome {
            Run::Spawn => Called::Failed {
                status: "retryNeeded",
                error: NOT_STARTED.into(),
            },
            Run::Timeout { stopped, stdout } => {
                let cause = if self.interrupted() {
                    "gws was interrupted".to_owned()
                } else {
                    format!("gws did not finish within {}s", self.timeout.as_secs())
                };
                // The client succeeded and named the item, but a process it
                // left behind kept a pipe open. That ID proves the effect; a
                // bare success does not, since the call may have still been
                // running in the process that was stopped.
                match created_id(&stdout) {
                    Some(id) if existing.is_empty() || id == existing => Called::Done(id),
                    _ if stopped => unknown(format!(
                        "{cause} and it and its child processes were stopped"
                    )),
                    _ => unknown(format!(
                        "{cause} and stopping its child processes could not be confirmed, so {STRAY}. Check for gws or node processes before any recovery"
                    )),
                }
            }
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
                &[&stdout, &stderr],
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
                let _ = reap(&mut child);
                return Run::Spawn;
            }
        };
        // Drain both pipes so a chatty client cannot block on a full pipe.
        let readers = [
            child.stdout.take().map(drain),
            child.stderr.take().map(drain),
        ];
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            // Decide to stop before polling: a client that finished by then
            // is still read, so an interrupt that arrives with its result
            // does not discard that result.
            let stop = Instant::now() >= deadline || self.interrupted();
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if !stop => thread::sleep(Duration::from_millis(20)),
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
                stdout: Vec::new(),
            };
        };
        // A descendant can keep a pipe open after gws exits. The same
        // deadline bounds collecting its output, plus a moment to read what
        // the finished client already wrote.
        let mut last = None;
        while readers.iter().flatten().any(|(h, _)| !h.is_finished()) {
            let now = Instant::now();
            if (now >= deadline || self.interrupted())
                && now >= *last.get_or_insert(now + Duration::from_millis(500))
            {
                return Run::Timeout {
                    stopped: kill_tree(
                        &mut child,
                        #[cfg(windows)]
                        &job,
                    ),
                    stdout: if status.success() {
                        seen(&readers[0])
                    } else {
                        Vec::new()
                    },
                };
            }
            thread::sleep(Duration::from_millis(20));
        }
        Run::Exit {
            code: status.code(),
            stdout: seen(&readers[0]),
            stderr: seen(&readers[1]),
        }
    }
}

/// Stop the client and everything it started, and report whether that is
/// confirmed. Unix signals the process group created at spawn and checks
/// that it is gone. Windows terminates the job object.
fn kill_tree(child: &mut std::process::Child, #[cfg(windows)] job: &Option<job::Job>) -> bool {
    #[cfg(unix)]
    let stopped = {
        let group = -(child.id() as libc::pid_t);
        // SAFETY: plain signal delivery to the group this call created.
        let signal = |number| unsafe { libc::kill(group, number) } == 0;
        let sent = signal(libc::SIGKILL)
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        let _ = child.kill();
        let reaped = reap(child);
        // Signal 0 to the group fails once no member is left.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut left = signal(0);
        while left && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            left = signal(0);
        }
        sent && reaped && !left
    };
    #[cfg(windows)]
    let stopped = {
        let stopped = job.as_ref().is_some_and(job::Job::terminate);
        let _ = child.kill();
        reap(child) && stopped
    };
    #[cfg(not(any(unix, windows)))]
    let stopped = {
        let _ = child.kill();
        let _ = reap(child);
        false
    };
    stopped
}

/// Collect an exited process for at most two seconds. A process stuck in the
/// kernel stays unreaped rather than hanging the whole run.
fn wait_bounded(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => return None,
        }
    }
}

fn reap(child: &mut std::process::Child) -> bool {
    wait_bounded(child).is_some()
}

#[cfg(unix)]
mod interrupt {
    //! SIGINT, SIGTERM and SIGHUP from the first gws marker of a drain to
    //! its end. The handler only stores the signal number (async-signal-safe).
    //! The polling loop then stops the client group, the drain saves the
    //! outcome and stops, and dropping the guard re-delivers the signal with
    //! the previous disposition restored, so atask still ends as asked.
    use std::sync::atomic::{AtomicI32, Ordering};

    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    static PENDING: AtomicI32 = AtomicI32::new(0);

    extern "C" fn record(signal: libc::c_int) {
        PENDING.store(signal, Ordering::SeqCst);
    }

    pub(super) fn pending() -> bool {
        PENDING.load(Ordering::SeqCst) != 0
    }

    #[cfg(test)]
    pub(super) fn reset() {
        PENDING.store(0, Ordering::SeqCst);
    }

    pub(super) struct Guard {
        previous: Vec<(libc::c_int, libc::sigaction)>,
    }

    impl Guard {
        pub(super) fn install() -> Self {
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
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            for (signal, old) in &self.previous {
                // SAFETY: restoring the disposition saved at install.
                unsafe {
                    libc::sigaction(*signal, old, std::ptr::null_mut());
                }
            }
            let signal = PENDING.swap(0, Ordering::SeqCst);
            if signal != 0 {
                // SAFETY: plain signal delivery to this process.
                unsafe {
                    libc::raise(signal);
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
    /// `stdout` is what a client that exited with success had printed.
    Timeout {
        stopped: bool,
        stdout: Vec<u8>,
    },
    Exit {
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

type Reader = (thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>);

/// Collect a pipe where it can be read before the pipe closes.
fn drain(mut pipe: impl Read + Send + 'static) -> Reader {
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    let handle = thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(n) if n > 0 => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
    });
    (handle, out)
}

fn seen(reader: &Option<Reader>) -> Vec<u8> {
    reader
        .as_ref()
        .map(|(_, out)| out.lock().unwrap().clone())
        .unwrap_or_default()
}

fn unknown(detail: String) -> Called {
    Called::Failed {
        status: "authBlocked",
        error: format!("{UNKNOWN} {detail}. Check the provider for this record before replay"),
    }
}

/// Every `{"error": {...}}` object in one output stream, wherever it starts.
fn errors(out: &[u8]) -> Vec<Value> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(open) = out[at..].iter().position(|b| *b == b'{') {
        at += open;
        let mut stream = serde_json::Deserializer::from_slice(&out[at..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                at += stream.byte_offset();
                if value["error"].is_object() {
                    found.push(value["error"].clone());
                }
            }
            _ => at += 1,
        }
    }
    found
}

/// Only a structured rejection counts as no effect. gws prints every failure
/// as `{"error": {"code", "message", "reason"}}`; the API's own shape nests
/// reasons in `errors`. Loose text such as a warning proves nothing, so
/// anything else, including a signal or a server error, stays held.
fn classify(code: Option<i32>, streams: &[&[u8]], calendar: bool) -> Called {
    let Some(exit) = code else {
        return unknown("gws was terminated by a signal".into());
    };
    let errors: Vec<Value> = streams.iter().flat_map(|out| errors(out)).collect();
    let code = |e: &Value| e["code"].as_u64().unwrap_or(0);
    // A server error may have been applied, whatever else was printed.
    if errors.iter().any(|e| (500..600).contains(&code(e))) {
        return unknown(format!(
            "gws reported a server error and exited with status {exit}"
        ));
    }
    let failed = |status, error: &str| Called::Failed {
        status,
        error: error.into(),
    };
    // A result beside a failure contradicts it.
    if streams.iter().any(|out| created_id(out).is_some()) {
        return unknown(format!(
            "gws printed a result ID and exited with status {exit}"
        ));
    }
    let Some(error) = errors.first() else {
        // Plain-text 404s are held either way. Name the likelier cause, as
        // the desktop's is_terminal_error does.
        let text = String::from_utf8_lossy(&streams.concat()).to_lowercase();
        return if ["404", "not found", "notfound", "resource has been deleted"]
            .iter()
            .any(|t| text.contains(t))
        {
            failed("retryNeeded", NOT_FOUND)
        } else {
            unknown(format!("gws exited with status {exit}"))
        };
    };
    // Several errors that disagree prove no single rejection.
    let verdict = rejection(error, calendar);
    match verdict {
        Some((status, text)) if errors.iter().all(|e| rejection(e, calendar) == verdict) => {
            failed(status, text)
        }
        _ => unknown(format!("gws exited with status {exit}")),
    }
}

/// The status and lastError one structured error stands for, or None when it
/// does not say that the request was refused.
fn rejection(error: &Value, calendar: bool) -> Option<(&'static str, &'static str)> {
    let nested = error["errors"].as_array().into_iter().flatten();
    let reasons: Vec<&str> = std::iter::once(error)
        .chain(nested)
        .filter_map(|e| e["reason"].as_str())
        .collect();
    let reason = |names: &[&str]| reasons.iter().any(|r| names.contains(r));
    let message = error["message"].as_str().unwrap_or_default().to_lowercase();
    Some(match error["code"].as_u64()? {
        429 => ("retryNeeded", RATE_LIMITED),
        403 if reason(&[
            "rateLimitExceeded",
            "userRateLimitExceeded",
            "quotaExceeded",
            "dailyLimitExceeded",
        ]) =>
        {
            ("retryNeeded", RATE_LIMITED)
        }
        // A disabled API is a 403 that signing in cannot fix.
        403 if reason(&["accessNotConfigured"]) => ("retryNeeded", API_DISABLED),
        // Any other 403 is a permission the login or the account lacks.
        403 if !calendar => ("retryNeeded", TASKS_PERMISSION_DENIED),
        403 if reason(&["insufficientPermissions", "ACCESS_TOKEN_SCOPE_INSUFFICIENT"])
            || message.contains("insufficient authentication scopes") =>
        {
            ("retryNeeded", CALENDAR_SCOPE_DENIED)
        }
        403 => ("retryNeeded", PERMISSION_DENIED),
        401 => ("authBlocked", SIGN_IN),
        404 | 410 => ("retryNeeded", NOT_FOUND),
        400 if message.contains("invalid_grant") => ("authBlocked", SIGN_IN),
        400 => ("retryNeeded", NO_EFFECT),
        _ => return None,
    })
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
        // A blank ID never reaches here: outbox preflight holds the record.
        let list = r["googleTaskListId"].as_str().unwrap_or("@default");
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

#[cfg(test)]
mod tests {
    use super::*;

    // Bodies follow gws's own error shape (code, message, reason) and the
    // nested shape of the Google APIs.
    #[test]
    fn only_a_structured_rejection_counts_as_no_effect() {
        const UNKNOWN: &str = "provider_outcome_unknown:";
        for (calendar, out, err, status, error) in [
            (
                true,
                "",
                r#"{"error":{"code":403,"message":"x","reason":"rateLimitExceeded"}}"#,
                "retryNeeded",
                RATE_LIMITED,
            ),
            (
                true,
                "",
                "{\n  \"error\": {\n    \"code\": 429\n  }\n}\n",
                "retryNeeded",
                RATE_LIMITED,
            ),
            (
                true,
                r#"{ "error" : { "code" : 401, "reason" : "authError" } }"#,
                "error: expired",
                "authBlocked",
                SIGN_IN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":400,"reason":"validationError"}}"#,
                "retryNeeded",
                NO_EFFECT,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"accessNotConfigured"}}"#,
                "retryNeeded",
                API_DISABLED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":400,"message":"invalid_grant"}}"#,
                "authBlocked",
                SIGN_IN,
            ),
            // The same rejection on both streams is still one rejection.
            (
                true,
                r#"{"error":{"code":429}}"#,
                r#"{"error":{"code":429}}"#,
                "retryNeeded",
                RATE_LIMITED,
            ),
            // Results that contradict each other prove nothing, in any order.
            (
                true,
                r#"{"error":{"code":429}}"#,
                r#"{"error":{"code":409}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":{"code":409}}"#,
                r#"{"error":{"code":429}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                r#"{"id":"evt"}"#,
                r#"{"error":{"code":429}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"insufficientPermissions"}}"#,
                "retryNeeded",
                CALENDAR_SCOPE_DENIED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"message":"Request had insufficient authentication scopes."}}"#,
                "retryNeeded",
                CALENDAR_SCOPE_DENIED,
            ),
            (
                false,
                "",
                r#"{"error":{"code":403,"reason":"insufficientPermissions"}}"#,
                "retryNeeded",
                TASKS_PERMISSION_DENIED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"forbiddenForNonOrganizer"}}"#,
                "retryNeeded",
                PERMISSION_DENIED,
            ),
            (
                true,
                "",
                r#"note {x} {"error":{"code":410}}"#,
                "retryNeeded",
                NOT_FOUND,
            ),
            // Loose text never releases a record, alone or beside an error.
            (true, "rateLimitExceeded", "", "authBlocked", UNKNOWN),
            (
                true,
                "",
                "HTTP 400 invalid argument",
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                "rateLimitExceeded",
                r#"{"error":{"code":409}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                "rateLimitExceeded",
                r#"{"error":{"code": 503}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":{"code":400}}"#,
                r#"{"error":{"code":500}}"#,
                "authBlocked",
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":"rateLimitExceeded"}"#,
                "authBlocked",
                UNKNOWN,
            ),
        ] {
            let Called::Failed {
                status: s,
                error: e,
            } = classify(Some(1), &[out.as_bytes(), err.as_bytes()], calendar)
            else {
                panic!("{out} {err}");
            };
            assert!(s == status && e.starts_with(error), "{out} {err}: {s} {e}");
        }
        let killed = classify(None, &[br#"{"error":{"code":400}}"#], true);
        assert!(matches!(killed, Called::Failed { error, .. } if error.starts_with(UNKNOWN)));
    }

    // An interrupt between a saved marker and its client takes the marker
    // back. The signal state belongs to the process, so this test runs in its
    // own.
    #[cfg(unix)]
    #[test]
    fn a_call_after_an_interrupt_is_never_started() {
        const CHILD: &str = "ATASK_TEST_INTERRUPTED_CALL";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "provider::tests::a_call_after_an_interrupt_is_never_started",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["tasks/active", ".maru/today/outbox"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // It cannot be executed, so an attempted start is recorded as such.
        let bin = root.join("gws");
        fs::write(&bin, "").unwrap();
        let config = include_str!("../../../tests/fixtures/calendar/workspace.config.yaml")
            .replacen(
                "task_management:",
                &format!(
                    "task_management:\n  provider: gws\n  gws_binary: {}",
                    bin.display()
                ),
                1,
            );
        fs::write(root.join("workspace.config.yaml"), config).unwrap();
        fs::write(root.join(".maru/atask.lock"), "").unwrap();
        fs::write(root.join("tasks/active/a.md"), "---\ntitle: A\n---\n").unwrap();
        let file = root.join(".maru/today/outbox/a.json");
        let record = json!({"id":"a","op":"upsert","status":"ready","attempts":0,
            "taskPath":"tasks/active/a.md","googleTaskId":"","googleTaskListId":"list",
            "payload":{"title":"A"}});
        fs::write(&file, record.to_string()).unwrap();
        let saved = || serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap();
        let ws = crate::Workspace::open(root).unwrap();

        // The signal is already waiting when the drain starts its first call.
        let outer = interrupt::Guard::install();
        // SAFETY: a signal to this thread, caught by the guard above.
        unsafe { libc::raise(libc::SIGTERM) };
        let report = ws.drain().unwrap();
        let report = serde_json::to_value(report).unwrap();
        assert_eq!(
            (&report["failed"], &report["held"]),
            (&json!([]), &json!({}))
        );
        assert_eq!(saved(), record);
        // Dropping it would deliver the signal and hide the result.
        std::mem::forget(outer);

        // Without a signal the same drain tries to start the client.
        interrupt::reset();
        ws.drain().unwrap();
        assert_eq!(saved()["lastError"], NOT_STARTED);
    }
}

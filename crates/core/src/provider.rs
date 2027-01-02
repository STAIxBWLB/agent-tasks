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
use chrono::{DateTime, FixedOffset};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) const RECEIPTS: &str = ".maru/today/gws-receipts.json";
const SCHEMA: &str = "atask.gws-receipts.v1";
const USED: &str = "usedApprovals";
// Short, so that a process the client leaves behind is found at once.
const POLL: Duration = Duration::from_millis(1);
pub(crate) const DEFAULT_TIMEOUT: u64 = 30;
pub(crate) const MAX_TIMEOUT: u64 = 300;

fn instant(at: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(at).ok()
}

/// How one provider call ended, mapped onto the outbox's recognized states.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Called {
    /// The provider confirmed the effect. Carries the remote ID.
    Done(String),
    /// Not settled. `status` and `error` are written to the record as is.
    /// An approval may release the values `no_effect` lists.
    /// A `provider_outcome_unknown:` error keeps the record held until a
    /// person reconciles it.
    Failed { status: &'static str, error: String },
}

macro_rules! resend {
    ($cause:literal) => {
        concat!(
            $cause,
            ". Then follow \"Sending one record\" in docs/live-run.md to send it again"
        )
    };
}

/// Recognized lastError values a gws call can leave (outbox.rs `uncertain`
/// accepts exactly these as "nothing was applied"; every other value holds):
///
/// - `BAD_REQUEST`: the request was rejected before any change. The queued
///   payload has to be inspected, since a retry sends it again unchanged.
/// - `RATE_LIMITED`, `API_DISABLED`, `SIGN_IN`, `NOT_STARTED`: the same, for a
///   cause whose remedy lies outside the record.
///
/// `google approve` allows another call for them. `google retry` is refused
/// with gws, so none of them tells anyone to run it.
///
/// Deliberately unrecognized, so the record stays held for a person:
/// `provider_outcome_unknown:`, `NOT_FOUND` and `PERMISSION_DENIED`.
pub(crate) const BAD_REQUEST: &str = resend!(
    "provider rejected the request as invalid. Nothing was applied. Inspect the queued payload in the record file"
);
pub(crate) const RATE_LIMITED: &str =
    resend!("provider rate limited. Nothing was applied. Wait for the limit to reset");
const API_DISABLED: &str = resend!(
    "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project and wait a few minutes"
);
const SIGN_IN: &str = resend!(
    "provider login expired. Nothing was applied. Sign in to gws again with the same account"
);
const NOT_STARTED: &str =
    resend!("gws could not be started. Nothing was applied. Check task_management.gws_binary");

/// The same five values as builds between 0.2.0 and issue #46 saved them. They
/// tell the reader to retry, so nothing writes them any more, but a record that
/// has one was refused just the same.
const EARLIER_NO_EFFECT: [&str; 5] = [
    "provider rejected the request as invalid. Nothing was applied. Inspect the queued payload in the record file, since google retry sends it again unchanged. Before any retry, check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry)",
    "provider rate limited. Nothing was applied. Wait for the limit to reset. Next, check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry), then run google retry with this id",
    "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project and wait a few minutes. Next, check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry), then run google retry with this id",
    "provider login expired. Nothing was applied. Sign in to gws again with the same account. Next, check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry), then run google retry with this id",
    "gws could not be started. Nothing was applied. Check task_management.gws_binary. Next, check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry), then run google retry with this id",
];

/// The same five values as 0.3.0 saved them. No text could lead to a call then.
const HELD_NO_EFFECT: [&str; 5] = [
    "provider rejected the request as invalid. Nothing was applied. Inspect the queued payload in the record file. Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
    "provider rate limited. Nothing was applied. Wait for the limit to reset. Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
    "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project and wait a few minutes. Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
    "provider login expired. Nothing was applied. Sign in to gws again with the same account. Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
    "gws could not be started. Nothing was applied. Check task_management.gws_binary. Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
];

/// The present wording of a lastError value, so that no reader is told to retry
/// by an earlier one. The record keeps what was saved.
pub(crate) fn present_wording(error: &str) -> &str {
    // In the order of the two lists above.
    const PRESENT: [&str; 5] = [
        BAD_REQUEST,
        RATE_LIMITED,
        API_DISABLED,
        SIGN_IN,
        NOT_STARTED,
    ];
    if error == EARLIER_PERMISSION_DENIED {
        return PERMISSION_DENIED;
    }
    let saved = [EARLIER_NO_EFFECT, HELD_NO_EFFECT];
    let at = saved
        .iter()
        .find_map(|list| list.iter().position(|e| *e == error));
    at.map_or(error, |i| PRESENT[i])
}

/// What is known of a call that failed with this value, without its steps, or
/// None if the client never started. Each value is written here and starts with
/// that sentence. No text of the client is in it.
pub(crate) fn outcome(error: &str) -> Option<&str> {
    (error != NOT_STARTED).then(|| error.split_once(". ").map_or(error, |(known, _)| known))
}

/// Whether a lastError value is a recognized no-effect failure.
pub(crate) fn no_effect(error: &str) -> bool {
    matches!(
        error,
        BAD_REQUEST | RATE_LIMITED | API_DISABLED | SIGN_IN | NOT_STARTED
    ) || EARLIER_NO_EFFECT.contains(&error)
        || HELD_NO_EFFECT.contains(&error)
}

/// Whether a lastError value shows that the call changed nothing, also if the
/// record stays held for it.
pub(crate) fn refused(error: &str) -> bool {
    no_effect(error) || error == NOT_FOUND || permission_denied(error)
}

/// Whether a lastError value is a structured refusal for missing permission.
/// Nothing was applied, but it stays held until a person restores access.
pub(crate) fn permission_denied(error: &str) -> bool {
    matches!(
        error,
        PERMISSION_DENIED
            | EARLIER_PERMISSION_DENIED
            | CALENDAR_SCOPE_DENIED
            | TASKS_PERMISSION_DENIED
    )
}

/// In an unknown outcome: the client was not confirmed stopped, so recovery
/// starts by checking for it. The marker saved before a call says so too.
pub(crate) const STRAY: &str = "a client may still be running";
const UNKNOWN: &str = "provider_outcome_unknown:";
/// Not recognized on purpose: retrying cannot fix a missing permission. No
/// advice here may switch accounts: a drain sends every record with the
/// current login, and `primary` and `@default` would then name other places.
const PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this event or calendar. Ask the calendar owner for edit access (\"Make changes to events\"), or for an event you do not organize, ask its organizer to allow the change or to make it. Do not switch gws to another account, since every record would then go to that login";
/// The same value as builds between 0.2.0 and issue #46 saved it.
const EARLIER_PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this event or calendar. Ask the calendar owner for edit access (\"Make changes to events\"), or for an event you do not organize, ask its organizer to allow the change or to make it. Do not switch gws to another account, since google drain sends every queued record with that login";
/// The login itself lacks the Calendar write scope, whoever owns the event.
const CALENDAR_SCOPE_DENIED: &str = "provider_permission_denied: the gws login may not write to Google Calendar. Sign in to gws again with the same account granting the Google Calendar scope (https://www.googleapis.com/auth/calendar), and check the account may edit this calendar";
/// Tasks has no shared owner to ask: a denial means the gws login lacks the
/// Tasks write scope or the list is not the account's own.
const TASKS_PERMISSION_DENIED: &str = "provider_permission_denied: the signed-in account may not change this task list. Sign in to gws again with the same account granting the Google Tasks scope (https://www.googleapis.com/auth/tasks), and check googleTaskListId names one of the account's own lists";
/// Not recognized on purpose: replaying cannot fix a missing remote object,
/// so the record stays held for a person instead of retrying. v0.2.0 saved
/// "...: the remote object or list does not exist. ..." for loose text too,
/// even beside a result ID. This text must differ, so that such a record keeps
/// the hold that asks to verify the effect first.
pub(crate) const NOT_FOUND: &str = "provider_rejected_not_found: Google reported that the item or its calendar or list does not exist. Nothing was applied. Inspect it with google status and reconcile the note";

pub(crate) struct Gws {
    bin: PathBuf,
    timeout: Duration,
    file: PathBuf,
    receipts: BTreeMap<String, Value>,
    /// The `approvedAt` of the last approval that a call of each record used.
    /// The record file can come back with it, so it does not say so itself.
    used: BTreeMap<String, String>,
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
        let (receipts, used) = match fs::read(&file) {
            Ok(raw) => {
                let v: Value = serde_json::from_slice(&raw).context(
                    "invalid gws receipt file. Restore .maru/today/gws-receipts.json from backup before replay",
                )?;
                ensure!(
                    !names_a_key_twice(&raw)?,
                    "the gws receipt file names a key twice, and only the last one would count. Before replay, repair .maru/today/gws-receipts.json as \"Rules for every live drain\" in docs/live-run.md says"
                );
                ensure!(
                    v["schema"] == SCHEMA && v["receipts"].is_object(),
                    "unknown gws receipt schema. Restore .maru/today/gws-receipts.json before replay"
                );
                // Only older versions leave no such key. One that cannot be read
                // must not let an approval count twice.
                let used = match v.get(USED) {
                    None => Some(BTreeMap::new()),
                    Some(used) => serde_json::from_value(used.clone()).ok(),
                };
                let used = used
                    .filter(|used: &BTreeMap<String, String>| used.values().all(|at| instant(at).is_some()))
                    .with_context(|| format!("invalid {USED} in the gws receipt file. Restore .maru/today/gws-receipts.json from backup before replay"))?;
                (serde_json::from_value(v["receipts"].clone())?, used)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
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
            used,
        })
    }

    pub(crate) fn receipt(&self, id: &str) -> Option<&Value> {
        self.receipts.get(id)
    }

    pub(crate) fn stage(&mut self, id: &str, intent: String, result: &str) {
        self.receipts
            .insert(id.to_owned(), json!({"intent":intent,"result":result}));
    }

    /// Whether a call of this record used an approval given then or later.
    pub(crate) fn used(&self, id: &str, approved_at: &str) -> bool {
        let used = self.used.get(id).and_then(|at| instant(at));
        used.is_some_and(|used| instant(approved_at).is_none_or(|at| at <= used))
    }

    /// Before the call, so that no crash and no state of the record file can let
    /// the approval count again.
    pub(crate) fn use_approval(&mut self, id: &str, approved_at: &str) -> Result<()> {
        self.used.insert(id.to_owned(), approved_at.to_owned());
        self.write().with_context(|| {
            format!("cannot save in .maru/today/gws-receipts.json that record {id} uses its approval, so its gws call was not made. Check permissions, then run google drain --dry-run, which shows its next step")
        })
    }

    pub(crate) fn save(&self) -> Result<()> {
        self.write()
            .context("cannot persist the gws receipt, so the call may have taken effect without one. Reconcile before replay")
    }

    fn write(&self) -> Result<()> {
        let state = json!({"schema":SCHEMA,"receipts":self.receipts,(USED):self.used});
        atomic(
            &self.file,
            &serde_json::to_vec_pretty(&state)?,
            !self.file.exists(),
        )
    }

    /// Run one call. A confirmed effect is recorded in memory together with
    /// its intent; the caller saves it before settling anything locally.
    /// `calendar` is the ID that the checks resolved, empty for a task.
    pub(crate) fn call(&mut self, record: &Value, calendar: &str, intent: String) -> Called {
        let key = record["id"].as_str().unwrap().to_owned();
        let op = record["op"].as_str().unwrap_or_default();
        let existing = record["googleTaskId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let outcome = self.run(&args(record, calendar));
        let called = match outcome {
            Run::Spawn => blocked(NOT_STARTED.into()),
            Run::Cut { exited, stopped } => {
                let cause = if exited {
                    "gws exited while a process it started was still running".into()
                } else {
                    format!("gws did not finish within {}s", self.timeout.as_secs())
                };
                unknown(if stopped {
                    format!("{cause}, so every process of the call was stopped")
                } else {
                    format!(
                        "{cause} and stopping its child processes could not be confirmed, so {STRAY}. Check for gws or node processes before any recovery"
                    )
                })
            }
            Run::Exit { streams: None, .. } => unknown(format!(
                "gws printed more than {} MiB or its output could not be read to the end, so its result was not used",
                OUTPUT_LIMIT >> 20
            )),
            // Beside a rejection or a success, it may be the rest of a result
            // or an error.
            Run::Exit {
                streams: Some(streams),
                ..
            } if streams.iter().any(|out| broken(out)) => unknown(
                "gws printed a JSON object that is cut off, malformed or repeats a field, so its result was not used"
                    .into(),
            ),
            Run::Exit {
                code: Some(0),
                streams: Some(streams),
            } if printed_error(&streams) => {
                unknown("gws reported an error and exited with status 0".into())
            }
            Run::Exit {
                code: Some(0),
                streams: Some(streams),
            } => match named_id(&streams, &existing) {
                Ok(Some(id)) => Called::Done(id),
                // Google answers a delete with no body, so only its exit
                // status says it succeeded.
                Ok(None) if matches!(op, "delete" | "calendarDelete") && !existing.is_empty() => {
                    Called::Done(existing)
                }
                Ok(None) => unknown("gws succeeded without a readable result ID".into()),
                Err(conflict) => unknown(format!("gws succeeded but named {conflict}")),
            },
            Run::Exit {
                code,
                streams: Some(streams),
            } => classify(code, &streams, op.starts_with("calendar")),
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
        let status = finished(&mut child, deadline);
        // The call is over once the client exits. Whatever it left running may
        // still apply the change or fail to, so it is stopped at once and
        // nothing that was printed settles the call.
        let exited = status.is_some();
        if !exited
            || outlived(
                &child,
                #[cfg(windows)]
                &job,
            )
        {
            let stopped = kill_tree(
                &mut child,
                #[cfg(windows)]
                &job,
            );
            return Run::Cut { exited, stopped };
        }
        // Nothing of the call is left to write, so the pipes only have to be
        // emptied. The wait is bounded in case a process that left the group
        // still holds one.
        let until = Instant::now() + Duration::from_millis(500);
        while readers.iter().flatten().any(|r| !r.is_finished()) && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        let [out, err] = readers.map(|r| r.map_or(Some(Vec::new()), whole));
        Run::Exit {
            code: status.and_then(|s| s.code()),
            streams: out.zip(err).map(<[_; 2]>::from),
        }
    }
}

/// The client's exit status, if the exit is seen before the deadline. One seen
/// later may have happened later, so it counts as a timeout.
fn finished(child: &mut std::process::Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        let seen = child.try_wait();
        let left = deadline.saturating_duration_since(Instant::now());
        match seen {
            Ok(status) if !left.is_zero() => match status {
                Some(status) => return Some(status),
                None => thread::sleep(left.min(POLL)),
            },
            _ => return None,
        }
    }
}

/// Whether a process the client started is still running after the client
/// exited and was reaped. When that cannot be told, it counts as running.
/// One that ends within `POLL` of the client goes unseen. A success without a
/// result ID is held for that reason too, but a delete or a printed rejection
/// is trusted: a client that exits before its processes is not supported.
fn outlived(child: &std::process::Child, #[cfg(windows)] job: &Option<job::Job>) -> bool {
    #[cfg(unix)]
    {
        // macOS answers EPERM for a moment while every process of the group
        // has ended but one is not collected yet. A process atask may not
        // signal gives the same answer, so a group that keeps it for about two
        // seconds is running. No such group is final, however late it comes.
        within_two_seconds(|| match group_error(child) {
            Some(libc::EPERM) if cfg!(target_os = "macos") => None,
            error => Some(error != Some(libc::ESRCH)),
        })
        .unwrap_or(true)
    }
    #[cfg(windows)]
    {
        !job.as_ref().is_some_and(|job| job.empty_but(child.id()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
        true
    }
}

/// Whether the call's process group has no member left. Any answer but "no
/// such group" counts as a member, such as one atask may not signal.
#[cfg(unix)]
fn group_gone(child: &std::process::Child) -> bool {
    group_error(child) == Some(libc::ESRCH)
}

/// Why the call's process group cannot be signalled, if it cannot.
#[cfg(unix)]
fn group_error(child: &std::process::Child) -> Option<i32> {
    // SAFETY: signal 0 only checks the group this call created.
    let found = unsafe { libc::kill(-(child.id() as libc::pid_t), 0) } == 0;
    (!found).then(|| std::io::Error::last_os_error().raw_os_error())?
}

/// Stop the client and everything it started, and report whether that is
/// confirmed. Unix signals the process group created at spawn, Windows
/// terminates the job object, and both check that no process is left in it.
fn kill_tree(child: &mut std::process::Child, #[cfg(windows)] job: &Option<job::Job>) -> bool {
    #[cfg(unix)]
    let stopped = {
        let group = -(child.id() as libc::pid_t);
        // SAFETY: plain signal delivery to the group this call created.
        let sent = unsafe { libc::kill(group, libc::SIGKILL) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        let _ = child.kill();
        let reaped = reap(child);
        let gone = within_two_seconds(|| group_gone(child).then_some(()));
        sent && reaped && gone.is_some()
    };
    #[cfg(windows)]
    let stopped = {
        // Termination is only requested here, so the job is checked as well.
        let sent = job.as_ref().is_some_and(job::Job::terminate);
        let _ = child.kill();
        let reaped = reap(child);
        sent && reaped
            && within_two_seconds(|| {
                job.as_ref()
                    .is_some_and(|job| job.empty_but(child.id()))
                    .then_some(())
            })
            .is_some()
    };
    #[cfg(not(any(unix, windows)))]
    let stopped = {
        let _ = child.kill();
        let _ = reap(child);
        false
    };
    stopped
}

/// Poll until the check answers, for at most two seconds.
fn within_two_seconds<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let answer = check();
        if answer.is_some() || Instant::now() >= deadline {
            return answer;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Collect an exited process. One stuck in the kernel stays unreaped rather
/// than hanging the whole run.
fn reap(child: &mut std::process::Child) -> bool {
    within_two_seconds(|| child.try_wait().transpose()).is_some_and(|status| status.is_ok())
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
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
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
        /// None when the job cannot be set up; the client is then not started.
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

        /// Whether the job holds no process but the exited launcher, which
        /// may still be listed. More than one does not fit and fails the call.
        pub(super) fn empty_but(&self, launcher: u32) -> bool {
            // SAFETY: the buffer is a live, writable struct of the given size
            // and self.0 is a valid job handle until drop.
            unsafe {
                let mut list: JOBOBJECT_BASIC_PROCESS_ID_LIST = std::mem::zeroed();
                let read = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicProcessIdList,
                    (&raw mut list).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() as u32,
                    std::ptr::null_mut(),
                );
                read != 0
                    && (list.NumberOfAssignedProcesses == 0
                        || list.NumberOfAssignedProcesses == 1
                            && list.ProcessIdList[0] == launcher as usize)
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
    /// The call was cut short: the client ran into the timeout, or it exited
    /// before a process it started. `stopped` is whether all are gone.
    Cut {
        exited: bool,
        stopped: bool,
    },
    Exit {
        code: Option<i32>,
        /// None when either stream was not read whole.
        streams: Option<Streams>,
    },
}

/// What a call printed on stdout and stderr.
type Streams = [Vec<u8>; 2];

/// The most of one stream that is read as a result. A result is one event or
/// task, far smaller than this.
const OUTPUT_LIMIT: usize = 1 << 20;

/// Reads one stream. None when it was not read whole.
type Reader = thread::JoinHandle<Option<Vec<u8>>>;

/// Collect a pipe until it closes. Past the limit it is still read, so the
/// client never blocks, but no longer kept.
fn drain(mut pipe: impl Read + Send + 'static) -> Reader {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return (kept.len() <= OUTPUT_LIMIT).then_some(kept),
                Ok(n) if kept.len() <= OUTPUT_LIMIT => kept.extend_from_slice(&chunk[..n]),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    })
}

/// A stream cut short by the limit, a read error or a pipe that is still open
/// may hide an error or another ID, so it settles nothing.
fn whole(reader: Reader) -> Option<Vec<u8>> {
    reader.is_finished().then(|| reader.join().ok()).flatten()?
}

/// Every unsettled gws call waits in authBlocked, which both writers hold.
/// The desktop resends a retryNeeded record on its own, but only a person may
/// decide to send it again.
fn blocked(error: String) -> Called {
    Called::Failed {
        status: "authBlocked",
        error,
    }
}

fn unknown(detail: String) -> Called {
    blocked(format!(
        "{UNKNOWN} {detail}. Check the provider for this record before replay"
    ))
}

/// Whether an object in this JSON names a key twice, at any depth.
pub(crate) fn names_a_key_twice(raw: &[u8]) -> serde_json::Result<bool> {
    Ok(serde_json::from_slice::<Repeated>(raw)?.any)
}

/// Whether an object names a key twice, and whether that is a field that decides
/// an outcome. `Value` keeps only the last one, which could hide a server error,
/// a second result or the use of an approval.
#[derive(Default)]
struct Repeated {
    any: bool,
    outcome: bool,
}

impl<'de> Deserialize<'de> for Repeated {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(RepeatedVisitor)
    }
}

struct RepeatedVisitor;

impl<'de> Visitor<'de> for RepeatedVisitor {
    type Value = Repeated;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Repeated, A::Error> {
        const OUTCOME: &[&str] = &[
            "error", "code", "reason", "errors", "details", "message", "id",
        ];
        let (mut repeated, mut seen) = (Repeated::default(), BTreeSet::new());
        while let Some((key, value)) = map.next_entry::<String, Repeated>()? {
            let outcome = OUTCOME.contains(&key.as_str());
            let again = !seen.insert(key);
            repeated.any |= value.any || again;
            repeated.outcome |= value.outcome || (again && outcome);
        }
        Ok(repeated)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Repeated, A::Error> {
        let mut repeated = Repeated::default();
        while let Some(value) = seq.next_element::<Repeated>()? {
            repeated.any |= value.any;
            repeated.outcome |= value.outcome;
        }
        Ok(repeated)
    }

    fn visit_unit<E>(self) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
    fn visit_bool<E>(self, _: bool) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
    fn visit_i64<E>(self, _: i64) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
    fn visit_u64<E>(self, _: u64) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
    fn visit_f64<E>(self, _: f64) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
    fn visit_str<E>(self, _: &str) -> Result<Repeated, E> {
        Ok(Repeated::default())
    }
}

/// Every whole JSON object in one output stream, wherever it starts.
fn objects(out: &[u8]) -> Vec<Value> {
    scan(out).0
}

/// Whether an object in one output stream could not be read to its end or
/// repeats a field that decides the outcome. Any brace that opens no whole
/// object counts, except in a `{word}` of loose text.
fn broken(out: &[u8]) -> bool {
    scan(out).1
}

fn scan(out: &[u8]) -> (Vec<Value>, bool) {
    let mut found = Vec::new();
    let mut broken = false;
    let mut at = 0;
    while let Some(open) = out[at..].iter().position(|b| *b == b'{') {
        at += open;
        let mut stream = serde_json::Deserializer::from_slice(&out[at..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let end = at + stream.byte_offset();
                broken |=
                    serde_json::from_slice(&out[at..end]).map_or(true, |r: Repeated| r.outcome);
                at = end;
                found.push(value);
            }
            _ => {
                at += 1;
                broken |= !placeholder(&out[at..]);
            }
        }
    }
    (found, broken)
}

/// Whether the text after a brace is one word and the closing brace, such as
/// the rest of `{name}` in a warning. No result or error looks like that.
fn placeholder(rest: &[u8]) -> bool {
    let word = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    rest.iter().find(|b| !word(b)) == Some(&b'}')
}

/// An error of any shape in either stream contradicts a successful exit.
fn printed_error(streams: &Streams) -> bool {
    streams
        .iter()
        .flat_map(|out| objects(out))
        .any(|value| !value["error"].is_null())
}

/// Only a structured rejection counts as no effect. gws prints every failure
/// as `{"error": {"code", "message", "reason"}}`; the API's own shape nests
/// reasons in `errors`. Loose text such as a warning proves nothing, so
/// anything else, including a signal or a server error, stays held.
fn classify(code: Option<i32>, streams: &Streams, calendar: bool) -> Called {
    let Some(exit) = code else {
        return unknown("gws was terminated by a signal".into());
    };
    let printed: Vec<Value> = streams.iter().flat_map(|out| objects(out)).collect();
    let errors: Vec<&Value> = printed
        .iter()
        .map(|value| &value["error"])
        .filter(|error| !error.is_null())
        .collect();
    let code = |e: &Value| e["code"].as_u64().unwrap_or(0);
    // A server error may have been applied, whatever else was printed.
    if errors.iter().any(|e| (500..600).contains(&code(e))) {
        return unknown(format!(
            "gws reported a server error and exited with status {exit}"
        ));
    }
    // A result beside a failure contradicts it, in any order.
    if printed.iter().any(|value| result_id(value).is_some()) {
        return unknown(format!(
            "gws printed a result ID and exited with status {exit}"
        ));
    }
    let Some(error) = errors.first() else {
        return unknown(format!("gws exited with status {exit}"));
    };
    // Several errors that disagree prove no single rejection. Neither does
    // one of another shape, such as a string, for which there is no verdict.
    let verdict = rejection(error, calendar);
    match verdict {
        Some(text)
            if exits_with(exit, text)
                && errors.iter().all(|e| rejection(e, calendar) == verdict) =>
        {
            blocked(text.into())
        }
        _ => unknown(format!("gws exited with status {exit}")),
    }
}

/// Whether gws exits with this status for this rejection: 1 when Google
/// answered with an error, 2 for a login and 3 for bad input it caught itself.
/// Any other status is a failure of another kind, so the rejection beside it
/// may not be the whole story.
fn exits_with(status: i32, rejection: &str) -> bool {
    match status {
        1 => true,
        2 => rejection == SIGN_IN,
        3 => rejection == BAD_REQUEST,
        _ => false,
    }
}

/// The lastError one structured error stands for, or None when it does not
/// say that the request was refused, or gives reasons with different remedies.
fn rejection(error: &Value, calendar: bool) -> Option<&'static str> {
    // Older errors list reasons in `errors`, newer ones in `details`.
    let nested = ["errors", "details"]
        .into_iter()
        .filter_map(|key| error[key].as_array())
        .flatten();
    let reasons: Vec<&str> = std::iter::once(error)
        .chain(nested)
        .filter_map(|e| e["reason"].as_str())
        .collect();
    let message = error["message"].as_str().unwrap_or_default().to_lowercase();
    Some(match error["code"].as_u64()? {
        429 => RATE_LIMITED,
        403 => {
            // Any other 403 is a permission the login or the account lacks.
            let remedy = |reason: &str| match reason {
                "rateLimitExceeded"
                | "userRateLimitExceeded"
                | "quotaExceeded"
                | "dailyLimitExceeded"
                | "RATE_LIMIT_EXCEEDED" => RATE_LIMITED,
                // A disabled API is a 403 that signing in cannot fix.
                "accessNotConfigured" | "SERVICE_DISABLED" => API_DISABLED,
                _ if !calendar => TASKS_PERMISSION_DENIED,
                "insufficientPermissions" | "ACCESS_TOKEN_SCOPE_INSUFFICIENT" => {
                    CALENDAR_SCOPE_DENIED
                }
                _ => PERMISSION_DENIED,
            };
            let text = remedy(reasons.first().copied().unwrap_or_default());
            if reasons.iter().any(|r| remedy(r) != text) {
                return None;
            }
            if text == PERMISSION_DENIED && message.contains("insufficient authentication scopes") {
                CALENDAR_SCOPE_DENIED
            } else {
                text
            }
        }
        401 => SIGN_IN,
        404 | 410 => NOT_FOUND,
        400 if message.contains("invalid_grant") => SIGN_IN,
        400 => BAD_REQUEST,
        _ => return None,
    })
}

/// The item a successful client named, or why its results settle nothing.
/// The result is read from stdout. Every ID on either stream must agree with
/// the saved ID, or with that result when the record has none.
fn named_id(streams: &Streams, existing: &str) -> Result<Option<String>, &'static str> {
    let first = created_id(&streams[0]);
    let (expected, conflict) = if existing.is_empty() {
        (first.as_deref(), "more than one item")
    } else {
        (Some(existing), "another item than the saved ID")
    };
    let agree = |id: String| expected.is_none_or(|e| e == id);
    let mut printed = streams.iter().flat_map(|out| objects(out));
    if printed.all(|value| result_id(&value).is_none_or(agree)) {
        // A saved ID was compared above. A new one becomes the note's link.
        Ok(first.filter(|id| !existing.is_empty() || google_id(id)))
    } else {
        Err(conflict)
    }
}

/// The first ID among the whole JSON values a client printed, so a progress
/// object may come first. Reading stops at anything else: past it, an object
/// may be a part of a broken result, such as an attendee with an ID.
fn created_id(out: &[u8]) -> Option<String> {
    serde_json::Deserializer::from_slice(out)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .find_map(|value| result_id(&value))
}

/// Google IDs use these characters only, so an unset variable, a quote copied
/// from JSON output or a stray `--` never becomes a saved ID.
pub(crate) fn google_id(id: &str) -> bool {
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && id.bytes().any(|b| b.is_ascii_alphanumeric())
}

/// The ID as printed. A padded one is not trimmed into another that fits.
fn result_id(value: &Value) -> Option<String> {
    value["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn s(v: &str) -> String {
    v.to_owned()
}

/// Same argument shape as the desktop's gws_args, except that a completion or
/// reopening patches. The desktop sends its status-only body through `update`,
/// a PUT, which can clear the fields the body leaves out. A calendar change goes
/// to `cal`, never to the `calendarId` of the record, which can be a key.
pub(crate) fn args(r: &Value, cal: &str) -> Vec<String> {
    let op = r["op"].as_str().unwrap_or_default();
    let id = r["googleTaskId"].as_str().unwrap_or_default();
    let mut a: Vec<String>;
    if op.starts_with("calendar") {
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
                s("tasks"), s("tasks"), s("patch"), s("--params"), params,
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

    #[test]
    fn a_calendar_change_names_its_calendar_and_event() {
        let times = json!({"summary":"A","startIso":"2026-07-21T10:00:00+09:00",
            "endIso":"2026-07-21T11:00:00+09:00","timeZone":"Asia/Seoul"});
        for (op, id, method, params) in [
            ("calendarUpsert", "", "insert", json!({"calendarId":"cal"})),
            (
                "calendarUpsert",
                "evt",
                "patch",
                json!({"calendarId":"cal","eventId":"evt"}),
            ),
            (
                "calendarDelete",
                "evt",
                "delete",
                json!({"calendarId":"cal","eventId":"evt"}),
            ),
        ] {
            let a = args(
                &json!({"op":op,"googleTaskId":id,"calendarId":"key","calendar":times}),
                "cal",
            );
            assert_eq!(a[..4], ["calendar", "events", method, "--params"]);
            assert_eq!(serde_json::from_str::<Value>(&a[4]).unwrap(), params);
            let body = a.iter().position(|a| a == "--json").map(|i| &a[i + 1]);
            assert_eq!(body.is_some(), method != "delete", "{a:?}");
            if let Some(body) = body {
                let body: Value = serde_json::from_str(body).unwrap();
                assert_eq!(body["summary"], "A");
                assert_eq!(body["start"]["dateTime"], times["startIso"]);
                assert_eq!(body["end"]["dateTime"], times["endIso"]);
            }
        }
    }

    // A report shows this part alone, so it must not ask for anything.
    #[test]
    fn the_outcome_of_a_failed_call_has_no_step() {
        let Called::Failed { error, .. } = unknown(format!("gws did not finish, so {STRAY}"))
        else {
            panic!()
        };
        for error in [
            error.as_str(),
            BAD_REQUEST,
            RATE_LIMITED,
            API_DISABLED,
            SIGN_IN,
            NOT_FOUND,
            PERMISSION_DENIED,
            CALENDAR_SCOPE_DENIED,
            TASKS_PERMISSION_DENIED,
        ] {
            let known = outcome(error).unwrap();
            for step in [
                "Check", "Ask", "Sign", "Inspect", "Wait", "Enable", "docs/", "google ",
            ] {
                assert!(!known.contains(step), "{known}");
            }
        }
        assert_eq!(outcome(NOT_STARTED), None);
    }

    // An exit seen only after the deadline cannot be told from a late one.
    #[test]
    fn an_exit_seen_after_the_deadline_is_a_timeout() {
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(finished(&mut child, Instant::now()).is_none());
        assert!(finished(&mut child, Instant::now() + Duration::from_secs(60)).is_some());
    }

    // macOS answers EPERM for a group whose processes have all ended until the
    // last one is collected. That is no process left behind, unless it stays.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_ended_process_that_is_not_collected_yet_is_not_left_behind() {
        use std::os::unix::process::CommandExt;
        for collected in [true, false] {
            let mut child = Command::new("/usr/bin/true")
                .process_group(0)
                .spawn()
                .unwrap();
            let ended = || (group_error(&child) == Some(libc::EPERM)).then_some(());
            within_two_seconds(ended).expect("no EPERM for an ended process");
            let pid = child.id() as libc::pid_t;
            let collect = thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                // SAFETY: collects the child of this test, which has ended.
                collected && unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } == pid
            });
            assert_eq!(outlived(&child), !collected);
            assert_eq!(collect.join().unwrap(), collected);
            assert_eq!(child.wait().is_ok(), !collected);
        }
    }

    // A clean exit must not read as a process left behind.
    #[cfg(windows)]
    #[test]
    fn windows_job_is_empty_after_a_clean_exit() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("gws.cmd");
        std::fs::write(
            &bin,
            "@echo off\r\ncmd /c exit 0\r\necho {\"id\":\"evt-job\"}\r\n",
        )
        .unwrap();
        let gws = Gws::open(
            bin.to_str().unwrap(),
            Some(30),
            dir.path().join("receipts.json"),
        )
        .unwrap();
        for _ in 0..10 {
            let Run::Exit {
                code: Some(0),
                streams: Some(streams),
            } = gws.run(&[])
            else {
                panic!("a clean exit was not read as one");
            };
            assert_eq!(named_id(&streams, ""), Ok(Some("evt-job".into())));
        }
    }

    // The launcher exits at once and its child stays behind. Any failure to
    // suspend, assign or resume ends as Spawn.
    #[cfg(windows)]
    #[test]
    fn windows_job_stops_a_child_that_outlives_the_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("gws.cmd");
        std::fs::write(
            &bin,
            "@echo off\r\nstart /b \"\" cmd /c \"%~dp0child.cmd\"\r\necho {\"id\":\"evt-job\"}\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("child.cmd"),
            "@echo off\r\necho x> \"%~dp0started\"\r\nping -n 9 127.0.0.1 >nul\r\necho x> \"%~dp0late\"\r\n",
        )
        .unwrap();
        let gws = Gws::open(
            bin.to_str().unwrap(),
            Some(30),
            dir.path().join("receipts.json"),
        )
        .unwrap();
        let start = Instant::now();
        let Run::Cut { exited, stopped } = gws.run(&[]) else {
            panic!("the child left behind was not noticed");
        };
        assert!(exited && stopped && start.elapsed() < Duration::from_secs(8));
        // Left alone, the child would write this about 8s after it started.
        thread::sleep(Duration::from_secs(13).saturating_sub(start.elapsed()));
        assert!(!dir.path().join("late").exists());
    }

    /// The ping the launcher started, found by its parent rather than by the
    /// job, as a handle that keeps naming it after it ended.
    #[cfg(windows)]
    fn ping_of(launcher: u32) -> Option<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{OpenProcess, PROCESS_SYNCHRONIZE},
        };
        let owned = |handle| {
            // SAFETY: called only with a valid handle nothing else owns.
            unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) }
        };
        // SAFETY: PROCESSENTRY32W is sized as the API requires, and both
        // handles are checked before they are owned.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            assert!(!snapshot.is_null() && snapshot as isize != -1);
            let _close = owned(snapshot);
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry) != 0;
            while more {
                let name = String::from_utf16_lossy(&entry.szExeFile).to_lowercase();
                if entry.th32ParentProcessID == launcher && name.starts_with("ping.exe") {
                    let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, entry.th32ProcessID);
                    return (!handle.is_null()).then(|| owned(handle));
                }
                more = Process32NextW(snapshot, &mut entry) != 0;
            }
        }
        None
    }

    // Stopped means that a process the launcher started has ended, not only
    // that it was told to. The launch follows the same steps as a call.
    #[cfg(windows)]
    #[test]
    fn windows_job_is_empty_once_it_is_reported_stopped() {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, WaitForSingleObject};
        for _ in 0..10 {
            let mut child = Command::new("cmd")
                .args(["/c", "ping -n 30 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .creation_flags(CREATE_SUSPENDED)
                .spawn()
                .unwrap();
            let job = job::Job::attach(&child);
            assert!(job.is_some() && job::resume(&child));
            let ping = within_two_seconds(|| ping_of(child.id())).expect("ping did not start");
            assert!(!job.as_ref().unwrap().empty_but(child.id()));
            assert!(kill_tree(&mut child, &job));
            assert!(job.as_ref().unwrap().empty_but(child.id()));
            // Left alone, it would run for 30s. The job is still open here,
            // so closing it is not what ended ping.
            // SAFETY: the handle is open until the end of this block.
            assert_eq!(
                unsafe { WaitForSingleObject(ping.as_raw_handle(), 1000) },
                0
            );
        }
    }

    // Bodies follow gws's own error shape (code, message, reason) and the
    // nested shape of the Google APIs.
    #[test]
    fn only_a_structured_rejection_counts_as_no_effect() {
        const UNKNOWN: &str = "provider_outcome_unknown:";
        for (calendar, out, err, error) in [
            (
                true,
                "",
                r#"{"error":{"code":403,"message":"x","reason":"rateLimitExceeded"}}"#,
                RATE_LIMITED,
            ),
            (
                true,
                "",
                "{\n  \"error\": {\n    \"code\": 429\n  }\n}\n",
                RATE_LIMITED,
            ),
            (
                true,
                r#"{ "error" : { "code" : 401, "reason" : "authError" } }"#,
                "error: expired",
                SIGN_IN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":400,"reason":"validationError"}}"#,
                BAD_REQUEST,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"accessNotConfigured"}}"#,
                API_DISABLED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":400,"message":"invalid_grant"}}"#,
                SIGN_IN,
            ),
            // The same rejection on both streams is still one rejection.
            (
                true,
                r#"{"error":{"code":429}}"#,
                r#"{"error":{"code":429}}"#,
                RATE_LIMITED,
            ),
            // An error of another shape contradicts it, in any order. A null
            // one is no error.
            (
                true,
                r#"{"error":"timed out"}"#,
                r#"{"error":{"code":429}}"#,
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":{"code":429}}"#,
                r#"{"error":"timed out"}"#,
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":null}"#,
                r#"{"error":{"code":429}}"#,
                RATE_LIMITED,
            ),
            // Results that contradict each other prove nothing, in any order.
            (
                true,
                r#"{"error":{"code":429}}"#,
                r#"{"error":{"code":409}}"#,
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":{"code":409}}"#,
                r#"{"error":{"code":429}}"#,
                UNKNOWN,
            ),
            (
                true,
                r#"{"id":"evt"}"#,
                r#"{"error":{"code":429}}"#,
                UNKNOWN,
            ),
            (true, r#"{"error":{"code":429}}{"id":"evt"}"#, "", UNKNOWN),
            (
                true,
                "",
                r#"note: sent {"id":"evt"} {"error":{"code":400}}"#,
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"insufficientPermissions"}}"#,
                CALENDAR_SCOPE_DENIED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"message":"Request had insufficient authentication scopes."}}"#,
                CALENDAR_SCOPE_DENIED,
            ),
            (
                false,
                "",
                r#"{"error":{"code":403,"reason":"insufficientPermissions"}}"#,
                TASKS_PERMISSION_DENIED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"reason":"forbiddenForNonOrganizer"}}"#,
                PERMISSION_DENIED,
            ),
            (true, "", r#"note {x} {"error":{"code":410}}"#, NOT_FOUND),
            // One refusal that names two remedies proves neither.
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"rateLimitExceeded"},{"reason":"forbiddenForNonOrganizer"}]}}"#,
                UNKNOWN,
            ),
            (
                false,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"},{"reason":"quotaExceeded"}]}}"#,
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"},{"reason":"forbiddenForNonOrganizer"}]}}"#,
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"forbiddenForNonOrganizer"},{"reason":"insufficientPermissions"}]}}"#,
                UNKNOWN,
            ),
            // Google's ErrorInfo in `details` counts like any other reason.
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"rateLimitExceeded"}],"details":[{"reason":"SERVICE_DISABLED"}]}}"#,
                UNKNOWN,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"rateLimitExceeded"}],"details":[{"reason":"RATE_LIMIT_EXCEEDED"}]}}"#,
                RATE_LIMITED,
            ),
            (
                true,
                "",
                r#"{"error":{"code":403,"errors":[{"reason":"accessNotConfigured"}],"details":[{"reason":"SERVICE_DISABLED"},{"links":[]}]}}"#,
                API_DISABLED,
            ),
            // Loose text never releases a record, alone or beside an error.
            (true, "rateLimitExceeded", "", UNKNOWN),
            (true, "", "HTTP 400 invalid argument", UNKNOWN),
            (
                true,
                "rateLimitExceeded",
                r#"{"error":{"code":409}}"#,
                UNKNOWN,
            ),
            (
                true,
                "rateLimitExceeded",
                r#"{"error":{"code": 503}}"#,
                UNKNOWN,
            ),
            (
                true,
                r#"{"error":{"code":400}}"#,
                r#"{"error":{"code":500}}"#,
                UNKNOWN,
            ),
            (true, "", r#"{"error":"rateLimitExceeded"}"#, UNKNOWN),
        ] {
            let Called::Failed {
                status: s,
                error: e,
            } = classify(Some(1), &[out.into(), err.into()], calendar)
            else {
                panic!("{out} {err}");
            };
            assert!(
                s == "authBlocked" && e.starts_with(error),
                "{out} {err}: {s} {e}"
            );
        }
        // gws's own exit statuses, each beside every kind of rejection.
        for (exit, body, error) in [
            (1, r#"{"error":{"code":429}}"#, RATE_LIMITED),
            (1, r#"{"error":{"code":400}}"#, BAD_REQUEST),
            (1, r#"{"error":{"code":401}}"#, SIGN_IN),
            (2, r#"{"error":{"code":429}}"#, UNKNOWN),
            (2, r#"{"error":{"code":400}}"#, UNKNOWN),
            (2, r#"{"error":{"code":401}}"#, SIGN_IN),
            (3, r#"{"error":{"code":429}}"#, UNKNOWN),
            (3, r#"{"error":{"code":400}}"#, BAD_REQUEST),
            (3, r#"{"error":{"code":401}}"#, UNKNOWN),
            (4, r#"{"error":{"code":429}}"#, UNKNOWN),
            (4, r#"{"error":{"code":400}}"#, UNKNOWN),
            (4, r#"{"error":{"code":401}}"#, UNKNOWN),
            (5, r#"{"error":{"code":429}}"#, UNKNOWN),
            (5, r#"{"error":{"code":400}}"#, UNKNOWN),
            (5, r#"{"error":{"code":401}}"#, UNKNOWN),
        ] {
            let Called::Failed { error: e, .. } =
                classify(Some(exit), &[body.into(), Vec::new()], true)
            else {
                panic!("{exit} {body}");
            };
            assert!(e.starts_with(error), "{exit} {body}: {e}");
        }
        let killed = classify(
            None,
            &[br#"{"error":{"code":400}}"#.to_vec(), Vec::new()],
            true,
        );
        assert!(matches!(killed, Called::Failed { error, .. } if error.starts_with(UNKNOWN)));
    }
}

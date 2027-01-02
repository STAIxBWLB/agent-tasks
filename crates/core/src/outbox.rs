//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{
    Status, Workspace,
    calendar::{Ledger, NoteEdit, all_note_paths},
    provider::{Called, names_a_key_twice},
    reason::{Reason, naming},
    simulation::Simulation,
    storage::{NoteFile, Unsynced, atomic, atomic_within},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use atask_frontmatter::Document;
use chrono::{Duration, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// What the age of an approval is measured against. The unit tests move it on
/// while atask reads the notes.
#[cfg(not(test))]
mod clock {
    pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
}
#[cfg(test)]
pub(crate) mod clock {
    use std::cell::{Cell, RefCell};
    type Seen = Box<dyn FnMut()>;
    thread_local! {
        pub(crate) static LATE: Cell<bool> = const { Cell::new(false) };
        pub(crate) static ON_READ: RefCell<Option<Seen>> = const { RefCell::new(None) };
        /// Whether a view has come to a call that it takes as made.
        pub(crate) static ASSUMED: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
        let late = chrono::Duration::minutes(if LATE.get() { 61 } else { 0 });
        chrono::Utc::now() + late
    }

    /// Called for every path in the workspace before it is read.
    pub(crate) fn read() {
        ON_READ.with_borrow_mut(|seen| {
            if let Some(seen) = seen {
                seen();
            }
        });
    }
}

const OUTBOX: &str = ".maru/today/outbox";
/// Neither atask nor the desktop app reads it.
const ENDED: &str = ".maru/today/outbox-ended";
pub(crate) const FAILED: &str = "simulated failure. Run google retry with this id";
const RELEASED_DELETE: &str = "previous outcome not recorded. Check the fixture before replay";

/// That a person approved sending this record as it is: its intent, the time and
/// the reviewed plan. It guards against accidents, it does not prove who did it.
/// Maru drops the field when it rewrites a record, which only holds the record.
pub(crate) const SEND_APPROVAL: &str = "sendApproval";
// Set before the live call of a task update whose note already carried its ID.
// The receipt can settle much later, so the record has to remember it.
const NOTE_LINKED: &str = "noteLinked";

/// Stands for every `lastError` of a record that only the desktop app may finish.
const WEB_ERROR: &str = "an error is recorded for this web action. Its text is in the record file";

// Missing and default list names may refer to the same list.
fn distinct_task_lists(a: Option<&str>, b: Option<&str>) -> bool {
    let explicit = |s: &&str| !s.is_empty() && *s != "@default";
    a.map(str::trim)
        .filter(explicit)
        .zip(b.map(str::trim).filter(explicit))
        .is_some_and(|(a, b)| a != b)
}

// A call without a list goes to the default list, so both name one task. A
// blank list is not a name and matches nothing.
fn task_list(list: Option<&str>) -> &str {
    list.unwrap_or("@default")
}

// A live call goes to the record's list, so its note may not name another one.
// A note that has the ID and names no list has its task on the default one.
fn check_call_list(path: &str, data: &Value, doc: &Document) -> Result<()> {
    let named = text(doc, "googleTaskListId");
    let linked = text(doc, "googleTaskId").is_some();
    let noted = (named.as_deref()).or_else(|| linked.then(|| task_list(None)));
    let list = task_list(data["googleTaskListId"].as_str().map(str::trim));
    ensure!(
        noted.is_none_or(|noted| task_list(Some(noted)) == list),
        naming!(
            [path],
            "the note at {path:?} {}, but the queued change is for the task on {list:?}, so nothing was sent. Set the note's googleTaskListId to the list the task belongs on. If that is not the record's list, keep the record held and reconcile both",
            match &named {
                Some(named) => format!("names task list {named:?}"),
                None => format!("names no task list, which means {:?}", task_list(None)),
            }
        )
    );
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Record {
    path: PathBuf,
    pub data: Value,
}

pub(crate) enum Replay {
    Discard,
    LinkedPatch(String),
    Apply {
        receipt: Option<String>,
        targets: Vec<String>,
    },
}

/// What atask 0.2.0 saved for a failure of any kind. In the offline fixture
/// nothing was applied, but a live call may have been.
const OLD_FAILURE: &str = "previous attempt failed";

/// The extension of a saved attempt whose record file could not be read.
const ATTEMPT: &str = "attempt";

/// The file of a record is there, but does not show whose record it is.
struct Unreadable;

/// The text of a file, `None` if the file is gone, also because its folder is no
/// folder any more. Nothing but a regular file is
/// opened: a pipe that nobody writes to would hold the drain and its lock.
fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, Unreadable> {
    let gone = |error: &std::io::Error| {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        matches!(error.kind(), NotFound | NotADirectory)
    };
    match fs::symlink_metadata(path) {
        Err(error) if gone(&error) => return Ok(None),
        Ok(file) if file.is_file() => {}
        _ => return Err(Unreadable),
    }
    match fs::read(path) {
        Err(error) if gone(&error) => Ok(None),
        text => text.map(Some).map_err(|_| Unreadable),
    }
}

/// The JSON object in a file, `None` if the file is gone. One that names a key
/// twice does not show what it was: `Value` keeps only the last, which could
/// hide a `webActionId`.
fn read_object(path: &Path) -> Result<Option<Value>, Unreadable> {
    let Some(text) = read_regular(path)? else {
        return Ok(None);
    };
    (serde_json::from_slice(&text).ok())
        .filter(Value::is_object)
        .filter(|_| names_a_key_twice(&text).is_ok_and(|twice| !twice))
        .map(Some)
        .ok_or(Unreadable)
}

/// What is in the file of a record after its call. Another program can write it
/// at any time, so it is read once, and all that follows goes by that reading.
#[derive(Debug, PartialEq)]
enum Left {
    /// The record as it was saved before the call.
    Ours,
    /// The state before that, or after a call that was made another state of the
    /// same change. It is no newer change.
    Stale,
    Gone,
    /// The record of a desktop web action, which atask never writes.
    Web,
    /// Another change.
    Other(Value),
    /// It does not show whose record it is.
    Unclear,
    /// Nothing, and the record could not be written back, for this cause.
    Lost(String),
}

fn web_action(data: &Value) -> bool {
    let action = &data["webActionId"];
    !action.is_null() && action != ""
}

/// What a person does about a record whose file is gone, which no view shows.
const GONE: &str = "Follow \"A record file that is gone after its call\" in docs/live-run.md before any other call";

/// After `google confirm`, with the ID of the record.
const SETTLE_AFTER: &str = "then google drain --dry-run --settle-only and google drain --settle-only with the name it shows for";

/// After a person edited a record or its note, only the view knows what comes next.
pub(crate) const VIEW_NEXT: &str = "run google drain --dry-run, which shows the next step";

/// After a repair that the text before it names, with the real client. Until
/// that is done, `google approve` would refuse the record.
const SHOW_NEXT: &str = "Then run google drain --dry-run again, which shows the next step. To give this change up instead, follow \"Ending a record\" in docs/live-run.md";

/// How a hold without a next step ends. It must not name the statement the
/// command takes, which the person has to check first.
pub(crate) const GIVE_UP: &str =
    "To give this change up instead, follow \"Ending a record\" in docs/live-run.md";

/// Said of a change that needs no call any more.
const RECEIPT_WAITS: &str =
    "The record has a receipt, and google drain --dry-run shows what becomes of it";

/// Said of a change whose program did not finish its note.
const ONLY_PREPARED: &str = "atask does not send this kind of calendar change, one that was only prepared, with provider: gws, and no approval or option lifts that";

/// Said of an insert. Only the publication of a reviewed plan approves one.
const PLANNED: &str = "atask sends this kind of calendar change, a new event, only as part of a reviewed plan, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. google approve does not take it";

/// Said of a delete. Like the text of an update it says nothing about the ledger.
const PLANNED_DELETE: &str = "atask sends this kind of calendar change, the delete of an event, only as part of a reviewed plan, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. google approve does not take it";

/// Said of the update of an event with a saved ID. It names both conditions and
/// not which one is met, because it is said without a look at the ledger.
const SAVED_EVENT: &str = "atask sends this kind of calendar change, an update, only with an approval. If the ledger has an entry for its event, only the reviewed plan that queued it gives one, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. If the ledger has none, only google approve does, as \"Sending one record\" there says. google approve checks that first, and says why if it does not take the record";

/// Said with every hold of a web record. It must not call the app safe: the app
/// also sends what atask cannot see (issue #50).
const WEB_RISK: &str = "Opening the app can send more than atask shows, so read \"Records of web actions\" in docs/outbox-recovery.md first";

impl Record {
    pub fn id(&self) -> &str {
        self.data["id"].as_str().unwrap()
    }

    /// Maru keeps the record of a web action as evidence until it has
    /// acknowledged that action. Any value counts, also an ID that Maru itself
    /// would not hold, because atask cannot tell what it means.
    pub fn web_action(&self) -> bool {
        web_action(&self.data)
    }

    fn check_writable(&self) -> Result<()> {
        ensure!(
            !self.web_action(),
            "record {} belongs to a web action of the desktop app (Maru), so atask does not write or remove it. Run google drain --dry-run, which names its next step",
            self.id()
        );
        Ok(())
    }

    /// Why atask leaves this record to Maru, if it does.
    fn web_hold(&self, sim: &Simulation) -> Option<String> {
        if !self.web_action() || self.data["status"] == "synced" {
            return None;
        }
        let mismatch = if sim.receipt(&self.data).is_err() {
            "It no longer matches its receipt, so what its call changed is unknown and other records may wait for it. "
        } else {
            ""
        };
        Some(format!(
            "record {} belongs to a web action (webActionId in its file), which only the desktop app (Maru) may finish. atask does not send, settle, discard or change it. {mismatch}Leave the record as it is. {WEB_RISK}",
            self.id()
        ))
    }

    pub fn discard_unsent(&self, ws: &Workspace) -> Result<()> {
        self.check_writable()?;
        if ws.preview {
            return Ok(());
        }
        fs::remove_file(&self.path).with_context(|| {
            let id = self.id();
            if self.data["status"] == "prepared" {
                format!("cannot remove unsent prepared record {id}. Check outbox permissions and run google drain --dry-run, which shows its next step")
            } else {
                format!("cannot remove superseded record {id}. Check outbox permissions and run calendar sync --dry-run")
            }
        })
    }

    /// The record that the text of the file at `path` holds.
    fn parse(path: PathBuf, text: &[u8]) -> Result<Record> {
        let data: Value = serde_json::from_slice(text)
            .with_context(|| format!("repair malformed outbox record {}", path.display()))?;
        ensure!(
            !names_a_key_twice(text)?,
            "{} names a key twice, and only the last one would count. \"Rules for every live drain\" in docs/live-run.md says what can be done. Every google command and calendar sync are refused until then",
            path.display()
        );
        let id = data["id"]
            .as_str()
            .context("missing outbox id. Restore the record")?;
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                && path.file_stem().unwrap() == id,
            "outbox id mismatch. Restore matching record and filename"
        );
        ensure!(
            matches!(
                data["op"].as_str(),
                Some(
                    "complete"
                        | "reopen"
                        | "upsert"
                        | "delete"
                        | "calendarUpsert"
                        | "calendarDelete"
                )
            ) && matches!(
                data["status"].as_str(),
                Some("prepared" | "ready" | "syncing" | "synced" | "authBlocked" | "retryNeeded")
            ) && data["taskPath"].is_string()
                && data["googleTaskId"].is_string(),
            "unsupported outbox record {id}. Check its operation, status, taskPath and googleTaskId"
        );
        check_destination(&data, &path)?;
        Ok(Record { path, data })
    }

    /// Whether this is what `save_apart` leaves, going by its content.
    fn saved_attempt(&self) -> bool {
        self.effect_unrecorded()
            && self.data["status"] == "authBlocked"
            && !self.web_action()
            && self.data[SEND_APPROVAL].is_null()
    }

    fn save(&self, ws: &Workspace) -> Result<()> {
        self.check_writable()?;
        if ws.preview {
            return Ok(());
        }
        atomic_within(&self.path, &serde_json::to_vec_pretty(&self.data)?, false)
            .context("cannot save outbox status. Check permissions and inspect google status before retrying")
    }

    /// Save after a call, which is evidence also if the file is gone by then.
    fn save_result(&self, ws: &Workspace) -> Result<()> {
        if !ws.preview && !self.path.try_exists().unwrap_or(true) {
            return self.restore();
        }
        self.save(ws)
    }

    /// Write back the file of this record, which was gone after its call. One
    /// that another program put there since then is not written over, and an
    /// outbox that is gone itself is not made again for this one record.
    fn restore(&self) -> Result<()> {
        atomic_within(&self.path, &serde_json::to_vec_pretty(&self.data)?, true).with_context(|| {
            format!(
                "the call of record {} may have been applied, but its file was removed while the call ran and cannot be written back to {}. Check that the outbox is there and its permissions. {GONE}",
                self.id(),
                self.path.display()
            )
        })
    }

    /// Save beside the file of this record, which another program left so that
    /// it does not show whose record it is. `Workspace::records` refuses the
    /// outbox until a person has settled that.
    fn save_apart(&self) -> Result<()> {
        let path = self.path.with_extension(ATTEMPT);
        let text = serde_json::to_vec_pretty(&self.data)?;
        atomic_within(&path, &text, true).map_err(|error| {
            if error.is::<Unsynced>() {
                let said = format!(
                    "the call of record {} may have been applied, but its file could not be read or written back after the call. The attempt is in {}, but the outbox folder could not be synced, so that file can be lost if the computer stops now. Check permissions, leave both files as they are and make no other call until you have followed \"A record file that could not be read after its call\" in docs/live-run.md",
                    self.id(),
                    path.display()
                );
                return error.context(said);
            }
            // A copy goes to the place of the record, never to the one above.
            let next = if matches!(read_regular(&self.path), Ok(None)) {
                format!("The file of the record was {}. {GONE}", self.path.display())
            } else {
                "Leave the file as it is and make no other call until you know what this one did"
                    .into()
            };
            error.context(format!(
                "the call of record {} may have been applied, but its file could not be read or written back after the call, and the attempt cannot be saved in {}. Check permissions. {next}",
                self.id(),
                path.display()
            ))
        })
    }

    /// What the call left, going by one reading of the file. `before` is the
    /// record before the attempt was saved.
    fn left(&self, now: Result<Option<Value>, Unreadable>, before: &str, made: bool) -> Left {
        let data = match now {
            Ok(Some(data)) => data,
            Ok(None) => return Left::Gone,
            Err(Unreadable) => return Left::Unclear,
        };
        let (text, ours) = (data.to_string(), self.data.to_string());
        if text == ours {
            Left::Ours
        } else if text == before {
            Left::Stale
        } else if web_action(&data) {
            Left::Web
        } else if made && crate::simulation::intent(&data) == crate::simulation::intent(&self.data)
        {
            Left::Stale
        } else {
            Left::Other(data)
        }
    }

    /// Writes this record back where the call left no newer change, at once,
    /// before anything else can fail. If that fails, another program can have put
    /// a file there, and nothing says whose it is.
    fn write_back(&self, ws: &Workspace, left: Left) -> Left {
        let written = match left {
            Left::Stale => self.save(ws),
            Left::Gone => self.restore(),
            left => return left,
        };
        match written {
            Ok(()) => Left::Ours,
            Err(error) if matches!(read_regular(&self.path), Ok(None)) => {
                Left::Lost(error.root_cause().to_string())
            }
            Err(_) => Left::Unclear,
        }
    }

    /// The call used the approval up, also if this newer file still has it. No
    /// other can have been given: the drain holds the lock that `google approve`
    /// needs.
    fn use_up(mut self, ws: &Workspace) -> Result<()> {
        let fields = self.data.as_object_mut().unwrap();
        if fields.remove(SEND_APPROVAL).is_none() {
            return Ok(());
        }
        self.save(ws)
    }

    /// Refuses a record whose change is recorded as applied, also one that no
    /// longer matches its receipt.
    fn check_unsettled(&self, ws: &Workspace, sim: &Simulation) -> Result<()> {
        if self.data["status"] != "synced" && !sim.has_receipt(self.id()) {
            return Ok(());
        }
        // What a finished record is told does not depend on the ledger, so one
        // that cannot be read does not hide it.
        let ledger = if self.data["status"] == "synced" {
            Ledger::default()
        } else {
            Ledger::load(ws)?
        };
        let reason = match self.check_replay(ws, sim, &ledger, false) {
            Err(error) => Reason::of(&error),
            Ok(_) => Reason::plain(format!(
                "record {} already has a receipt. {}",
                self.id(),
                self.settle_step()
            )),
        };
        bail!(Claims::read(ws).reason(ws, sim, self, reason))
    }

    /// A person's statement holds for the version of the record they saw.
    fn check_intent(&self, expected: &str) -> Result<()> {
        ensure!(
            crate::simulation::intent(&self.data) == expected,
            "record {} changed since its intent was shown. Run google status again and check the provider before you repeat this command",
            self.id()
        );
        Ok(())
    }

    /// Selects this version of the record for a drain.
    fn name(&self) -> String {
        format!("{}={}", self.id(), crate::simulation::intent(&self.data))
    }

    /// The drain that only settles this record from its receipt. It carries the
    /// name because `gws` refuses a drain without one.
    fn settle_command(&self) -> String {
        format!("google drain --settle-only -- {}", self.name())
    }

    /// The next step for a record that only has to be settled.
    fn settle_step(&self) -> String {
        format!(
            "Run google drain --dry-run --settle-only -- {}, which shows what that drain does with this record. If it shows settle, run {}, which settles it and makes no call",
            self.name(),
            self.settle_command()
        )
    }

    pub fn calendar(&self) -> bool {
        matches!(
            self.data["op"].as_str(),
            Some("calendarUpsert" | "calendarDelete")
        )
    }

    fn new_insert(&self) -> bool {
        matches!(self.data["op"].as_str(), Some("calendarUpsert" | "upsert"))
            && self.data["googleTaskId"] == ""
    }

    fn uncertain(&self, sim: &Simulation) -> bool {
        // Only known no-effect failures can authorize another call. This also
        // fences new inserts on malformed or future outcome markers, and on an
        // empty one: a failed call that printed nothing leaves that.
        let error = &self.data["lastError"];
        if error.is_null() || self.replaces_task() {
            return false;
        }
        match error.as_str() {
            Some(FAILED | "simulated failure" | "simulated auth failure") => false,
            Some(OLD_FAILURE) => sim.live(),
            Some(e) if crate::provider::no_effect(e) => false,
            // Real Google could have applied what came before that retry.
            Some(RELEASED_DELETE) => sim.live() || self.data["op"] != "calendarDelete",
            _ => true,
        }
    }

    /// An update that a person turned into a new task. Its status and lastError
    /// are those of the update, so they say nothing about the insert. The drain
    /// removes the mark with the approval before the first call, so it also
    /// counts after the hour of that approval. On any record but the one it was
    /// given to, it says nothing.
    fn replaces_task(&self) -> bool {
        let approval = &self.data[SEND_APPROVAL];
        self.data["op"] == "upsert"
            && self.new_insert()
            && approval["newItem"] == true
            && approval["intent"] == crate::simulation::intent(&self.data)
    }

    /// Whether a call already used the approval on this record. Then the file is
    /// one from before that call, so its status and lastError, and a new task in
    /// place of an update, say nothing about what the call did.
    fn outlived_call(&self, sim: &Simulation) -> bool {
        let at = self.data[SEND_APPROVAL]["approvedAt"].as_str();
        at.is_some_and(|at| sim.used_approval(self.id(), at))
    }

    /// Whether the provider may have applied this change, going by the record
    /// and the approvals that were used. The text of a hold and `google confirm`
    /// share this one test.
    fn may_have_been_applied(&self, sim: &Simulation) -> bool {
        if self.outlived_call(sim) {
            return true;
        }
        if self.replaces_task() {
            return false;
        }
        let error = self.data["lastError"].as_str().unwrap_or_default();
        match self.data["status"].as_str().unwrap() {
            // A preparation was never sent, whatever its lastError claims.
            "prepared" => false,
            "syncing" => true,
            _ => {
                self.uncertain(sim)
                    && error != crate::provider::NOT_FOUND
                    && !crate::provider::permission_denied(error)
            }
        }
    }

    // A delete that found no item has nothing left to do.
    pub fn nothing_to_delete(&self) -> bool {
        matches!(self.data["op"].as_str(), Some("delete" | "calendarDelete"))
            && self.data["status"] != "prepared"
            && self.data["lastError"] == crate::provider::NOT_FOUND
    }

    // On the fixture only a restored receipt settles these.
    fn effect_unrecorded(&self) -> bool {
        self.data["lastError"].as_str().is_some_and(|e| {
            [
                "provider_outcome_unknown:",
                "provider_succeeded_local_commit_failed:",
                "write_back_failed:",
            ]
            .iter()
            .any(|marker| e.starts_with(marker))
        })
    }

    // The live call of this record may have landed, and only a person can say.
    pub fn awaits_confirmation(&self, sim: &Simulation) -> bool {
        sim.live() && self.may_have_been_applied(sim) && !sim.has_receipt(self.id())
    }

    /// A calendar change without a receipt, with the real client. Until it is
    /// `approved`, atask does not send it, and only the commands say whether they
    /// take it, so it waits for no other record, and `check_replay` gives it
    /// `calendar_hold` before the ledger or a note is looked at: both can differ
    /// with the records that a drain settles before it. Only a prepared insert
    /// has its note looked up first: a drain drops one that never landed.
    pub(crate) fn decided_alone(&self, sim: &Simulation) -> bool {
        sim.live() && self.calendar() && !sim.has_receipt(self.id())
    }

    /// A queued calendar change, with the real client: the only ones that take an
    /// approval. The program that prepared a record did not finish its note, so
    /// that is none.
    fn queued(&self, sim: &Simulation) -> bool {
        self.decided_alone(sim)
            && !self.web_action()
            && !matches!(self.data["status"].as_str(), Some("prepared" | "synced"))
    }

    fn queued_upsert(&self, sim: &Simulation) -> bool {
        self.queued(sim) && self.data["op"] == "calendarUpsert"
    }

    /// The one of an event with a saved ID, whatever the ledger has.
    fn saved_update(&self, sim: &Simulation) -> bool {
        self.queued_upsert(sim) && !self.new_insert()
    }

    /// The only calendar change that `google approve` takes. Every place that lets
    /// one through asks here with the ledger as it is then: once the event has an
    /// entry, only the approval of a plan counts.
    fn unbound_update(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        self.saved_update(sim) && ledger.unbound(&self.data)
    }

    // Google refused this task change, so it had no effect. The record stays
    // held, but nothing has to wait for it.
    fn refused_task(&self, sim: &Simulation) -> bool {
        let error = self.data["lastError"].as_str().unwrap_or_default();
        sim.live()
            && !self.calendar()
            && (error == crate::provider::NOT_FOUND || crate::provider::permission_denied(error))
    }

    // A saved ID without a binding remains unfinished in every unsynced
    // state. Only an empty-ID insert needs evidence of an attempted call.
    pub(crate) fn unfinished_insert(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
    ) -> bool {
        let r = &self.data;
        if r["status"] == "synced" {
            return false;
        }
        if self.new_insert() {
            return self.outlived_call(sim)
                || (r["status"] == "syncing" && !self.replaces_task())
                || (self.uncertain(sim) && !self.refused_task(sim))
                || sim.has_receipt(self.id())
                || (r["status"] == "prepared" && !self.preparation_conflicts(sim).is_empty());
        }
        ledger.unbound(r) || (r["op"] == "upsert" && !ws.task_linked(r))
    }

    fn missing_calendar_note(&self, ws: &Workspace, sim: &Simulation) -> Option<Reason> {
        let path = self.data["taskPath"].as_str().unwrap();
        if self.data["op"] != "calendarUpsert" || ws.fixture_note(path).is_ok_and(|p| p.is_file()) {
            return None;
        }
        // A receipt can settle at the new path of its note, and its own checks
        // say why one does not. Without one the real client needs the note only
        // for a preparation, which a drain may drop.
        if sim.has_receipt(self.id())
            || self.data["status"] != "prepared" && self.decided_alone(sim)
        {
            return None;
        }
        let status = self.data["status"].as_str().unwrap();
        Some(naming!(
            [path],
            "{status} calendar upsert {} has no accessible note at {path:?}. Put the note back at that path and run google drain --dry-run, which shows what a drain then does with the record. Move the note again only when the record is synced or gone",
            self.id()
        ))
    }

    pub fn never_sent(&self, sim: &Simulation) -> bool {
        let r = &self.data;
        r["status"] == "ready" && self.preparation_conflicts(sim).is_empty()
    }

    fn preparation_conflicts(&self, sim: &Simulation) -> Vec<&'static str> {
        let r = &self.data;
        let mut conflicts = Vec::new();
        match r["attempts"].as_u64() {
            Some(0) => {}
            Some(_) => conflicts.push("attempts is nonzero"),
            None => conflicts.push("attempts is missing or invalid"),
        }
        if !r["lastError"].is_null() {
            conflicts.push("lastError is set");
        }
        if !r["nextRetryAt"].is_null() {
            conflicts.push("nextRetryAt is set");
        }
        if sim.has_receipt(self.id()) {
            conflicts.push("a receipt exists");
        }
        if self.outlived_call(sim) {
            conflicts.push("a call used its approval");
        }
        conflicts
    }

    // With the fixture, only Q1 permits a live link to authorize a PATCH without
    // a receipt. The real client takes an approval instead.
    // A damaged receipt must go through the ordinary verification failure.
    pub(crate) fn link_retry(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        let r = &self.data;
        !sim.live()
            && ledger.unbound(r)
            && r["status"] == "retryNeeded"
            && !sim.has_receipt(self.id())
            && (r["lastError"].is_null()
                || r["lastError"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("write_back_failed:")))
    }

    // The saved ID and the one of the receipt.
    fn items(&self, sim: &Simulation) -> Vec<String> {
        let saved = self.data["googleTaskId"].as_str().map(str::to_owned);
        let receipt = sim.receipt(&self.data).ok().flatten();
        (saved.into_iter().chain(receipt))
            .filter(|id| !id.is_empty())
            .collect()
    }

    // Only a due retryNeeded record replays on drain alone.
    fn due(&self) -> bool {
        let r = &self.data;
        r["status"] == "retryNeeded"
            && r["nextRetryAt"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|t| t <= Utc::now())
    }

    // One message for every task change with an unknown live outcome.
    // The command runs as printed in a POSIX shell once REMOTE_ID is set. It is
    // shown only when `google confirm` accepts the record as it is on disk.
    // What to check and how to release a record is in docs/live-run.md.
    fn live_recovery(&self, ws: &Workspace, sim: &Simulation) -> Reason {
        let id = self.id();
        let used = self.used_before(sim);
        let first = format!(
            "uncertain or interrupted record {id} has no matching receipt{used}, so the gws call may or may not have been applied. First follow"
        );
        const STEPS: &str = "of \"Recovering an uncertain live call\" in docs/live-run.md: keep the desktop app closed, make sure no gws or node process from that call is still running";
        // `Claims::reason` replaces this text where the hold leaves atask.
        if let Err(refusal) = ws.confirmable(sim, self, None) {
            return Self::refused(&refusal).map(|refused| {
                format!(
                    "{first} steps 1 to 3 {STEPS}. {refused}. Otherwise keep the record held, or give it up as \"Ending a record\" there says"
                )
            });
        }
        let (confirm, note) = self.confirm_command();
        let unknown = self.id_unchecked();
        Reason::plain(format!(
            "{first} steps 1 to 4 {STEPS} and check the original note. If the effect was applied, set REMOTE_ID to the ID of the item it changed and run `{confirm}`, {SETTLE_AFTER} {id}{unknown}. Otherwise keep the record held and follow step 5 there{note}"
        ))
    }

    /// Why a record can wait for a confirmation that its own fields do not ask for.
    fn used_before(&self, sim: &Simulation) -> &'static str {
        if self.outlived_call(sim) {
            " and its file still has an approval that a call already used"
        } else {
            ""
        }
    }

    /// What an offered confirmation of an insert without a saved ID leaves open.
    fn id_unchecked(&self) -> &'static str {
        if self.new_insert() {
            ". Before it saves anything, it also checks that ID against the notes and the ledger, which nothing can do before the ID is known"
        } else {
            ""
        }
    }

    /// Whether the file still holds this record. Two values are equal in any key
    /// order, and the intent is not, so this compares their text.
    fn unchanged(&self) -> bool {
        let now = read_object(&self.path).ok().flatten();
        now.map(|now| now.to_string()) == Some(self.data.to_string())
    }

    /// Why no confirmation is offered. The refusal can be one that a person can
    /// correct, such as a moved note.
    fn refused(refusal: &anyhow::Error) -> Reason {
        if refusal.is::<Claimed>() {
            return Reason::plain(format!(
                "As it is now, the record cannot be confirmed: {refusal}"
            ));
        }
        Reason::of(refusal).map(|refusal| {
            format!(
                "As it is now, the record cannot be confirmed: {refusal}. If you can correct that, run google drain --dry-run afterwards, which then shows the command that confirms it"
            )
        })
    }

    /// The command that records an applied effect once REMOTE_ID is set, and
    /// what it leaves to the person.
    fn confirm_command(&self) -> (String, &'static str) {
        let root = self.root();
        let confirm = format!(
            "{} google confirm --intent {} --remote-id=\"$REMOTE_ID\" -- {}",
            command(root),
            crate::simulation::intent(&self.data),
            self.id()
        );
        (confirm, command_note(root))
    }

    fn root(&self) -> &Path {
        // .maru/today/outbox/<id>.json -> workspace root
        self.path.ancestors().nth(4).unwrap_or(Path::new("."))
    }

    // A hold for another reason still says how to settle a live call that may
    // have landed.
    fn with_live_recovery(&self, ws: &Workspace, sim: &Simulation, reason: Reason) -> Reason {
        if let Some(reason) = self.web_hold(sim) {
            Reason::plain(reason)
        } else if self.awaits_confirmation(sim) {
            reason.and(&self.live_recovery(ws, sim))
        } else {
            reason
        }
    }

    /// Whether the approval on this record still holds for one call.
    fn approval(&self, sim: &Simulation, ledger: &Ledger) -> Result<(), &'static str> {
        let approval = &self.data[SEND_APPROVAL];
        let age = approval["approvedAt"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| clock::now().signed_duration_since(t));
        if self.calendar() && !self.calendar_approval(sim, ledger) {
            Err("It has none for such a calendar change")
        } else if approval.is_null() {
            Err("It has none")
        } else if approval["intent"] != crate::simulation::intent(&self.data) {
            Err("The record is no longer the one that was approved")
        } else if self.outlived_call(sim) {
            Err("A call already used its approval")
        } else if age.is_none_or(|age| age < Duration::zero() || age > Duration::hours(1)) {
            Err("The approval is not from the last hour")
        } else {
            Ok(())
        }
    }

    /// Whether the approval is of the kind that this calendar change takes: the
    /// one of a published plan, or without an entry for the event the one of
    /// `google approve`. Neither counts for the other. A plan was compared with
    /// the calendar before any call, so it says nothing about what one left.
    fn calendar_approval(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        let plan = &self.data[SEND_APPROVAL]["plan"];
        if self.unbound_update(sim, ledger) {
            return plan.is_null();
        }
        // As a preview prints it.
        let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        let plan = plan.as_str().unwrap_or_default();
        plan.len() == 64 && plan.bytes().all(hex) && self.queued(sim) && self.never_sent(sim)
    }

    /// Said instead of a hold, which a calendar change with a current approval
    /// does not have. `what` is what the command cannot do.
    fn still_approved(&self, sim: &Simulation, ledger: &Ledger, what: &str) -> Result<()> {
        ensure!(
            !self.calendar() || !self.approved(sim, ledger),
            "record {} {what}, because it has an approval that no call has used yet, so nothing was changed. google drain --dry-run -- {} shows whether a drain sends it",
            self.id(),
            self.name()
        );
        Ok(())
    }

    fn approved(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        sim.live() && self.approval(sim, ledger).is_ok()
    }

    /// Every record that needs a call passes here, in a drain, in its view and
    /// in calendar sync. With the real client it takes the approval of a
    /// person, for one call. `check` looks at its note and the ledger: an
    /// approval is offered only where `google approve` gives it.
    pub(crate) fn check_send<T>(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        check: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if !sim.live() {
            return check();
        }
        // Whatever the note and the switch of the tests say, so they are not
        // read. A record with a receipt needs no call and does not get here.
        if self.calendar() {
            ensure!(self.approved(sim, ledger), "{}", self.calendar_hold(sim));
            return check();
        }
        let checked = check();
        let Err(why) = self.approval(sim, ledger) else {
            let replay = checked?;
            self.check_note_list(ws, sim)?;
            return Ok(replay);
        };
        // The hour can have ended after `check_replay`, which says this first
        // of a record without an approval.
        if self.awaits_confirmation(sim) {
            bail!(self.live_recovery(ws, sim));
        }
        let said = self.last_answer(ws, sim);
        match (checked, said) {
            (Ok(_), Some(said)) => bail!(said.and(&self.approve_step(ws, sim))),
            (Err(error), Some(said)) => bail!(said.and(&Reason::of(&error))),
            (Ok(replay), None) if sim.sends() => Ok(replay),
            (Ok(_), None) => bail!(self.approve_step(ws, sim).map(|step| format!(
                "record {} needs a provider call, and atask makes none with provider: gws without a current approval, so it was not sent or changed. {why}. {step}",
                self.id()
            ))),
            (Err(error), None) => Err(error),
        }
    }

    /// The one reason of every calendar change without a receipt, with the real
    /// client. It takes neither the workspace nor the ledger, so that no view,
    /// drain or command can find another one. For the same reason it says that
    /// `google approve` and `google confirm` decide, and not whether they take
    /// the record.
    fn calendar_hold(&self, sim: &Simulation) -> String {
        let id = self.id();
        let sends = self.sends_when(sim);
        let used = self.used_before(sim);
        let (call, check, found) = if self.may_have_been_applied(sim) {
            if self.data["status"] == "prepared" {
                return format!(
                    "record {id} is held. Its gws call may or may not have been applied{used}, and google confirm takes no record that is only prepared. {sends}. First follow steps 1 to 3 of \"Recovering an uncertain live call\" in docs/live-run.md. {GIVE_UP}"
                );
            }
            (
                "Its gws call may or may not have been applied",
                "First follow steps 1 to 3 of \"Recovering an uncertain live call\" in docs/live-run.md. If the change was applied",
                "the ID of the event it changed",
            )
        } else if self.nothing_to_delete() {
            (
                "The provider did not find the event it deletes",
                "Check the calendarId and the googleTaskId in google status, and that the gws login can open that calendar. If all of that is right and only the event is gone",
                "that googleTaskId",
            )
        } else {
            return format!("record {id} is held. {sends}. {GIVE_UP}");
        };
        let (confirm, note) = self.confirm_command();
        format!(
            "record {id} is held. {call}{used}. {sends}. {check}, set REMOTE_ID to {found} and run `{confirm}`, {SETTLE_AFTER} {id}. google confirm checks the record, the notes and the ledger first, and says why if it does not take the record. {GIVE_UP}{note}"
        )
    }

    fn sends_when(&self, sim: &Simulation) -> &'static str {
        if self.saved_update(sim) {
            SAVED_EVENT
        } else if self.queued_upsert(sim) {
            PLANNED
        } else if self.queued(sim) {
            PLANNED_DELETE
        } else {
            ONLY_PREPARED
        }
    }

    /// `calendar_hold` for a change that no drain drops. The commands ask here
    /// before they read the ledger, which may be what is broken.
    fn calendar_refusal(&self, ws: &Workspace, sim: &Simulation) -> Option<String> {
        if self.data["status"] == "synced" || !self.decided_alone(sim) {
            return None;
        }
        let dropped = self.data["status"] == "prepared"
            && self.new_insert()
            && self.preparation_conflicts(sim).is_empty()
            && ws.prepared_landed(self).is_ok_and(|landed| !landed);
        (!dropped).then(|| self.calendar_hold(sim))
    }

    /// The task list that the note of a task upsert names, null for none.
    fn note_list(&self, ws: &Workspace) -> Option<Value> {
        if self.data["op"] != "upsert" {
            return None;
        }
        let note = ws.task_note(self.data["taskPath"].as_str()?).ok()?;
        Some(json!(text(&note, "googleTaskListId")))
    }

    /// The person compared the note as it was, and the record does not show
    /// which list that named. Transitions compare the two before every call.
    fn check_note_list(&self, ws: &Workspace, sim: &Simulation) -> Result<()> {
        let now = self.note_list(ws);
        let then = self.data[SEND_APPROVAL].get("noteList");
        if now.as_ref() == then {
            return Ok(());
        }
        let named = |list: Option<&Value>| match list.and_then(Value::as_str) {
            Some(list) => format!("task list {list:?}"),
            None => "no task list".to_owned(),
        };
        // The statement about an earlier call goes with the approval.
        let next = if self.awaits_confirmation(sim) {
            self.live_recovery(ws, sim)
        } else {
            self.approve_step(ws, sim)
        };
        let path = self.data["taskPath"].as_str().unwrap();
        let changed = naming!(
            [path],
            "the note at {path:?} names {} and named {} when record {} was approved, so nothing was sent. Compare the two lists",
            named(now.as_ref()),
            named(then),
            self.id()
        );
        bail!(changed.and(&next));
    }

    /// What an earlier call left to repair or to wait for, with the real
    /// client and when nothing was applied.
    fn last_answer(&self, ws: &Workspace, sim: &Simulation) -> Option<Reason> {
        let id = self.id();
        let status = self.data["status"].as_str().unwrap();
        if self.replaces_task() {
            return None;
        }
        self.provider_refusal(ws, sim).or_else(|| {
            (!matches!(status, "ready" | "prepared") && !self.due()).then(|| {
                Reason::plain(format!(
                    "record {id} is {status} and has no receipt. Inspect it with google status"
                ))
            })
        })
    }

    /// Something at the provider that a person has to repair before any call for
    /// this task change.
    fn provider_refusal(&self, ws: &Workspace, sim: &Simulation) -> Option<Reason> {
        let r = &self.data;
        let id = self.id();
        let error = r["lastError"].as_str().unwrap_or_default();
        if r["status"] == "prepared" {
            return None;
        }
        if crate::provider::permission_denied(error) {
            return Some(Reason::plain(format!(
                "the provider refused the request of record {id}, so nothing was applied. lastError in google status names the access to restore first"
            )));
        }
        if error == crate::provider::NOT_FOUND {
            // An insert has no item yet, and the note of a delete may be
            // gone or linked to something else by now.
            let (confirm, note) = self.confirm_command();
            let mut named = vec![];
            let (target, check, gone) = if self.nothing_to_delete() {
                let done = match ws.confirmable(sim, self, None) {
                    Ok(_) => format!(
                        "set REMOTE_ID to that googleTaskId and run `{confirm}`, {SETTLE_AFTER} {id}{note}"
                    ),
                    Err(refusal) => {
                        let refused = Self::refused(&refusal);
                        named = refused.notes().to_vec();
                        refused.to_string()
                    }
                };
                (
                    "the item or its list".to_owned(),
                    "the list and the googleTaskId, and that the gws login can open the list"
                        .to_owned(),
                    format!(
                        "If all of that is right and only the item is gone, nothing is left to delete: {done}. Otherwise restore what is missing"
                    ),
                )
            } else if self.new_insert() {
                (
                    "the list".to_owned(),
                    "the list and that the gws login can open it".to_owned(),
                    "If it is gone for good, reconcile the note by hand".to_owned(),
                )
            } else {
                (
                    "the item or its list".to_owned(),
                                            "the list and the googleTaskId, that the gws login can open them, and that the note still carries that ID".to_owned(),
                    if r["op"] == "upsert" {
                        // `approve_command` says what to do then.
                        String::new()
                    } else {
                        "If it is gone for good, reconcile the note by hand".to_owned()
                    },
                )
            };
            return Some(naming!(
                named,
                "the provider did not find {target} for record {id}, so nothing was applied. In google status check {check}{}{gone}",
                if gone.is_empty() { "" } else { ". " }
            ));
        }
        None
    }

    /// How a record gets sent with the real client, when nothing else keeps it.
    fn approve_step(&self, ws: &Workspace, sim: &Simulation) -> Reason {
        match self.approve_command(ws, sim) {
            Ok(command) => Reason::plain(command),
            Err(why) => Reason::of(&why)
                .map(|why| format!("As it is now, it cannot be approved, because {why}")),
        }
    }

    /// Shown only when `google approve` accepts the record as it is on disk: a
    /// view can already have settled a receipt that the command still finds, or
    /// hold one of a call that only the drain would make. It
    /// carries neither `--not-applied` nor `--new-item`: both state something
    /// that only the steps in docs/live-run.md can establish.
    fn approve_command(&self, ws: &Workspace, sim: &Simulation) -> Result<String> {
        let id = self.id();
        if ws.nested {
            return Ok(format!(
                "Run google drain --dry-run, which shows the next step of record {id}"
            ));
        }
        let view = ws;
        let mut ws = ws.replay(false);
        ws.nested = true;
        // A view writes nothing, so what one check reads is there for the next.
        if view.preview {
            ws.on_disk = view.on_disk.clone();
        }
        let sim = &sim.on_disk(&ws)?;
        let ledger = Ledger::load(&ws)?;
        let mut records = match ws.on_disk.records.get() {
            Some(records) => records.clone(),
            None => {
                let records = ws.records()?;
                ws.on_disk.records.get_or_init(|| records).clone()
            }
        };
        let at = (records.iter().position(|r| r.id() == id))
            .with_context(|| format!("the outbox has no record {id} any more"))?;
        records[at].check_unsettled(&ws, sim)?;
        records[at].check_intent(&crate::simulation::intent(&self.data))?;
        ws.approvable(sim, &ledger, &mut records, at, false)?;
        let root = self.root();
        let gone = self.data["op"] == "upsert"
            && !self.new_insert()
            && self.data["lastError"] == crate::provider::NOT_FOUND;
        let new_item = if gone {
            ". If only the item is gone for good, that section also says how to send the change as a new item"
        } else {
            ""
        };
        Ok(format!(
            "To have record {id} sent, first follow \"Sending one record\" in docs/live-run.md. Its approval is `{} google approve --intent {} -- {id}`{}{new_item}. {GIVE_UP}",
            command(root),
            crate::simulation::intent(&self.data),
            command_note(root)
        ))
    }

    // The retry command as printed: an ID shaped like a flag goes after `--`.
    fn retry_command(&self) -> String {
        let id = self.id();
        let end = if id.starts_with('-') { "-- " } else { "" };
        format!("google retry {end}{id}")
    }

    // What to check on the note before any replay. An insert links whatever
    // note is at its path, and replay of a saved task ID needs its live link.
    fn note_check(&self) -> &'static str {
        if self.new_insert() || self.data["op"] == "calendarUpsert" {
            "check that its original note is at the record's taskPath (put it back if it moved; if another note is there, keep the record held), "
        } else if self.data["op"] == "upsert" {
            "check that its note carries the record's googleTaskId (look for the original note, which may have moved, and put it back at the record's taskPath; if another note is there, keep the record held; add the ID, and the record's googleTaskListId if it has one, to the original only if no note carries that ID and it has none and names no list or the record's, @default when that has none; if it has a different ID or list, or another note carries the ID, stop and reconcile both), "
        } else {
            ""
        }
    }

    fn check_payload(&self) -> Result<()> {
        ensure!(
            self.data["op"] != "upsert" || self.data["payload"]["title"].is_string(),
            "payload.title of the task upsert is missing or not a string. Restore it in the record file before replay"
        );
        Ok(())
    }

    // The desktop sends a blank list ID as is. Never redirect it to the
    // default list or copy it to a note: hold the record instead.
    fn check_task_list(&self) -> Result<()> {
        let list = &self.data["googleTaskListId"];
        ensure!(
            self.calendar()
                || list.is_null()
                || list
                    .as_str()
                    .is_some_and(|v| !v.is_empty() && v.trim() == v),
            "invalid {} task list. Restore the original list ID",
            self.data["status"].as_str().unwrap()
        );
        Ok(())
    }

    // The real client puts the saved IDs of a task into its call as they are,
    // and Google may read a damaged one as another task or list.
    fn check_google_ids(&self) -> Result<()> {
        for (key, optional) in [
            ("googleTaskId", self.new_insert()),
            ("googleTaskListId", self.data["googleTaskListId"].is_null()),
        ] {
            let saved = self.data[key].as_str().unwrap_or_default();
            ensure!(
                self.calendar() || optional || plausible(saved),
                "record {} holds {saved:?} as its {key}, which cannot be a Google ID, so no remote ID can confirm it and no drain sends it. Find the real ID at the provider and correct {key} in the record file, then run google status for the new intent",
                self.id()
            );
        }
        Ok(())
    }

    /// What the next command is depends on the record as the person leaves it,
    /// so the steps end in the view and name neither a retry nor a drain.
    fn link_retry_reason(&self) -> Reason {
        let note = self.data["taskPath"].as_str().unwrap();
        let unowned = if self.data["lastError"].is_null() {
            "Only clear the record's ID if the event does not belong to that note, because replay then creates a new event"
        } else {
            "If the event does not belong to that note, verify the provider has no event created for this note. Then clear both the record's ID and the write_back_failed: marker (empty googleTaskId and remove lastError). Replay then creates a new event"
        };
        naming!(
            [note],
            "saved event ID on {} at {note:?} has no ledger entry or verified receipt. If the note already carries another calendarEventId, stop: keep the record held and reconcile both events by hand, never replacing that link. Otherwise compare the queued calendar fields with the event and the note as they are now, because the drain sends them. If the note no longer asks for them or a difference is unexplained, keep the hold and leave the note unlinked. If they still apply, confirm the event belongs to the note, then link it on exactly one live note with calendarEventId. {unowned}. After either change {VIEW_NEXT}",
            self.id()
        )
    }

    // A verified receipt allows local settlement only. Explicit retry releases
    // an unmarked interruption after the operator has checked the fixture.
    pub fn check_replay(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        retry: bool,
    ) -> Result<Option<String>> {
        let r = &self.data;
        let id = self.id();
        let status = r["status"].as_str().unwrap();
        if let Some(reason) = self.web_hold(sim) {
            bail!("{reason}");
        }
        // Only the tests release a record, as older versions did.
        let released = retry
            && sim.sends()
            && matches!(status, "retryNeeded" | "authBlocked")
            && !self.uncertain(sim)
            && !ledger.unbound(r);
        if retry {
            self.still_approved(sim, ledger, "was not released")?;
        }
        let approved = !retry && self.approved(sim, ledger);
        let sent = released || (approved && self.calendar());
        if !sent && let Some(reason) = self.calendar_refusal(ws, sim) {
            bail!("{reason}");
        }
        if status == "prepared" {
            // Only an approval that a call used says so of a preparation.
            if self.awaits_confirmation(sim) {
                bail!(self.live_recovery(ws, sim));
            }
            ensure!(
                !retry,
                "prepared record {id} cannot be retried. Check the original note and outbox, then run google drain --dry-run, which shows its next step"
            );
            let conflicts = self.preparation_conflicts(sim);
            ensure!(
                conflicts.is_empty(),
                "prepared record {id} has conflicting evidence ({}). {}",
                conflicts.join(", "),
                if sim.live() && sim.has_receipt(id) {
                    "Leave the record as it is: no command settles or ends a prepared record that has a receipt".to_owned()
                } else {
                    format!(
                        "Reconcile the original note with the outbox. Reset attempts to 0 and clear any error, retry time or receipt only after verifying the change was never sent. {}",
                        if sim.live() {
                            SHOW_NEXT
                        } else {
                            "Then run google drain --dry-run, which shows the next step"
                        }
                    )
                }
            );
        }
        ensure!(
            status != "synced",
            "record {id} already synced. Inspect google status"
        );
        if let Some(result) = sim.receipt(r)? {
            ensure!(
                !retry,
                "record {id} already has a receipt. {}",
                self.settle_step()
            );
            return Ok(Some(result));
        }
        let error = r["lastError"].as_str().unwrap_or_default();
        // The drain refuses such an insert, so no retry is offered for it. A
        // prepared one takes none, and without its note it is only dropped.
        if !sim.live()
            && status != "prepared"
            && self.calendar()
            && self.new_insert()
            && !self.effect_unrecorded()
        {
            Ledger::called(sim, r)?;
        }
        if self.link_retry(sim, ledger) {
            match ledger.confirmed_owner(ws, sim, r) {
                Ok(_) => bail!(
                    "a note links the saved event of record {id}, so a drain can update that event and google retry does not apply. Run google drain --dry-run, which shows what a drain does with the record"
                ),
                Err(error) => return Err(self.link_retry_reason().around(error)),
            }
        }
        // A calendar approval follows a comparison with the event as it is now,
        // which holds whether or not an earlier call was applied. The one of a
        // plan counts only while there was none.
        if approved
            && (self.calendar()
                || self.data[SEND_APPROVAL]["notApplied"] == true
                || !self.may_have_been_applied(sim))
        {
            return Ok(None);
        }
        if self.awaits_confirmation(sim) {
            bail!(self.live_recovery(ws, sim));
        }
        // Nothing was applied, so only the approval is left, which `check_send`
        // asks for after every other check.
        if sim.live() {
            if !retry {
                return Ok(None);
            }
            if let Some(said) = self.provider_refusal(ws, sim) {
                bail!(said.and(&self.approve_step(ws, sim)));
            }
        } else if self.uncertain(sim) {
            if self.effect_unrecorded() {
                bail!(
                    "uncertain or interrupted record {id} has no matching receipt. Reconcile the original fixture and restore its receipt, then {VIEW_NEXT}"
                );
            }
            // Provider output can contain private details. Point to the field
            // on the record instead of copying it into other inserts' holds.
            if !self.new_insert() && ledger.unbound(r) {
                bail!(
                    "record {id} has an unrecognized lastError and an uncertain outcome. Inspect it with google status. Its saved ID has no ledger binding, so retry cannot release it. Keep lastError in {} and reconcile ownership as docs/outbox-recovery.md Q1 describes before any replay",
                    self.path.display()
                );
            }
            bail!(
                "record {id} has an unrecognized lastError and an uncertain outcome. Inspect it with google status. Verify nothing was applied for this record, then {}clear lastError and {VIEW_NEXT}. If you cannot verify that, keep the record held",
                self.note_check()
            );
        }
        ensure!(
            !ledger.unbound(r),
            "saved event ID on {id} has no matching receipt. Reconcile the event and restore its fixture receipt, then {VIEW_NEXT}"
        );
        ensure!(
            status != "syncing" || error.is_empty(),
            "interrupted record {id} has an error and no receipt. Reconcile its fixture outcome before replay"
        );
        if status == "prepared" {
            return Ok(None);
        }
        if retry {
            ensure!(
                matches!(status, "retryNeeded" | "authBlocked" | "syncing"),
                "record {id} cannot be retried in state {status}. Check google status and reconcile its last error"
            );
        } else if status != "ready" && !self.due() {
            if self.calendar() {
                ledger.authorize(ws, sim, r, None)?;
            }
            // With its note put back or linked again, the outbox is another one.
            let in_place = match r["op"].as_str() {
                Some("upsert" | "calendarUpsert") => self.note_in_place(ws)?,
                _ => true,
            };
            let next = if in_place {
                self.check_offer(ws, sim)?;
                format!("run {} and google drain", self.retry_command())
            } else {
                VIEW_NEXT.to_owned()
            };
            bail!(
                "record {id} is {status} and has no receipt. Inspect it with google status. Verify no effect was committed, then {}{next}",
                self.note_check()
            );
        }
        Ok(None)
    }

    /// Whether the note of an upsert is at its path, with the task if the record
    /// has one. A note that cannot be read is an error, not a missing one.
    fn note_in_place(&self, ws: &Workspace) -> Result<bool> {
        let path = self.data["taskPath"].as_str().unwrap();
        let found = || {
            Ok(ws.fixture_note(path)?.is_file()
                && (self.calendar() || {
                    let doc = ws.task_note(path)?;
                    self.new_insert() || links_task(&doc, &self.data)
                }))
        };
        found().map_err(|error: anyhow::Error| {
            anyhow::Error::new(naming!(
                [path],
                "the note of record {} at {path:?} cannot be checked. Repair the cause and {VIEW_NEXT}. Cause: {error:#}",
                self.id()
            ))
        })
    }

    /// A preview has settled and sent the other records on its copies, while
    /// `google retry` reads what is on disk. So no retry is offered that the
    /// command would refuse until a drain has run. Only for the fixture.
    fn check_offer(&self, ws: &Workspace, sim: &Simulation) -> Result<()> {
        if !ws.preview {
            return Ok(());
        }
        // ponytail: reads the outbox again for each failed record. Keep the
        // holds of the disk in the preview if a fixture has many of them.
        let disk = ws.replay(false);
        let (ledger, records) = (Ledger::load(&disk)?, disk.records()?);
        let holds = Holds::inspect(&disk, sim, &ledger, &records, &BTreeMap::new());
        ensure!(
            disk.check_release(sim, &ledger, &holds, self).is_ok(),
            "record {} waits for what a drain writes for another record, so google retry would refuse it now. If what google drain --dry-run shows for the other records is what you want, a delete of an event included, run the same google drain without --dry-run. Then run google drain --dry-run without names, which shows the next step",
            self.id()
        );
        Ok(())
    }
}

/// Whether this note has the task of the record.
fn links_task(doc: &Document, record: &Value) -> bool {
    let (id, list) = (&record["googleTaskId"], &record["googleTaskListId"]);
    text(doc, "googleTaskId").as_deref() == id.as_str()
        && task_list(text(doc, "googleTaskListId").as_deref()) == task_list(list.as_str())
}

/// Whether this can be an ID of Google. A quoted one is malformed.
pub(crate) fn plausible(id: &str) -> bool {
    let quoted = ['"', '\'']
        .iter()
        .any(|q| id.starts_with(*q) && id.ends_with(*q));
    !quoted
        && id.trim() == id
        && !id.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        && id.bytes().any(|b| b.is_ascii_alphanumeric())
}

/// What is wrong, without the steps after it. A quoted path can hold a period.
fn first_sentence(reason: &str) -> &str {
    let (mut quoted, mut last) = (false, ' ');
    for (at, c) in reason.char_indices() {
        match c {
            '"' if last != '\\' => quoted = !quoted,
            ' ' if last == '.' && !quoted => return &reason[..at - 1],
            _ => {}
        }
        last = c;
    }
    reason
}

/// POSIX single quoting for a value printed inside a command to paste.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The start of a printed command for this workspace. A path that is not UTF-8
/// cannot be printed, and a lossy one names another workspace.
fn command(root: &Path) -> String {
    root.to_str().map_or_else(
        || "atask --workspace \"$WORKSPACE\"".to_owned(),
        |root| format!("atask --workspace {}", quoted(root)),
    )
}

/// What `command` leaves to the person.
fn command_note(root: &Path) -> &'static str {
    match root.to_str() {
        Some(_) => "",
        None => {
            ". The workspace path is not valid UTF-8, so set WORKSPACE to the path you gave before you run a command shown here"
        }
    }
}

/// What the next drain with the same names does with each record.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrainView {
    dry_run: bool,
    records: Vec<RecordView>,
}

#[derive(Serialize)]
struct RecordView {
    id: String,
    op: String,
    /// send, settle, discard, hold or none. A send with a reason is held
    /// after its call.
    outcome: &'static str,
    /// atask holds a receipt that matches this record.
    receipt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The argument that selects this version of the record for a drain.
    name: String,
}

const SETTLE_ONLY: &str = "this record needs a provider call and a drain with --settle-only makes none, so it was not sent or changed. To see what would be sent, run google drain --dry-run with the same names, if any, and without --settle-only";

// The records a drain may settle or send. No names means every record. A
// record that changed since its name was shown stops the whole drain.
fn chosen(records: &[Record], named: &[String]) -> Result<BTreeSet<String>> {
    const VIEW: &str = "Nothing was sent or changed. Run google drain --dry-run again, with --settle-only if this drain had it, and pass the names it shows.";
    if named.is_empty() {
        return Ok(records.iter().map(|r| r.id().to_owned()).collect());
    }
    let mut chosen = BTreeSet::new();
    for name in named {
        let (id, _) = name
            .split_once('=')
            .with_context(|| format!("{name:?} is not a record name (ID=INTENT). {VIEW}"))?;
        let record = records
            .iter()
            .find(|r| r.id() == id)
            .with_context(|| format!("no outbox record {id:?}. {VIEW}"))?;
        ensure!(
            record.name() == *name,
            "record {id} changed since its name was shown. {VIEW}"
        );
        ensure!(
            chosen.insert(id.to_owned()),
            "record {id} is named twice. {VIEW}"
        );
    }
    Ok(chosen)
}

// A receipt that a named drain leaves unsettled, because it is not named or is
// held. Settling it later writes its link and ledger entry again, so no other
// call for its item, and no settlement that comes after it, may overtake it.
pub(crate) struct Unsettled {
    id: String,
    settle: String,
    calendar: bool,
    notes: BTreeSet<PathBuf>,
    list: Value,
    items: Vec<String>,
    /// Only the view assumed it. The call was not made.
    assumed: bool,
    /// The record was changed after its call, so no field says what that was for.
    mismatched: bool,
    /// Only Maru may finish it, so no drain settles it.
    web: bool,
    /// No command settles or ends a preparation with a receipt.
    stuck: bool,
}

impl Unsettled {
    pub(crate) fn new(ws: &Workspace, sim: &Simulation, record: &Record) -> Option<Self> {
        sim.has_receipt(record.id())
            .then(|| Self::of(ws, sim, record))
    }

    // The notes and the items a record is for. A receipt can name an item that
    // the record does not, because an insert is queued without an ID. Calendar
    // replay can follow an event to other notes than the queued one. If they
    // cannot be read, preflight holds the record that would follow them.
    fn of(ws: &Workspace, sim: &Simulation, record: &Record) -> Self {
        let r = &record.data;
        let mismatched = sim.receipt(r).is_err();
        let items = record.items(sim);
        let linked = if record.calendar() {
            crate::calendar::notes_naming(ws, &items)
        } else {
            Vec::new()
        };
        Self {
            id: record.id().to_owned(),
            settle: record.settle_command(),
            calendar: record.calendar(),
            notes: (linked.iter().map(String::as_str))
                .chain(r["taskPath"].as_str())
                .map(|path| ws.identity(path))
                .collect(),
            list: r["googleTaskListId"].clone(),
            items,
            assumed: false,
            mismatched,
            web: record.web_action(),
            stuck: r["status"] == "prepared" && sim.has_receipt(record.id()),
        }
    }

    // A task ID names one task only within its list.
    fn shares(&self, other: &Self) -> bool {
        let one_list =
            self.calendar || !distinct_task_lists(self.list.as_str(), other.list.as_str());
        self.calendar == other.calendar
            && (!self.notes.is_disjoint(&other.notes)
                || one_list && self.items.iter().any(|id| other.items.contains(id)))
    }

    /// Why a record has to wait, if it does: for one of these receipts or for
    /// `held`, the reason it already has. Receipts settle in the order of their
    /// IDs, and calls come after them. A changed record is named first, because
    /// the other receipts wait for it too.
    pub(crate) fn blocks(
        unsettled: &[Self],
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
        held: Option<&Reason>,
    ) -> Option<Reason> {
        if ws.discards(sim, ledger, record) {
            return None;
        }
        Self::waits(unsettled, ws, sim, ledger, record, held)
    }

    // The same for a record that is not a preparation to drop.
    fn waits(
        unsettled: &[Self],
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
        held: Option<&Reason>,
    ) -> Option<Reason> {
        let held = held.cloned();
        if unsettled.is_empty() {
            return held;
        }
        let settles = sim.has_receipt(record.id());
        let this = Self::of(ws, sim, record);
        // Receipts settle in the order of their IDs, so a later one is no matter.
        let before = || unsettled.iter().filter(|u| !settles || u.id < this.id);
        // atask cannot settle a web record. While one has a receipt, whatever
        // waits for any receipt gets no step, because the web record can hold
        // that one up as well. Which records it holds up is not worked out:
        // a changed record no longer shows that.
        let web = before().find(|u| u.web);
        // A record with a reason of its own names the receipt only when that
        // makes the steps in its reason useless.
        let first = before()
            .filter(|u| u.mismatched || (held.is_none() || web.is_some()) && u.shares(&this))
            .min_by_key(|u| (!u.mismatched, !u.web, &u.id));
        let Some(first) = first else {
            return held;
        };
        let first = first.reason(web);
        // Settling the other one does not settle this one's own outcome.
        let own = held.or_else(|| {
            let r = &record.data;
            let conflict =
                r["status"] == "prepared" && !record.preparation_conflicts(sim).is_empty();
            let own = (conflict
                || record.web_action()
                || record.uncertain(sim)
                || record.awaits_confirmation(sim))
            .then(|| ws.next_step(sim, ledger, record));
            own?
        });
        Some(match own {
            Some(own) if web.is_some() && record.web_hold(sim).is_none() => {
                own.map(|own| format!("{first}. Also: {}", first_sentence(own)))
            }
            Some(own) => own.map(|own| format!("{first}. Also: {own}")),
            None => Reason::plain(first),
        })
    }

    // `web` is a web record whose receipt atask cannot settle, if there is one.
    fn reason(&self, web: Option<&Self>) -> String {
        if let Some(web) = web.filter(|_| !self.web) {
            return format!(
                "record {} {}. Record {} belongs to a web action of the desktop app (Maru) and has a receipt too, which atask does not settle and others can wait for. So no step is given here. Run google drain --dry-run and go by what it shows for record {}. {WEB_RISK}",
                self.id,
                if self.mismatched {
                    "no longer matches its receipt, so what its call changed is unknown and other records wait for it"
                } else {
                    "has or would get a receipt for the same note or item that is not settled, so this record waits for it"
                },
                web.id,
                self.id
            );
        }
        if self.web {
            return format!(
                "record {} has a receipt and belongs to a web action of the desktop app (Maru), so atask does not settle it, and {} for it. Leave both records as they are. {WEB_RISK}",
                self.id,
                if self.mismatched {
                    "it no longer matches that receipt. Other records wait"
                } else {
                    "this record for the same note or item waits"
                }
            );
        }
        // No restored value gets this one settled, so it is asked for first. What
        // to do about it depends on the provider, and its own hold says that.
        if self.stuck {
            return format!(
                "record {} is prepared but has a receipt {}. No command settles or ends such a record. Run google drain --dry-run and go by what it shows for record {}",
                self.id,
                if self.mismatched {
                    "that it no longer matches, so what its call changed is unknown and other records wait for it"
                } else {
                    "for the same note or item, so this record waits for it"
                },
                self.id
            );
        }
        if self.mismatched {
            return format!(
                "record {} no longer matches its receipt, so what its call changed is unknown and other records wait for it. Restore the original values of that record, settle it in a drain of its own with --settle-only and the name google drain --dry-run then shows for it, then run google drain --dry-run again for this record",
                self.id
            );
        }
        if self.assumed {
            return format!(
                "record {} would get a receipt for the same note or item, and a drain could not settle it. Settled after this record, it could restore outdated values. Repair the cause shown for that record, then run google drain --dry-run again",
                self.id
            );
        }
        format!(
            "record {} has a receipt for the same note or item and is not settled. Settled after this record, it could restore outdated values. Repair it first if it is held, settle it with {}, then run google drain --dry-run again for this record",
            self.id, self.settle
        )
    }
}

#[derive(Default, Serialize)]
pub struct DrainReport {
    synced: Vec<String>,
    discarded: Vec<String>,
    failed: Vec<String>,
    held: BTreeMap<String, Reason>,
    /// Every record a call was made for, also one that was held after it, with
    /// what is known of the call. A client that did not start made none.
    #[serde(skip)]
    called: BTreeMap<String, String>,
}

/// The only next step in the report of a live drain that made a call: what it
/// saw of a record before a later call can be out of date.
fn after_a_call(id: &str) -> String {
    format!(
        "This drain made a provider call, which can change what comes next. Run google drain --dry-run, which shows the next step of record {id}"
    )
}

/// For a delete that passes its checks only since the drain began.
fn held_at_the_start(id: &str) -> String {
    format!(
        "this delete was held when the drain began, so it is not sent in the same drain. What held it has ended since then, for example with a receipt that settled first, so there is nothing to repair. Run google drain --dry-run after the drain, which shows the next step of record {id}"
    )
}

const SETTLEMENT_FAILED: &str = "receipt saved but local settlement failed";

pub(crate) fn settlement_failed(record: &Record, error: &anyhow::Error) -> Reason {
    Reason::of(error).map(|error| {
        format!(
            "{SETTLEMENT_FAILED}: {error}. Repair the cause and run {} to finish without another call",
            record.settle_command()
        )
    })
}

/// Why this is refused, for a record that only its end is left for.
fn give_up(why: &anyhow::Error) -> Reason {
    Reason::of(why).map(|why| format!("{why}. {GIVE_UP}"))
}

fn waits_for(id: &str, reason: Reason) -> Reason {
    reason.map(|reason| format!("insert {id} remains unresolved. {reason}"))
}

/// Why the other inserts of its kind wait for an insert that can be sent now.
const APPROVED: &str = "Its change is approved, so send or end that record first";

#[derive(Default)]
pub(crate) struct Holds {
    pub reasons: BTreeMap<String, Reason>,
    /// The ID of the first unfinished insert, and why the others wait for it.
    pub calendar_insert: Option<(String, Reason)>,
    task_insert: Option<(String, Reason)>,
    pub claims: Claims,
}

#[derive(Clone)]
struct Claim {
    path: String,
    note: NoteFile,
    task: Option<String>,
    list: Option<String>,
    event: Option<String>,
    calendar: Option<String>,
    refusal: String,
}

/// The notes with a desktop execution claim, which only the desktop app may
/// change. The reason of every hold, and every refusal that it repeats, goes
/// through here where it leaves atask, so that no check has to look for a claim
/// before it names a next step.
#[derive(Clone, Default)]
pub(crate) struct Claims(Vec<Claim>);

/// What the checks behind the approvals that one view offers read only once.
#[derive(Default)]
pub(crate) struct OnDisk {
    claims: OnceLock<Claims>,
    records: OnceLock<Vec<Record>>,
    tasks: OnceLock<TaskNotes>,
}

/// Every note in scan order, or why it cannot be read as one of a task.
type TaskNotes = Result<Vec<(String, Result<Document, Reason>)>, Reason>;

/// A refusal that names a claim, so a text around it adds no step.
#[derive(Debug)]
struct Claimed(String);

impl std::fmt::Display for Claimed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Claimed {}

impl Claim {
    /// Whether the note links this event of this calendar. The same ID in
    /// another calendar, or in one that is not known, is another event.
    fn links(&self, sim: &Simulation, event: &str, calendar: Option<&str>) -> bool {
        self.event.as_deref() == Some(event)
            && calendar.is_some_and(|c| sim.same_calendar(self.calendar.as_deref(), c))
    }
}

impl Claims {
    /// A note that cannot be read shows no claim here. The guide covers it.
    pub fn read(ws: &Workspace) -> Self {
        if ws.nested {
            return (ws.on_disk.claims.get_or_init(|| Self::scan(ws))).clone();
        }
        Self::scan(ws)
    }

    fn scan(ws: &Workspace) -> Self {
        // Without claims there is nothing to look for in the notes.
        if (ws.checked(".maru/task-execution")).is_ok_and(|dir| !dir.exists()) {
            return Self::default();
        }
        let claim = |path: String| {
            let raw = match ws.projected(&path) {
                Some(text) => text.clone(),
                None => fs::read_to_string(ws.checked(&path).ok()?).ok()?,
            };
            let doc = Document::parse(&raw).ok()?;
            Some(Claim {
                refusal: ws.ensure_unclaimed(&doc).err()?.to_string(),
                note: ws.note_file(&path),
                task: text(&doc, "googleTaskId"),
                list: text(&doc, "googleTaskListId"),
                event: crate::calendar::backref(&doc),
                calendar: crate::calendar::calendar(&doc),
                path,
            })
        };
        let paths = crate::calendar::seen_note_paths(ws);
        Self(paths.into_iter().filter_map(claim).collect())
    }

    // With the real client a reason can name a note that is gone by another
    // spelling of this path.
    fn first(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        reason: &Reason,
        concerns: impl Fn(&Claim) -> bool,
    ) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let notes = reason.notes();
        // The text of two paths does not show that they are one file: Windows
        // also has a short name for it. A path that atask refuses, such as a
        // symbolic link, is not followed.
        let files: Vec<_> = (notes.iter())
            .filter(|path| sim.live() && ws.checked(path).is_ok())
            .map(|path| ws.note_file(path))
            .collect();
        let named =
            |c: &Claim| notes.contains(&c.path) || files.iter().any(|file| file.same(&c.note));
        let mut claims = self.0.iter();
        claims
            .find(|c| concerns(c) || named(c))
            .map(|c| c.refusal.clone())
    }

    /// The claim that replaces this reason of a record, if there is one: on its
    /// queued note, on one that links its item, or on one that the reason names.
    fn over(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        record: &Record,
        reason: &Reason,
    ) -> Option<String> {
        // No claim changes what the hold of a web action says, or a record that
        // is done.
        if self.0.is_empty() || record.web_action() || record.data["status"] == "synced" {
            return None;
        }
        // A confirmation that is accepted changes no claimed note, so its steps
        // stay as they are: a task that was completed or deleted, or an event
        // that no claimed note links any more. A calendar record with a receipt
        // is never confirmed, and asking would come back here for the next one.
        let confirmable = (record.awaits_confirmation(sim) || record.nothing_to_delete())
            && !(record.calendar() && sim.has_receipt(record.id()))
            && ws.confirmable(sim, record, None).is_ok();
        // One scan found the links of every claimed note, so no record scans.
        let note = record.data["taskPath"].as_str().map(|p| ws.note_file(p));
        let list = record.data["googleTaskListId"].as_str();
        let items = record.items(sim);
        let calendar = record.data["calendarId"].as_str();
        self.first(ws, sim, reason, |c| {
            if confirmable {
                return false;
            }
            (note.as_ref()).is_some_and(|n| n.file == c.note.file || sim.live() && n.same(&c.note))
                || record.calendar() && items.iter().any(|id| c.links(sim, id, calendar))
                || !record.calendar()
                    && c.task.as_ref().is_some_and(|id| items.contains(id))
                    && !distinct_task_lists(list, c.list.as_deref())
        })
    }

    pub fn reason(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        record: &Record,
        reason: Reason,
    ) -> Reason {
        self.instead(ws, sim, record, &reason).unwrap_or(reason)
    }

    /// What is said of a record instead of this reason, if a claim replaces it.
    fn instead(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        record: &Record,
        reason: &Reason,
    ) -> Option<Reason> {
        let claim = self.over(ws, sim, record, reason)?;
        // What is known of the call stays, without a step.
        Some(Reason::plain(if record.awaits_confirmation(sim) {
            format!("{claim}. The gws call of this record may or may not have been applied")
        } else if sim.has_receipt(record.id()) {
            format!("{claim}. The call of this record has a receipt")
        } else {
            claim
        }))
    }

    /// For a refusal that belongs to no record.
    pub fn refusal(&self, ws: &Workspace, sim: &Simulation, error: anyhow::Error) -> anyhow::Error {
        let claim = self.first(ws, sim, &Reason::of(&error), |_| false);
        claim.map_or(error, |claim| Claimed(claim).into())
    }

    /// For the holds of calendar sync, which also name events and new notes.
    pub fn over_plan(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        records: &[Record],
        calendar: &str,
        reasons: &mut BTreeMap<String, Reason>,
    ) {
        if self.0.is_empty() {
            return;
        }
        for (key, reason) in reasons {
            if let Some(record) = records.iter().find(|r| r.id() == key) {
                *reason = self.reason(ws, sim, record, reason.clone());
                continue;
            }
            let concerns = |c: &Claim| match key.split_once(':') {
                Some(("calendarInsert", path)) => c.path == path,
                Some((_, event)) => c.links(sim, event, Some(calendar)),
                None => false,
            };
            if let Some(claim) = self.first(ws, sim, reason, concerns) {
                *reason = Reason::plain(claim);
            }
        }
    }
}

impl Holds {
    fn block_kind(&mut self, ws: &Workspace, sim: &Simulation, record: &Record, reason: &Reason) {
        let reason = self.claims.reason(ws, sim, record, reason.clone());
        let blocker = if record.calendar() {
            &mut self.calendar_insert
        } else {
            &mut self.task_insert
        };
        // The reason of the first one can change in a drain that sends it.
        if blocker.as_ref().is_none_or(|(id, _)| id == record.id()) {
            *blocker = Some((record.id().into(), waits_for(record.id(), reason)));
        }
    }

    // Other inserts repeat the reason of the one they wait for, so it has to be
    // the reason shown there: behind a web receipt, one without release steps.
    pub fn share_waits(
        &mut self,
        unsettled: &[Unsettled],
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        records: &[Record],
    ) {
        let blockers = [&mut self.calendar_insert, &mut self.task_insert];
        for (id, why) in blockers.into_iter().flatten() {
            // One with a receipt got its reason before these holds were made.
            let held = self.reasons.get(id).filter(|_| !sim.has_receipt(id));
            let record = records.iter().find(|r| r.id() == id).unwrap();
            if let Some(reason) = Unsettled::blocks(unsettled, ws, sim, ledger, record, held) {
                *why = waits_for(id, self.claims.reason(ws, sim, record, reason));
            }
        }
    }

    pub fn reason(&self, record: &Record) -> Option<&Reason> {
        if let Some(reason) = self.reasons.get(record.id()) {
            return Some(reason);
        }
        if !record.new_insert() {
            return None;
        }
        let blocker = if record.calendar() {
            &self.calendar_insert
        } else {
            &self.task_insert
        };
        // An approved insert blocks the others, not itself.
        let blocker = blocker.as_ref().filter(|(id, _)| id != record.id());
        blocker.map(|(_, why)| why)
    }

    /// `tried` has the reasons of the receipts that this run could not settle.
    pub fn inspect<'a>(
        ws: &Workspace,
        sim: &Simulation,
        ledger: &Ledger,
        records: impl IntoIterator<Item = &'a Record>,
        tried: &BTreeMap<String, Reason>,
    ) -> Self {
        let mut holds = Self {
            claims: Claims::read(ws),
            ..Self::default()
        };
        let mut inserts = BTreeMap::new();
        let mut approved = Vec::new();
        for record in records.into_iter().filter(|r| r.data["status"] != "synced") {
            let r = &record.data;
            let id = record.id();
            let path = r["taskPath"].as_str().unwrap();
            let web = record.web_hold(sim).map(Reason::plain);
            if let Some(reason) = &web {
                holds.reasons.insert(id.into(), reason.clone());
            }
            if record.link_retry(sim, ledger) {
                // The confirmed update itself may run. Keep other inserts
                // blocked until the binding is durable, in either ID order.
                let reason = match ws.preflight(sim, ledger, record) {
                    Ok(_) => Reason::plain(format!(
                        "Run google drain --dry-run again after the event on {id} is bound"
                    )),
                    Err(error) => {
                        let reason = Reason::of(&error);
                        holds.reasons.insert(id.into(), reason.clone());
                        reason
                    }
                };
                holds.block_kind(ws, sim, record, &reason);
                continue;
            }
            let mut missing = record.missing_calendar_note(ws, sim);
            if missing.is_some() && r["status"] == "prepared" {
                // Nothing was sent for it, so only the record itself waits.
                if web.is_some()
                    && record.preparation_conflicts(sim).is_empty()
                    && ws.prepared_landed(record).is_ok_and(|landed| !landed)
                {
                    continue;
                }
                // A missing path must not hide a contradictory preparation.
                match ws.preflight(sim, ledger, record) {
                    Ok(Replay::Discard) => continue,
                    Err(error) => missing = Some(Reason::of(&error)),
                    Ok(_) => {}
                }
            }
            missing = missing.map(|reason| web.clone().unwrap_or(reason));
            if let Some(reason) = &missing {
                holds.reasons.insert(id.into(), reason.clone());
            }
            // The person decided what its earlier call did, so it may go itself.
            let unfinished = record.unfinished_insert(ws, sim, ledger);
            let goes = unfinished
                && missing.is_none()
                && web.is_none()
                && record.approved(sim, ledger)
                && matches!(record.check_replay(ws, sim, ledger, false), Ok(None))
                && ws.next_step(sim, ledger, record).is_none();
            if goes {
                approved.push(record);
            } else if unfinished {
                let saved_task = r["op"] == "upsert" && !record.new_insert();
                let reason = if let Some(reason) = missing {
                    reason
                } else if let Some(reason) = tried.get(id) {
                    // Only the attempt shows that a result cannot be written.
                    reason.clone()
                } else if saved_task
                    && r["status"] == "syncing"
                    && web.is_none()
                    && !record.uncertain(sim)
                    && !record.awaits_confirmation(sim)
                    && !sim.has_receipt(id)
                {
                    let unread = record.note_in_place(ws).err();
                    unread.map(|error| Reason::of(&error)).unwrap_or_else(|| naming!(
                        [path],
                        "saved task ID {} has no live link or receipt. Restore the matching receipt and {VIEW_NEXT}. Without one, find the original note and put it back at {path:?} if it moved. If it has no googleTaskId, names no list or the record's (@default when that has none) and no other note carries this ID, put the ID back on it, with the record's googleTaskListId if it has one, and {VIEW_NEXT}. If it has a different ID or list, or another note carries this one or is at that path, stop: keep the record held and reconcile both",
                        r["googleTaskId"]
                    ))
                } else {
                    match record.check_replay(ws, sim, ledger, false) {
                        Err(error) => Reason::of(&error).map(|_| error.to_string()),
                        // The view shows the same error for the receipt itself.
                        Ok(Some(_)) => match ws.preflight(sim, ledger, record) {
                            Err(error) => Reason::of(&error),
                            Ok(_) => Reason::plain(record.settle_step()),
                        },
                        Ok(None) => ws.next_step(sim, ledger, record).unwrap_or_else(|| naming!(
                            [path],
                            "Check the saved task link at {path:?} and run google drain --dry-run again after binding"
                        )),
                    }
                };
                // Freeze the block for this pass regardless of ID order. The
                // saved task itself still follows its normal replay/retry rules.
                holds.block_kind(ws, sim, record, &reason);
                if !saved_task || r["status"] == "syncing" {
                    holds.reasons.insert(id.into(), reason);
                }
                continue;
            }
            // A missing calendar note also blocks never-sent calendar inserts.
            if let Some(reason) = missing
                && record.new_insert()
            {
                holds.block_kind(ws, sim, record, &reason);
            }
            if record.new_insert()
                && let Some(first) = inserts.insert((record.calendar(), ws.identity(path)), id)
            {
                let why = naming!(
                    [path],
                    "duplicate inserts {first} and {id} for {path:?}. Reconcile the duplicate records before replay"
                );
                for key in [first, id] {
                    holds
                        .reasons
                        .entry(key.into())
                        .or_insert_with(|| why.clone());
                }
            }
        }
        // The others wait for the first blocker, so the order decides what an
        // approved insert waits for: for each held one, then for each saved ID
        // without a link, but not for the approved inserts after it.
        approved.sort_by_key(|record| record.new_insert());
        for record in approved {
            holds.block_kind(ws, sim, record, &Reason::plain(APPROVED));
        }
        holds
    }
}

/// Whether a record names its list and calendar as text or not at all. Every
/// check takes a missing value for the default list or for an unknown calendar,
/// so a damaged one must not look like it. Whoever reads the outbox asks here.
pub(crate) fn check_destination(data: &Value, path: &Path) -> Result<()> {
    for key in ["googleTaskListId", "calendarId"] {
        ensure!(
            data[key].is_null() || data[key].is_string(),
            "invalid {key} in outbox record {}. It is neither text nor null. Restore the original value in {}. No command reads the outbox until then",
            path.file_stem().unwrap_or_default().display(),
            path.display()
        );
    }
    Ok(())
}

impl Workspace {
    pub(crate) fn records(&self) -> Result<Vec<Record>> {
        let dir = self.checked(OUTBOX)?;
        let mut records = vec![];
        if !dir.try_exists()? {
            return Ok(records);
        }
        let entries = fs::read_dir(dir)
            .context("cannot list outbox. Check .maru/today/outbox permissions")?
            .collect::<std::io::Result<Vec<_>>>()
            .context("cannot read outbox directory entry. Check fixture permissions")?;
        // Before any record is read: its own may still be unreadable.
        for entry in &entries {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != ATTEMPT) {
                continue;
            }
            let id = path.file_stem().unwrap_or_default().to_string_lossy();
            // Another program can have put a file there, and then none was saved.
            let saved = entry.file_type()?.is_file()
                && fs::read(&path).is_ok_and(|text| {
                    Record::parse(path.with_extension("json"), &text)
                        .is_ok_and(|saved| saved.saved_attempt())
                });
            let found = if saved {
                format!(
                    "the call of record {id} may have been applied, but its file could not be read or written back after the call. atask left what was there as it was and saved the attempt in {}",
                    path.display()
                )
            } else {
                format!(
                    "{} does not hold the attempt of a call, so atask cannot tell whether a call of record {id} may have been applied. Leave that file and the one of the record as they are",
                    path.display()
                )
            };
            bail!(
                "{found}. Every google command and calendar sync are refused until you have followed \"A record file that could not be read after its call\" in docs/live-run.md"
            );
        }
        for entry in entries {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            ensure!(
                entry.file_type()?.is_file(),
                "invalid outbox entry. Use only regular JSON files"
            );
            let text = fs::read(&path).with_context(|| {
                format!(
                    "cannot read outbox entry. Check permissions on {}",
                    path.display()
                )
            })?;
            records.push(Record::parse(path, &text)?);
        }
        records.sort_by(|a, b| a.id().cmp(b.id()));
        Ok(records)
    }

    pub(crate) fn enqueue(&self, r: &Value) -> Result<()> {
        let id = r["id"].as_str().unwrap();
        atomic(
            &self.checked(format!("{OUTBOX}/{id}.json"))?,
            &serde_json::to_vec_pretty(r)?,
            true,
        )
        .context("cannot enqueue calendar operation. Inspect google status before replay")
    }

    pub fn status(&self) -> Result<Vec<Value>> {
        let sim = Simulation::open(self, false)?;
        let records = self.records()?;
        // The fixture's own failure names a retry. A record that `google retry`
        // refuses shows why instead.
        let mut refusals = BTreeMap::new();
        if !sim.live() && records.iter().any(|r| r.data["lastError"] == FAILED) {
            // In the order of `google retry`, which needs the setting first.
            let ledger = sim.check_adapter().and_then(|()| Ledger::load(self));
            let checked = ledger.as_ref().map(|ledger| {
                let holds = Holds::inspect(self, &sim, ledger, &records, &BTreeMap::new());
                (ledger, holds)
            });
            for r in records.iter().filter(|r| r.data["lastError"] == FAILED) {
                let why = match &checked {
                    Ok((ledger, holds)) => (self.check_release(&sim, ledger, holds, r).err())
                        .map(|e| (holds.claims).reason(self, &sim, r, Reason::of(&e))),
                    Err(error) => Some(Reason::of(error)),
                };
                if let Some(why) = why {
                    refusals.insert(r.id().to_owned(), format!("simulated failure. {why}"));
                }
            }
        }
        Ok(records
            .into_iter()
            .map(|r| {
                let file = r.path.display().to_string();
                let web_hold = r.web_hold(&sim);
                let sends = (sim.live() && r.calendar()).then(|| {
                    if sim.has_receipt(r.id()) {
                        RECEIPT_WAITS
                    } else {
                        r.sends_when(&sim)
                    }
                });
                let refusal = refusals.remove(r.id());
                let v = r.data;
                // The present wording, so that no live record tells its reader
                // to retry. The two texts of a fixture run keep their cause.
                let saved = &v["lastError"];
                let error = saved.as_str().map(|e| match e {
                    FAILED | RELEASED_DELETE if sim.live() => e.split_once(". ").unwrap().0,
                    FAILED => refusal.as_deref().unwrap_or(FAILED),
                    _ => crate::provider::present_wording(e),
                });
                // A cause that names a retry gives no way on for a calendar change.
                let error = error.map(|e| {
                    let known = crate::provider::no_effect(e)
                        || e == crate::provider::NOT_FOUND
                        || crate::provider::permission_denied(e);
                    match (e.split_once(". "), sends) {
                        (Some((cause, _)), Some(sends)) if known => {
                            format!("{cause}. Nothing was applied. {sends}")
                        }
                        _ => e.to_owned(),
                    }
                });
                let error = error.map_or(saved.clone(), Value::from);
                // Any value of an earlier call can name a step, and only the
                // desktop app may take one.
                let hidden = web_hold.is_some() && !saved.is_null();
                // The destination and record file are what a held live
                // record's recovery tells the operator to inspect.
                json!({
                    "id": v["id"], "op": v["op"], "status": v["status"],
                    "googleTaskId": v["googleTaskId"], "attempts": v["attempts"],
                    "lastError": if hidden { json!(WEB_ERROR) } else { error },
                    "nextRetryAt": v["nextRetryAt"],
                    "calendarId": v["calendarId"], "googleTaskListId": v["googleTaskListId"],
                    "taskPath": v["taskPath"], "recordFile": file,
                    "intent": crate::simulation::intent(&v),
                    // Null but for a record that only the desktop may finish.
                    "webHold": web_hold
                })
            })
            .collect())
    }

    fn task_note(&self, path: &str) -> Result<Document> {
        let file = self.fixture_note(path)?;
        let raw = match self.projected(path) {
            Some(text) => text.clone(),
            None => fs::read_to_string(file).with_context(|| {
                naming!(
                    [path],
                    "cannot verify task links. Restore read access and UTF-8 encoding at {path:?}"
                )
            })?,
        };
        let doc = Document::parse(&raw).with_context(|| {
            naming!([path], "repair YAML frontmatter in {path:?} before replay")
        })?;
        ensure!(
            doc.field("<<").is_none(),
            naming!(
                [path],
                "cannot verify task links in {path:?}. Expand the YAML merge before replay"
            )
        );
        for key in ["googleTaskId", "googleTaskListId"] {
            if doc
                .field(key)
                .is_some_and(|v| !v.is_string() && !v.is_null())
            {
                bail!(naming!(
                    [path],
                    "invalid {key} in {path:?}. Restore a single ID or remove the field, then run google drain --dry-run again"
                ));
            }
        }
        Ok(doc)
    }

    // Only a readable note with valid links proves an insert has settled. A task
    // ID names one task only within its list, and no list is the default one, as
    // in `validate_task`.
    fn task_linked(&self, record: &Value) -> bool {
        let links = |doc: &Document| links_task(doc, record);
        if self.nested {
            let notes = (self.on_disk.tasks).get_or_init(|| self.task_notes());
            let mut docs = notes
                .iter()
                .flatten()
                .filter_map(|(_, doc)| doc.as_ref().ok());
            return docs.any(links);
        }
        let mut paths = all_note_paths(self).unwrap_or_default().into_iter();
        paths.any(|path| self.task_note(&path).is_ok_and(|doc| links(&doc)))
    }

    fn task_notes(&self) -> TaskNotes {
        let paths = all_note_paths(self).map_err(|error| Reason::of(&error))?;
        let read = |path: String| {
            let doc = self.task_note(&path).map_err(|error| Reason::of(&error));
            (path, doc)
        };
        Ok(paths.into_iter().map(read).collect())
    }

    /// Every note as one of a task, read once for all approvals a view offers.
    fn each_task_note(
        &self,
        mut check: impl FnMut(&str, Result<&Document>) -> Result<()>,
    ) -> Result<()> {
        if self.nested {
            let notes = (self.on_disk.tasks).get_or_init(|| self.task_notes());
            for (path, doc) in notes.as_ref().map_err(Reason::clone)? {
                check(path, doc.as_ref().map_err(|error| error.clone().into()))?;
            }
            return Ok(());
        }
        for path in all_note_paths(self)? {
            let doc = self.task_note(&path);
            check(
                &path,
                doc.as_ref().map_err(|error| Reason::of(error).into()),
            )?;
        }
        Ok(())
    }

    fn check_other_task_links(
        &self,
        path: &str,
        id: &str,
        recorded: Option<&str>,
        current: Option<&str>,
        distinct: fn(Option<&str>, Option<&str>) -> bool,
    ) -> Result<()> {
        // The queued path can spell the name of its file another way.
        let own = self.identity(path);
        self.each_task_note(|other, doc| {
            if other == path || self.identity(other) == own {
                return Ok(());
            }
            let doc = doc?;
            if text(doc, "googleTaskId").as_deref() != Some(id) {
                return Ok(());
            }
            // Check the recorded list and any newer list the note will keep.
            let other_list = text(doc, "googleTaskListId");
            if !(distinct(recorded, other_list.as_deref())
                && current.is_none_or(|list| distinct(Some(list), other_list.as_deref())))
            {
                bail!(naming!(
                    [other, path],
                    "task {id} is linked at {other:?}. Reconcile that link or restore the original note at {path:?} before replay"
                ));
            }
            Ok(())
        })
    }

    // Whether the note of a task update names its task already.
    fn carries_task(&self, data: &Value) -> Result<bool> {
        let id = data["googleTaskId"].as_str().unwrap();
        if data["op"] != "upsert" || id.is_empty() {
            return Ok(false);
        }
        let doc = self.task_note(data["taskPath"].as_str().unwrap())?;
        Ok(text(&doc, "googleTaskId").as_deref() == Some(id))
    }

    // With `bind`, the note edit that finishes a completed call. Writes nothing.
    fn task_upsert(
        &self,
        sim: &Simulation,
        data: &Value,
        result: Option<&str>,
        bind: bool,
    ) -> Result<Option<NoteEdit>> {
        let path = data["taskPath"].as_str().unwrap();
        let mut doc = self.task_note(path)?;
        self.ensure_unclaimed(&doc)?;
        let expected = result.unwrap_or_else(|| data["googleTaskId"].as_str().unwrap());
        let current = text(&doc, "googleTaskId");
        ensure!(
            current.as_deref().is_none_or(|id| id == expected),
            "task relinked. Reconcile the existing googleTaskId with the outbox before retrying"
        );
        // A live update leaves the note that had its ID alone. If the link or the
        // list is gone, a person took it out after the call began.
        let update = sim.live() && data["googleTaskId"] != "";
        if result.is_some() && update && data[NOTE_LINKED] == true {
            return Ok(None);
        }
        // Preflight both receipt settlement and direct updates. Another note can
        // get the task while a live call runs, also the one an insert made, so
        // there the check is repeated right before the note is written. That is
        // also so for a note that got the ID itself, because its list may still
        // be missing. A note that cannot be read holds a live insert before its
        // call.
        let current_list = text(&doc, "googleTaskListId");
        let links = current.is_none() || data["googleTaskId"] == "";
        let recheck = sim.live() && links;
        if recheck || current.is_none() && !bind && !expected.is_empty() {
            self.check_other_task_links(
                path,
                expected,
                data["googleTaskListId"].as_str(),
                current_list.as_deref(),
                distinct_task_lists,
            )?;
        }
        // A settled call was made on the record's list, so its ID names nothing
        // on another one. Linking the two would aim the next change there.
        let list = data["googleTaskListId"].as_str();
        // A live call goes to the record's list, so its note may not name another
        // one before it. The note can change during the call: once that is made,
        // only a note that gets its ID from this record needs the same list. An
        // update may settle, and the fixture may send it, for a note that names
        // the task on a newer list.
        let checked = match result {
            None => sim.live(),
            Some(_) => links && (!bind || sim.live()),
        };
        if checked && result.is_none() {
            check_call_list(path, data, &doc)?;
        }
        if checked
            && let Some(noted) = &current_list
            && task_list(Some(noted)) != task_list(list.map(str::trim))
        {
            bail!(naming!(
                [path],
                "the note at {path:?} names task list {noted:?}, but the call was made on {:?}. If the task is still there, set the note's googleTaskListId to that list and {}. If it was moved or its place is unclear, leave the note and the record as they are and reconcile both",
                task_list(list),
                if sim.live() {
                    "run the same command again"
                } else {
                    VIEW_NEXT
                }
            ));
        }
        if bind {
            let raw = doc.raw().to_owned();
            // The note may have acquired a newer list since the record was queued.
            if current.is_none() {
                doc.patch("googleTaskId", Some(expected))?;
            }
            // Without the mark of the call the same holds for a note that has
            // the ID now.
            if (links || !sim.live())
                && current_list.is_none()
                && let Some(list) = data["googleTaskListId"].as_str()
            {
                doc.patch("googleTaskListId", Some(list))?;
            }
            if raw != doc.raw() {
                return Ok(Some((path.to_owned(), raw, doc.raw().to_owned())));
            }
        }
        Ok(None)
    }

    /// Record the live effect of a change that a person found applied after an
    /// unknown outcome, or that a delete has nothing left to do. The record must
    /// have no receipt and either be one that may have been applied, or a delete
    /// whose item the provider did not find. `expected_intent` must be the intent
    /// `google status` showed, so the confirmation binds to that exact record
    /// version. A saved ID must match `remote_id` exactly and already belong to
    /// the record's note. The receipt uses the existing schema and is saved only
    /// after every replay guard accepts it under the workspace lock; drain then
    /// settles it locally without another call.
    pub fn confirm_applied(&self, id: &str, expected_intent: &str, remote_id: &str) -> Result<()> {
        let mut sim = Simulation::open(self, true)?;
        let record = self.records()?.into_iter().find(|r| r.id() == id);
        if let Some(reason) = record.as_ref().and_then(|r| r.web_hold(&sim)) {
            bail!("{reason}");
        }
        ensure!(
            sim.live(),
            "google confirm applies only to provider gws. Reconcile the offline fixture and restore its receipt instead"
        );
        let record = record.context("unknown outbox id. Run google status")?;
        record.check_unsettled(self, &sim)?;
        if !record.may_have_been_applied(&sim) && !record.nothing_to_delete() {
            // A ledger that cannot be read is not what is said here first.
            if let Ok(ledger) = Ledger::load(self) {
                record.still_approved(&sim, &ledger, "cannot be confirmed")?;
            }
            if let Some(reason) = record.calendar_refusal(self, &sim) {
                let reason = Claims::read(self).reason(self, &sim, &record, Reason::plain(reason));
                bail!("record {id} cannot be confirmed, so nothing was changed. {reason}");
            }
            let ledger = Ledger::load(self)?;
            let next = match self.next_step(&sim, &ledger, &record) {
                Some(reason) => Claims::read(self).reason(self, &sim, &record, reason),
                None => Reason::plain(
                    "Check its original note, then run google drain --dry-run, which shows what a drain does with every record. \"Choosing what a live drain settles\" in docs/live-run.md says which of them a drain may name",
                ),
            };
            bail!(
                "record {id} is not held with an unrecorded provider outcome, so it cannot be confirmed. {next}"
            );
        }
        // Before any check of the ledger or a note, so that none can skip it.
        record.check_intent(expected_intent)?;
        let result = self
            .check_confirmation(&sim, &record, Some(remote_id))
            .with_context(|| {
                format!(
                    "record {id} cannot be confirmed as it is, so nothing was changed. Keep it held and run google drain --dry-run, which shows the ways on. {GIVE_UP}. Cause"
                )
            })?;
        sim.stage_confirmed(&record.data, &result)?;
        // A saved receipt that does not settle would leave no command that takes
        // the record, so the drain's own checks read it before it is saved.
        let refused = || {
            format!(
                "the drain would not settle this confirmation of record {id}, so nothing was changed. {GIVE_UP}"
            )
        };
        let ledger = Ledger::load(self)?;
        let replay = self.replay(false).preflight(&sim, &ledger, &record);
        ensure!(
            matches!(
                replay.with_context(refused)?,
                Replay::Apply {
                    receipt: Some(_),
                    ..
                }
            ),
            refused()
        );
        sim.save()
    }

    /// `confirmable` for a refusal that a command gives, which names a claim
    /// first. A hold gets its claim from the `Claims` that its scan has read.
    fn check_confirmation(
        &self,
        sim: &Simulation,
        record: &Record,
        remote_id: Option<&str>,
    ) -> Result<String> {
        self.confirmable(sim, record, remote_id).map_err(|error| {
            let claim = Claims::read(self).over(self, sim, record, &Reason::of(&error));
            claim.map_or(error, |claim| Claimed(claim).into())
        })
    }

    /// Every check of `google confirm` on a change that may have been applied, or
    /// on a delete that found no item. It saves nothing, so every text that
    /// offers the command for a task asks here first. For a calendar change only
    /// the commands ask, and `calendar_hold` says so. It reads what is on disk,
    /// also in a preview, because that is what the command will find. Without
    /// `remote_id` it takes the saved ID, and for an insert that has none the
    /// one its note or the ledger allows. Returns the ID it accepted.
    fn confirmable(
        &self,
        sim: &Simulation,
        record: &Record,
        remote_id: Option<&str>,
    ) -> Result<String> {
        ensure!(
            sim.live(),
            "google confirm applies only to provider gws. Reconcile the offline fixture and restore its receipt instead"
        );
        let ws = self.replay(false);
        let ledger = Ledger::load(&ws)?;
        let (r, id) = (&record.data, record.id());
        ensure!(
            r["status"] != "prepared",
            "record {id} is only prepared, and no drain settles a receipt of such a record"
        );
        if record.calendar() {
            ws.no_other_receipt(sim, id)?;
            ledger.check_tracked(sim, r, remote_id)?;
        }
        let saved = r["googleTaskId"].as_str().unwrap();
        record.check_task_list()?;
        record.check_google_ids()?;
        if let Some(remote_id) = remote_id {
            ensure!(
                if record.new_insert() {
                    crate::provider::google_id(remote_id)
                } else {
                    saved == remote_id
                },
                "remote ID for {id} must be the ID of the item this record created, or exactly its saved googleTaskId"
            );
        }
        // A receipt settles these without the checks a new call gets, so they
        // are made here.
        // The same match a replay needs (validate_task), so a note that only
        // shares the ID never vouches for a transition.
        if matches!(r["op"].as_str(), Some("complete" | "reopen")) {
            let mut linked = 0;
            for path in all_note_paths(&ws)? {
                // A note that cannot be read may carry the same link, so the
                // count would prove nothing without it.
                let doc = ws.task_note(&path).with_context(|| {
                    format!(
                        "confirming {id} needs the task links of every note. Repair the note named here first"
                    )
                })?;
                linked += usize::from(
                    text(&doc, "googleTaskId").as_deref() == Some(saved)
                        && task_list(text(&doc, "googleTaskListId").as_deref())
                            == task_list(r["googleTaskListId"].as_str()),
                );
            }
            ensure!(
                linked == 1,
                "{linked} notes carry the saved googleTaskId and task list of {id}, and confirming needs exactly one. Its note may have been linked to another task since. Reconcile the items by hand before confirming"
            );
        }
        let result = match remote_id {
            Some(remote_id) => remote_id.to_owned(),
            None if record.new_insert() => ws.confirmable_insert(sim, &ledger, record)?,
            None => saved.to_owned(),
        };
        let replay = ws.check_apply(sim, &ledger, record, Some(result.clone()), true)?;
        if let Replay::Apply { targets, .. } = replay
            && r["op"] == "calendarUpsert"
        {
            // A receipt that waits follows its event to a note that moved. A new
            // one is saved only while the note is where the change was queued.
            let path = r["taskPath"].as_str().unwrap();
            ensure!(
                targets == [path],
                naming!(
                    targets.iter().map(String::as_str).chain([path]),
                    "the note of this change is not at {path:?}, and {targets:?} links the event now"
                )
            );
            let (_, dest) = sim.destination(None)?;
            ledger.check_only_event(&ws, sim, path, dest, Some(&result))?;
        }
        Ok(result)
    }

    /// A receipt that waits can still change the ledger and the notes, and it can
    /// be what the confirmation would wait for. The checks of a calendar change
    /// need both as they are when it settles, so the other one is settled first.
    fn no_other_receipt(&self, sim: &Simulation, id: &str) -> Result<()> {
        for other in self.records()? {
            if other.id() == id
                || other.data["status"] == "synced"
                || !sim.has_receipt(other.id())
                || !(other.calendar() || sim.receipt(&other.data).is_err())
            {
                continue;
            }
            let Err(why) = other.check_unsettled(self, sim) else {
                continue;
            };
            bail!(Reason::of(&why).map(|why| format!(
                "record {} has a receipt that is not settled, and that can change what this confirmation depends on, so it comes first: {why}",
                other.id()
            )));
        }
        Ok(())
    }

    /// The only ID that can confirm this insert when its note or the ledger
    /// already names one, or a stand-in that nothing knows.
    fn confirmable_insert(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
    ) -> Result<String> {
        let path = record.data["taskPath"].as_str().unwrap();
        if record.calendar() {
            let Some(known) = ledger.known_event(self, sim, &record.data)? else {
                return Ok(crate::simulation::stand_in(record.id()));
            };
            ensure!(
                crate::provider::google_id(&known),
                naming!(
                    [path],
                    "the note at {path:?} or its ledger entry already names event {known:?}, which cannot be a Google ID"
                )
            );
            return Ok(known);
        }
        let Some(known) = text(&self.task_note(path)?, "googleTaskId") else {
            return Ok(crate::simulation::stand_in(record.id()));
        };
        ensure!(
            crate::provider::google_id(&known),
            naming!(
                [path],
                "the note at {path:?} already carries {known:?}, which cannot be a Google ID. Correct or remove that link first"
            )
        );
        Ok(known)
    }

    /// Give up a change on a person's decision: move its record out of the
    /// outbox as it is, without a receipt. `not_applied` is the statement of
    /// the person that the provider was checked. Only an insert that was never
    /// called needs none: any other record can be the last trace of an item or
    /// of a change. Returns the new path of the record.
    pub fn end(&self, id: &str, expected_intent: &str, not_applied: bool) -> Result<String> {
        let sim = Simulation::open(self, true)?;
        let record = self.records()?.into_iter().find(|r| r.id() == id);
        let record = record.context("unknown outbox id. Run google status")?;
        if let Some(reason) = record.web_hold(&sim) {
            bail!("{reason}");
        }
        record.check_unsettled(self, &sim)?;
        record.check_intent(expected_intent)?;
        let never_called = record.new_insert()
            && matches!(record.data["status"].as_str(), Some("ready" | "prepared"))
            && record.preparation_conflicts(&sim).is_empty();
        if !not_applied && !never_called {
            let confirm = if record.awaits_confirmation(&sim) || record.nothing_to_delete() {
                match self.check_confirmation(&sim, &record, None) {
                    Ok(_) => format!(
                        " If you find that the change was applied, or that only the item of a delete is gone, confirm the record instead with the ID of that item, as its hold in google drain --dry-run says{}.",
                        record.id_unchecked()
                    ),
                    Err(refusal) => format!(" {}.", Record::refused(&refusal)),
                }
            } else {
                String::new()
            };
            bail!(
                "record {id} is not an insert that was never called, so ending it could leave an item or a change that nobody knows. Nothing was changed.{confirm} \"Ending a record\" in docs/live-run.md says what to check first and how to end it then"
            );
        }
        let ended = format!("{ENDED}/{id}.json");
        let target = self.checked(&ended)?;
        ensure!(
            !target.try_exists()?,
            "{ended} already exists, so record {id} was not moved. Check why two records have this id, then move the earlier file away"
        );
        // The desktop app takes the lock of atask for its writes, but an editor
        // or a sync service does not. This narrows the time in which one of them
        // can replace the file unseen, and does not close it. The same goes for a
        // file that appears at the target now: the rename replaces it.
        ensure!(
            record.unchanged(),
            "record {id} changed while it was checked, so it was not moved. Make sure the desktop app is closed, then run google status again"
        );
        let folder = target.parent().unwrap();
        let created = !folder.try_exists()?;
        let moved = fs::create_dir_all(folder).and_then(|()| fs::rename(&record.path, &target));
        if moved.is_err() && created {
            // A refusal changes nothing. This removes only an empty folder.
            let _ = fs::remove_dir(folder);
        }
        moved.with_context(|| {
            format!("cannot move record {id} to {ended}, so it stays in the outbox. Check permissions on {OUTBOX} and {ENDED}")
        })?;
        Ok(ended)
    }

    /// Allow one provider call for a record as it is now, on a person's
    /// decision. It refuses what the next drain would not send, and makes no
    /// call itself. `not_applied` states that an earlier call left nothing,
    /// `new_item` that the saved task is gone and the change creates another.
    /// Apart from that task ID only the approval is written. Returns the name
    /// that selects the record for the drain.
    pub fn approve(
        &self,
        id: &str,
        expected_intent: &str,
        not_applied: bool,
        new_item: bool,
    ) -> Result<String> {
        let sim = Simulation::open(self, true)?;
        let mut records = self.records()?;
        let at = (records.iter().position(|r| r.id() == id))
            .context("unknown outbox id. Run google status")?;
        let record = &mut records[at];
        if let Some(reason) = record.web_hold(&sim) {
            bail!("{reason}");
        }
        ensure!(
            sim.live(),
            "google approve applies only to provider gws. The offline fixture needs no approval: run google drain --dry-run, which shows the next step"
        );
        record.check_unsettled(self, &sim)?;
        let not_sent = |why: Reason| {
            anyhow::anyhow!(
                "record {id} was not approved, because a drain would not send it. Cause: {why}"
            )
        };
        let refused = |why| not_sent(Claims::read(self).reason(self, &sim, record, why));
        let saved = record.saved_update(&sim);
        let ledger = Ledger::load(self);
        if record.data[SEND_APPROVAL]["plan"].is_string()
            && ledger.as_ref().is_ok_and(|l| record.approved(&sim, l))
        {
            bail!(
                "record {id} was not approved again, because the plan that queued it still approves it. google drain --dry-run -- {} shows whether a drain sends it",
                record.name()
            );
        }
        if !saved && let Some(reason) = record.calendar_refusal(self, &sim) {
            return Err(refused(Reason::plain(reason)));
        }
        let ledger = ledger?;
        if saved && let Some(calendar) = ledger.calendar_of(&record.data) {
            return Err(refused(Reason::plain(format!(
                "the ledger has its event {} on calendar {calendar}, and the record is for calendar {}. {}",
                record.data["googleTaskId"],
                record.data["calendarId"],
                record.calendar_hold(&sim)
            ))));
        }
        // The event can have lost its entry since the plan was reviewed.
        if saved && !record.data[SEND_APPROVAL]["plan"].is_null() {
            return Err(refused(Reason::plain(format!(
                "a reviewed plan queued it, and nothing else approves a change of a plan. {GIVE_UP}"
            ))));
        }
        // What is left of the calendar is refused below, whatever its intent and
        // the options.
        let sendable = saved || !record.calendar();
        if sendable {
            record.check_intent(expected_intent)?;
        }
        let found = record.data.clone();
        if new_item && sendable {
            let saved = record.data["googleTaskId"].as_str().unwrap_or_default();
            ensure!(
                record.data["op"] == "upsert" && !record.new_insert(),
                "Only an upsert of a saved task can become a new one, and record {id} is none. Nothing was changed. google drain --dry-run shows its next step"
            );
            let refused = |why| {
                let why = Claims::read(self).reason(self, &sim, record, why);
                anyhow::anyhow!("record {id} was not approved, because {why}")
            };
            // Such an ID does not show that its task is gone.
            if let Err(why) = record.check_google_ids() {
                return Err(refused(give_up(&why)));
            }
            // Any command that a later refusal names would carry the intent of
            // the insert, which is not on disk.
            if !not_applied && record.awaits_confirmation(&sim) {
                let why = record.live_recovery(self, &sim);
                return Err(refused(why.map(|why| {
                    format!("what its earlier call did is not known. {why}")
                })));
            }
            let list = task_list(record.data["googleTaskListId"].as_str());
            for path in all_note_paths(self)? {
                let doc = self.task_note(&path).map_err(|error| {
                    refused(Reason::of(&error).also([&path]).map(|error| {
                        format!(
                            "{path:?} may link its task. Repair that note first. Cause: {error}"
                        )
                    }))
                })?;
                if text(&doc, "googleTaskId").as_deref() == Some(saved)
                    && task_list(text(&doc, "googleTaskListId").as_deref()) == list
                {
                    return Err(refused(naming!(
                        [&path],
                        "a note still carries the googleTaskId {saved:?} of record {id}: {path:?}. Nothing was changed. If that task is gone for good, take the ID out of that note, then run the same command again"
                    )));
                }
            }
            // Without the ID, a preparation whose note is missing would look like
            // an insert that never landed. The record on disk is not dropped.
            let note = record.data["taskPath"].as_str().unwrap();
            if record.data["status"] == "prepared" && self.task_note(note).is_err() {
                let next = self.replay_of(&sim, &ledger, &records, at);
                let why = next.err().map_or_else(
                    || {
                        Reason::plain(
                            "its note changed while it was checked. Run the same command again",
                        )
                    },
                    |why| Reason::of(&why),
                );
                let why = Claims::read(self).reason(self, &sim, &records[at], why);
                bail!("record {id} was not approved, because {why}");
            }
            record.data["googleTaskId"] = json!("");
            let intent = crate::simulation::intent(&record.data);
            record.data[SEND_APPROVAL] = json!({"intent": intent, "newItem": true});
        }
        if let Err(why) = self.approvable(&sim, &ledger, &mut records, at, not_applied) {
            let why = Claims::read(self).reason(self, &sim, &records[at], Reason::of(&why));
            return Err(not_sent(why));
        }
        let record = &records[at];
        // Last, so that it hides no other reason.
        ensure!(
            !(saved && not_applied),
            "record {id} was not approved and nothing was changed. It is an event update, and only a task change takes a word on what an earlier call left. Compare the event with the queued change as docs/live-run.md describes, then run the same command without that option"
        );
        // Only the lock of atask is held, as in `end`.
        let now = Record {
            path: record.path.clone(),
            data: found,
        };
        ensure!(
            now.unchanged(),
            "record {id} changed while it was checked, so it was not approved. Make sure the desktop app is closed, then run google status again"
        );
        if let Err(error) = record.save(self) {
            // The file is replaced before its folder is synced.
            ensure!(
                !record.unchanged(),
                "record {id} has its approval now, but a power loss may still undo that. Do not run google approve again. Look at sendApproval in its recordFile and run google drain --dry-run -- {}, which shows whether a drain sends it. Cause: {error:#}",
                record.name()
            );
            return Err(error);
        }
        Ok(record.name())
    }

    /// Approve one of these records in memory, unless the next drain would not
    /// send it then.
    fn approvable(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        records: &mut [Record],
        at: usize,
        not_applied: bool,
    ) -> Result<()> {
        let record = &mut records[at];
        let new_item = record.replaces_task();
        let mut approval = json!({
            "intent": crate::simulation::intent(&record.data),
            "approvedAt": clock::now().to_rfc3339(),
        });
        if not_applied {
            approval["notApplied"] = json!(true);
        }
        if new_item {
            approval["newItem"] = json!(true);
        }
        if let Some(list) = record.note_list(self) {
            approval["noteList"] = list;
        }
        // Without a word on what the earlier call did, a task keeps the approval
        // that it used, and is refused below as the drain holds it.
        if not_applied || record.calendar() || !record.outlived_call(sim) {
            record.data[SEND_APPROVAL] = approval;
        }
        let next = self.replay_of(sim, ledger, records, at)?;
        let record = &records[at];
        match next {
            Replay::Apply { receipt: None, .. } => Ok(()),
            Replay::LinkedPatch(_) => bail!("only the offline fixture sends this record"),
            Replay::Discard => bail!(
                "its change never landed in the note: the next drain that names it drops it without a call"
            ),
            Replay::Apply { .. } => {
                bail!(
                    "record {} has a receipt. {}",
                    record.id(),
                    record.settle_step()
                )
            }
        }
    }

    /// What the next drain that names this record does with it.
    fn replay_of(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        records: &[Record],
        at: usize,
    ) -> Result<Replay> {
        let unsettled: Vec<_> = (records.iter())
            .filter(|r| r.data["status"] != "synced")
            .filter_map(|r| Unsettled::new(self, sim, r))
            .collect();
        let mut holds = Holds::inspect(self, sim, ledger, records, &BTreeMap::new());
        holds.share_waits(&unsettled, self, sim, ledger, records);
        let record = &records[at];
        self.replay_or_wait(&unsettled, sim, ledger, record, holds.reason(record))
            .map_err(anyhow::Error::new)?
    }

    pub fn retry(&self, id: &str) -> Result<()> {
        let sim = Simulation::open(self, true)?;
        let records = self.records()?;
        let ledger = Ledger::load(self)?;
        let holds = Holds::inspect(self, &sim, &ledger, &records, &BTreeMap::new());
        let mut record = records
            .into_iter()
            .find(|r| r.id() == id)
            .context("unknown outbox id. Run google status")?;
        self.release(&sim, &ledger, &holds, &mut record)
            .map_err(|error| {
                let claim = (holds.claims).reason(self, &sim, &record, Reason::of(&error));
                anyhow::anyhow!("{claim}")
            })
    }

    /// Every check of `google retry`, which also decides whether it is offered.
    fn check_release(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        holds: &Holds,
        record: &Record,
    ) -> Result<()> {
        record.check_replay(self, sim, ledger, true)?;
        // An explicit retry can release an empty-ID interruption, but
        // cannot erase the evidence of a saved ID awaiting its binding.
        if record.new_insert() && record.data["status"] == "syncing" {
            if let Some(reason) = record.missing_calendar_note(self, sim) {
                bail!(reason);
            }
        } else if let Some(reason) = holds.reasons.get(record.id()) {
            bail!(reason.clone());
        }
        // An approval is for a drain by atask. What this releases, the desktop
        // app would send without one.
        if !sim.sends() {
            let next = self.next_step(sim, ledger, record);
            let next = next.unwrap_or_else(|| record.approve_step(self, sim));
            bail!(next.map(|next| {
                format!("google retry releases no record with provider: gws, so nothing was changed. {next}")
            }));
        }
        if record.calendar() {
            ledger.authorize(self, sim, &record.data, None)?;
        }
        Ok(())
    }

    fn release(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        holds: &Holds,
        record: &mut Record,
    ) -> Result<()> {
        self.check_release(sim, ledger, holds, record)?;
        let r = &mut record.data;
        // An imported interruption may have zero attempts. An explicit retry
        // must not turn it into a delete eligible for automatic removal.
        if r["op"] == "calendarDelete" && r["attempts"] == 0 && r["lastError"].is_null() {
            r["lastError"] = json!(RELEASED_DELETE);
        }
        r["status"] = json!("ready");
        r["updatedAt"] = json!(Utc::now().to_rfc3339());
        r.as_object_mut().unwrap().remove("nextRetryAt");
        record.save(self)
    }

    // The recorded path is pre-move. Look for the task/list pair across all
    // note paths, including when another note has taken the original path.
    fn validate_task(&self, data: &Value) -> Result<()> {
        let deleting = data["op"] == "delete";
        if deleting {
            let path = data["taskPath"].as_str().unwrap();
            ensure!(
                self.fixture_note(path)?
                    .parent()
                    .is_some_and(|dir| dir.is_dir()),
                naming!(
                    [path],
                    "incomplete task scan for {path:?}. Please restore its parent folder or create it empty if the notes were removed"
                )
            );
        }
        let mut found = None;
        let mut skipped = None;
        self.each_task_note(|path, doc| {
            // Transitions require a positive match. A delete needs proof
            // of absence, so any unreadable note must hold that delete.
            let doc = match doc {
                Err(error) if !deleting => {
                    skipped.get_or_insert(error);
                    return Ok(());
                }
                result => result?,
            };
            if text(doc, "googleTaskId").as_deref() != data["googleTaskId"].as_str() {
                return Ok(());
            }
            let recorded = data["googleTaskListId"].as_str();
            if deleting {
                if !distinct_task_lists(recorded, text(doc, "googleTaskListId").as_deref()) {
                    bail!(naming!(
                        [path],
                        "task is still linked at {path:?}. Reconcile the task and list links before deleting"
                    ));
                }
            } else if task_list(text(doc, "googleTaskListId").as_deref()) == task_list(recorded) {
                self.ensure_unclaimed(doc)?;
                ensure!(
                    found.is_none(),
                    "ambiguous task. Reconcile duplicate Google task links before replay"
                );
                found = Some(Status::explicit(doc).context(
                    "missing or invalid transition status. Check the current task before replay",
                )?);
            }
            Ok(())
        })?;
        if !deleting {
            if found.is_none()
                && let Some(error) = skipped
            {
                return Err(error).context("task not found. A note could not be checked");
            }
            let status =
                found.context("task not found. Restore its task and list links before replay")?;
            ensure!(
                (status == Status::Done) == (data["op"] == "complete"),
                "stale task transition. Reconcile the outbox with the current note status before replay"
            );
        }
        Ok(())
    }

    // Maru promotes before the bucket move. Only the original note can
    // confirm a prepared transition. A missing subtree proves nothing.
    fn prepared_landed(&self, record: &Record) -> Result<bool> {
        let r = &record.data;
        let path = r["taskPath"].as_str().unwrap();
        let file = self.fixture_note(path)?;
        let exists = file
            .try_exists()
            .context("cannot inspect prepared note. Check its permissions")?;
        let id = r["googleTaskId"].as_str().unwrap();
        let op = r["op"].as_str().unwrap();
        ensure!(
            id.trim() == id && (!id.is_empty() || record.new_insert()),
            "invalid prepared provider ID. Restore the original outbox record"
        );
        if op == "calendarDelete" {
            return Ok(true); // The ledger, parent and all live links still gate deletion.
        }
        if !exists && record.new_insert() {
            ensure!(
                file.parent().is_some_and(|p| p.is_dir()),
                naming!(
                    [path],
                    "missing prepared note directory for {path:?}. Restore the directory and check the original note"
                )
            );
            return Ok(false);
        }
        if record.calendar() || (op == "delete" && !exists) {
            return Ok(true);
        }

        let doc = self.task_note(path)?;
        self.ensure_unclaimed(&doc)?;
        let list = r["googleTaskListId"].as_str();
        let current = text(&doc, "googleTaskListId");
        ensure!(
            text(&doc, "googleTaskId").as_deref().unwrap_or_default() == id
                && (task_list(current.as_deref()) == task_list(list)
                    || (op == "upsert" && current.is_none())),
            naming!(
                [path],
                "prepared task links changed at {path:?}. Restore the original task and list links before replay"
            )
        );
        if !id.is_empty() {
            // A transition matches its note as validate_task does.
            let distinct: fn(Option<&str>, Option<&str>) -> bool = match op {
                "complete" | "reopen" => |a, b| task_list(a) != task_list(b),
                _ => distinct_task_lists,
            };
            self.check_other_task_links(path, id, list, current.as_deref(), distinct)?;
        }
        match op {
            "upsert" => Ok(true),
            "delete" => Ok(false),
            _ => {
                let status = Status::explicit(&doc).context(
                    "invalid prepared transition status. Restore the explicit task status",
                )?;
                Ok((status == Status::Done) == (op == "complete"))
            }
        }
    }

    /// Dropping a preparation that never landed is not a call, so it waits for
    /// no other record.
    pub(crate) fn discards(&self, sim: &Simulation, ledger: &Ledger, record: &Record) -> bool {
        record.data["status"] == "prepared"
            && matches!(self.preflight(sim, ledger, record), Ok(Replay::Discard))
    }

    /// What a record does now, or why it waits for others. The note of a
    /// preparation is read once: if its change landed between two readings, the
    /// record would neither be dropped nor wait.
    fn replay_or_wait(
        &self,
        unsettled: &[Unsettled],
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
        held: Option<&Reason>,
    ) -> Result<Result<Replay>, Reason> {
        let never = record.decided_alone(sim) && !record.approved(sim, ledger);
        let prepared = (never || record.data["status"] == "prepared")
            .then(|| self.preflight(sim, ledger, record));
        if !never
            && !matches!(prepared, Some(Ok(Replay::Discard)))
            && let Some(reason) = Unsettled::waits(unsettled, self, sim, ledger, record, held)
        {
            return Err(reason);
        }
        Ok(prepared.unwrap_or_else(|| self.preflight(sim, ledger, record)))
    }

    pub(crate) fn preflight(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
    ) -> Result<Replay> {
        let data = &record.data;
        let note = data["taskPath"].as_str().unwrap();
        // The confirmed update below does not go through check_replay.
        if let Some(reason) = record.web_hold(sim) {
            bail!("{reason}");
        }
        if record.link_retry(sim, ledger) {
            self.fixture_note(note)?;
            let owner = ledger
                .confirmed_owner(self, sim, data)
                .map_err(|error| record.link_retry_reason().around(error))?;
            ensure!(
                data["nextRetryAt"].is_null()
                    || data["nextRetryAt"]
                        .as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|t| t <= Utc::now()),
                "confirmed update is not due or has an invalid retry time. Check nextRetryAt and {VIEW_NEXT}"
            );
            return Ok(Replay::LinkedPatch(owner));
        }
        let receipt = record.check_replay(self, sim, ledger, false)?;
        // Dropping a preparation that never landed is not a call. Read the note
        // once: it can change, and two answers could miss both exits.
        let landed = data["status"] != "prepared" || self.prepared_landed(record)?;
        let calls = receipt.is_none() && landed;
        let check = || self.check_apply(sim, ledger, record, receipt, landed);
        if calls {
            record.check_send(self, sim, ledger, check)
        } else {
            check()
        }
    }

    /// The ledger and the note of this record as they are on disk. A file that
    /// cannot be read is an error, never the same as one that is not there.
    fn call_files(&self, record: &Record) -> Result<[Option<Vec<u8>>; 2]> {
        let read = |path: &str| match fs::read(self.checked(path)?) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            read => (read.map(Some)).with_context(|| naming!([path], "cannot read {path:?}")),
        };
        let note = record.data["taskPath"].as_str().unwrap();
        Ok([read(crate::calendar::LEDGER)?, read(note)?])
    }

    /// Check a calendar change once more, last before its call and with the
    /// ledger as it is on disk then. The files are read first, so what another
    /// program writes from here on shows after the call.
    fn last_look(
        &self,
        sim: &Simulation,
        record: &Record,
    ) -> Result<(Ledger, [Option<Vec<u8>>; 2])> {
        let files = self.call_files(record)?;
        let ledger = Ledger::load(self)?;
        let next = self.preflight(sim, &ledger, record)?;
        ensure!(
            matches!(next, Replay::Apply { receipt: None, .. }),
            "record {} changed during this drain, so it was not sent or changed. Run google drain --dry-run, which shows its next step",
            record.id()
        );
        Ok((ledger, files))
    }

    /// What holds this record from a replay of its own, if anything does.
    fn next_step(&self, sim: &Simulation, ledger: &Ledger, record: &Record) -> Option<Reason> {
        let held = match record.check_replay(self, sim, ledger, false) {
            Ok(_) if sim.live() => self.preflight(sim, ledger, record).err(),
            checked => checked.err(),
        };
        held.map(|error| Reason::of(&error))
    }

    /// The checks of one replay on the note and the ledger. With a receipt they
    /// decide whether it settles. `landed` says that the change of a prepared
    /// record is on its note.
    fn check_apply(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
        receipt: Option<String>,
        landed: bool,
    ) -> Result<Replay> {
        let data = &record.data;
        self.fixture_note(data["taskPath"].as_str().unwrap())?;
        // It is dropped without a call, whatever the ledger has.
        if !landed {
            return Ok(Replay::Discard);
        }
        if receipt.is_none() && record.unbound_update(sim, ledger) {
            if let Err(why) = ledger.check_unbound(self, sim, data) {
                bail!(give_up(&why));
            }
        } else if record.calendar() {
            let authorize = || ledger.authorize(self, sim, data, receipt.as_deref());
            if receipt.is_some() || !sim.live() {
                authorize()?;
            } else if let Err(why) = if data["op"] == "calendarDelete" {
                // First, because nothing takes back what this lets through.
                (ledger.check_delete(self, sim, data, None)).and_then(|()| authorize())
            } else {
                authorize().and_then(|()| crate::calendar::check_values(self, sim, data))
            } {
                bail!(give_up(&why));
            }
        }
        record.check_payload()?;
        if receipt.is_none() {
            record.check_task_list()?;
            if sim.live()
                && let Err(why) = record.check_google_ids()
            {
                bail!(give_up(&why));
            }
        }
        if record.calendar() {
            if receipt.is_none()
                && let Some(reason) = record.missing_calendar_note(self, sim)
            {
                bail!(reason);
            }
            let targets = ledger.validate_note(self, sim, data, receipt.as_deref(), None)?;
            return Ok(Replay::Apply { receipt, targets });
        }
        if data["op"] == "upsert" {
            self.task_upsert(sim, data, receipt.as_deref(), false)?;
        } else {
            ensure!(
                data["googleTaskId"] != "",
                "missing task id. Repair the outbox before replay"
            );
            // A prepared transition already verified the unique original
            // task. Ready transitions can instead follow it across a move.
            if receipt.is_none() && (data["status"] != "prepared" || data["op"] == "delete") {
                self.validate_task(data)?;
            }
        }
        Ok(Replay::Apply {
            receipt,
            targets: Vec::new(),
        })
    }

    /// Settle and send the named records, each as `ID=INTENT` from
    /// `drain_view`. Without names the offline fixture drains every record,
    /// and a live drain is refused. With `settle_only` a record that needs a
    /// provider call is held instead.
    pub fn drain(&self, named: &[String], settle_only: bool) -> Result<DrainReport> {
        let sim = Simulation::open(self, true)?;
        ensure!(
            !sim.live() || !named.is_empty(),
            "with provider gws a drain takes only the records it is given, so nothing was sent or changed. Run `{atask} google drain --dry-run --settle-only`, check the outcome of every record, then pass the name it shows for each record to settle: `{atask} google drain --settle-only -- NAME...`. That command makes no call. docs/live-run.md says when one may be made{note}",
            atask = command(&self.root),
            note = command_note(&self.root)
        );
        self.replay(false).drain_locked(sim, named, settle_only)
    }

    /// What `drain` would do with the same arguments, or with every record. It
    /// runs the same replay on copies, so it calls and writes nothing, and it
    /// takes every call it would make as successful.
    pub fn drain_view(&self, named: &[String], settle_only: bool) -> Result<DrainView> {
        let sim = Simulation::open(self, false)?;
        sim.check_adapter()?;
        let mut records = self.records()?;
        let chosen = chosen(&records, named)?;
        records.retain(|r| chosen.contains(r.id()));
        // Settlement comes first, as in the drain.
        records.sort_by_key(|r| (r.data["status"] == "synced", !sim.has_receipt(r.id())));
        let mut views: Vec<_> = records
            .iter()
            .map(|r| RecordView {
                id: r.id().into(),
                op: r.data["op"].as_str().unwrap().into(),
                outcome: "none",
                receipt: matches!(sim.receipt(&r.data), Ok(Some(_))),
                reason: None,
                name: r.name(),
            })
            .collect();
        let mut report = self.replay(true).drain_locked(sim, named, settle_only)?;
        for view in &mut views {
            view.reason = report
                .held
                .remove(&view.id)
                .map(|reason| reason.to_string());
            view.outcome = if report.called.contains_key(&view.id) {
                "send"
            } else if view.reason.is_some() {
                "hold"
            } else if report.discarded.contains(&view.id) {
                "discard"
            } else if report.synced.contains(&view.id) {
                "settle"
            } else {
                "none"
            };
        }
        Ok(DrainView {
            dry_run: true,
            records: views,
        })
    }

    /// Restrict MCP replay to the selected fixture. Check the same locked
    /// backend used for the entire drain, before changing any records.
    pub fn drain_fixture(&self) -> Result<DrainReport> {
        let sim = Simulation::open(self, true)?;
        ensure!(
            !sim.live(),
            "MCP drain requires an offline fixture. Use an isolated workspace with fake-gws"
        );
        self.replay(false).drain_locked(sim, &[], false)
    }

    // `self` comes from `replay`. On a preview nothing below reaches disk or
    // the provider.
    fn drain_locked(
        &mut self,
        mut sim: Simulation,
        named: &[String],
        settle_only: bool,
    ) -> Result<DrainReport> {
        let mut ledger = Ledger::load(self)?;
        let mut records = self.records()?;
        // Checked once, because a linked update rewrites its own path.
        let chosen = chosen(&records, named)?;
        let mut unsettled: Vec<_> = records
            .iter()
            .filter(|r| r.data["status"] != "synced" && !chosen.contains(r.id()))
            .filter_map(|r| Unsettled::new(self, &sim, r))
            .collect();
        // The fixture's drain without names keeps going past a receipt it has
        // to hold. A live drain always has names, and so does its view.
        let left = |ws: &Self, sim: &Simulation, record: &Record| {
            (sim.live() || !named.is_empty())
                .then(|| Unsettled::new(ws, sim, record))
                .flatten()
        };
        let mut report = DrainReport::default();
        let mut not_started = Vec::new();
        // Records whose file is gone, so that no view shows them.
        let mut lost = BTreeSet::new();
        // The first record whose file another program changed during its call.
        let mut overtaken: Option<String> = None;
        let mut holds = Holds::default();
        // A receipt can take away what speaks against a delete, such as another
        // event of its note. As in the plan, that holds the delete too.
        let held_before_receipts: BTreeSet<String> = (records.iter())
            .filter(|r| chosen.contains(r.id()) && r.data["status"] != "synced")
            .filter(|r| r.data["op"] == "calendarDelete" && r.decided_alone(&sim))
            .filter(|r| self.preflight(&sim, &ledger, r).is_err())
            .map(|r| r.id().to_owned())
            .collect();
        // Settle every receipt before reserving notes or considering new calls.
        // A failed settlement remains on disk with its receipt for the next run.
        for receipts in [true, false] {
            if !receipts {
                holds = Holds::inspect(self, &sim, &ledger, &records, &report.held);
                holds.share_waits(&unsettled, self, &sim, &ledger, &records);
            }
            for record in &mut records {
                if record.data["status"] == "synced"
                    || sim.has_receipt(record.id()) != receipts
                    || !chosen.contains(record.id())
                {
                    continue;
                }
                let id = record.id().to_owned();
                let held = holds.reason(record);
                let next = match self.replay_or_wait(&unsettled, &sim, &ledger, record, held) {
                    Ok(next) => next,
                    Err(reason) => {
                        report.held.insert(id, reason);
                        unsettled.extend(left(self, &sim, record));
                        continue;
                    }
                };
                // The last gate before the client, whatever preflight saw.
                let replay = match next {
                    Ok(Replay::Apply { receipt: None, .. })
                        if held_before_receipts.contains(&id) =>
                    {
                        // It passes every check now, so the old reason is no
                        // longer true, and no note it is about has a claim.
                        Err(Reason::plain(held_at_the_start(&id)).into())
                    }
                    Ok(replay @ (Replay::LinkedPatch(_) | Replay::Apply { receipt: None, .. })) => {
                        record.check_send(self, &sim, &ledger, || Ok(replay))
                    }
                    replay => replay,
                };
                // An earlier call takes time, and another program can write the
                // file meanwhile. What follows drops the record, sends it or
                // saves over it.
                if sim.live() && !self.preview && !record.unchanged() {
                    let reason = format!(
                        "record {id} changed during this drain, so it was not sent or changed. Run google drain --dry-run, which shows its next step"
                    );
                    report.held.insert(id, Reason::plain(reason));
                    unsettled.extend(left(self, &sim, record));
                    continue;
                }
                let (receipt, targets) = match replay {
                    Ok(Replay::Discard) => {
                        record.discard_unsent(self)?;
                        report.discarded.push(id);
                        continue;
                    }
                    // What that change is for is not worked out here, and the
                    // next drain does it for every record. One that needs no
                    // call does not wait.
                    Ok(Replay::LinkedPatch(_) | Replay::Apply { receipt: None, .. })
                        if overtaken.is_some() =>
                    {
                        let first = overtaken.as_deref().unwrap_or_default();
                        let reason = format!(
                            "the file of record {first} changed while its call ran, so nothing else was sent. Run google drain --dry-run, which shows the next step of record {id}"
                        );
                        report.held.insert(id, Reason::plain(reason));
                        continue;
                    }
                    // A note, a retry time or another record can change after
                    // the view, so the names alone do not rule out a call.
                    Ok(Replay::LinkedPatch(_) | Replay::Apply { receipt: None, .. })
                        if settle_only =>
                    {
                        let reason =
                            record.with_live_recovery(self, &sim, Reason::plain(SETTLE_ONLY));
                        report.held.insert(id, reason);
                        continue;
                    }
                    Ok(Replay::LinkedPatch(owner)) => {
                        // No receipt exists yet. A due retry can resume on
                        // either side of the ledger save: confirmed link
                        // before adoption, ordinary owned PATCH afterwards.
                        record.data["taskPath"] = json!(owner);
                        record.data["nextRetryAt"] = json!(Utc::now().to_rfc3339());
                        record.data.as_object_mut().unwrap().remove("lastError");
                        record.save(self)?;
                        ledger.adopt_confirmed(self, &sim, &record.data, &owner)?;
                        (None, vec![owner])
                    }
                    Ok(Replay::Apply { receipt, targets }) => (receipt, targets),
                    Err(error) => {
                        report.held.insert(id, Reason::of(&error));
                        unsettled.extend(left(self, &sim, record));
                        continue;
                    }
                };
                let mut looked_at = None;
                let mut replaced = false;
                // The fake effect and receipt are committed together under the lock.
                let result = if receipt.is_some() {
                    receipt
                } else {
                    // Before the attempt is recorded: what fails here must not
                    // leave an unknown outcome behind.
                    if record.calendar() && sim.live() && !self.preview {
                        match self.last_look(&sim, record) {
                            Ok((now, files)) => {
                                ledger = now;
                                looked_at = Some(files);
                            }
                            Err(error) => {
                                report.held.insert(id, Reason::of(&error));
                                unsettled.extend(left(self, &sim, record));
                                continue;
                            }
                        }
                    }
                    let calendar = if record.calendar() {
                        match Ledger::destination(&sim, &record.data) {
                            Ok(id) => id.to_owned(),
                            Err(error) => {
                                report.held.insert(id, Reason::of(&error));
                                unsettled.extend(left(self, &sim, record));
                                continue;
                            }
                        }
                    } else {
                        String::new()
                    };
                    let before = record.data.to_string();
                    // A real client has no atomic receipt. Leave durable
                    // evidence of the attempt first, so a crash during the
                    // call is held as an unknown outcome, never resent.
                    if sim.live() {
                        let linked = match self.carries_task(&record.data) {
                            Ok(linked) => linked,
                            Err(error) => {
                                report.held.insert(id, Reason::of(&error));
                                continue;
                            }
                        };
                        // The hour can have ended during the readings above, so
                        // it is checked after all of them. Only the reason of a
                        // hold reads files again.
                        if !record.approved(&sim, &ledger)
                            && let Err(error) = record.check_send(self, &sim, &ledger, || Ok(()))
                        {
                            report.held.insert(id, Reason::of(&error));
                            unsettled.extend(left(self, &sim, record));
                            continue;
                        }
                        // One approval, one call, whatever comes of it. The file
                        // of the record can be replaced or unreadable after it.
                        if !self.preview
                            && let Some(at) = record.data[SEND_APPROVAL]["approvedAt"].as_str()
                        {
                            sim.use_approval(&id, at)?;
                        }
                        let fields = record.data.as_object_mut().unwrap();
                        fields.remove(SEND_APPROVAL);
                        fields.remove(NOTE_LINKED);
                        if linked {
                            fields.insert(NOTE_LINKED.into(), json!(true));
                        }
                        record.data["status"] = json!("syncing");
                        record.data["lastError"] = json!(format!(
                            "provider_outcome_unknown: gws call started and no result was recorded, so {}. Check the provider for this record before replay",
                            crate::provider::STRAY
                        ));
                        record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                        record.save(self)?;
                    }
                    let called = if self.preview {
                        #[cfg(test)]
                        clock::ASSUMED.set(true);
                        Ok(Called::Done(sim.assume(&record.data)))
                    } else {
                        sim.call(&record.data, &calendar)
                    };
                    // Another program can have written the file while the call
                    // ran. Nothing here has changed the record since its save.
                    let made = matches!(called, Ok(Called::Done(_)));
                    let left = if sim.live() && !self.preview {
                        let left = record.left(read_object(&record.path), &before, made);
                        record.write_back(self, left)
                    } else {
                        Left::Ours
                    };
                    replaced = left != Left::Ours;
                    if replaced {
                        overtaken = Some(id.clone());
                    }
                    let (known, refused) = match &called {
                        Ok(Called::Failed { error, .. }) => (
                            crate::provider::outcome(error),
                            crate::provider::refused(error),
                        ),
                        // Only a failed settlement holds the record now.
                        _ => (Some(SETTLEMENT_FAILED), false),
                    };
                    // What became of the file, for the report.
                    let file = match &left {
                        Left::Ours => String::new(),
                        Left::Lost(error) => format!(
                            ". The file of the record was removed while the call ran and could not be written back to {}: {error}. No view shows this record now. {GONE}",
                            record.path.display()
                        ),
                        // Written over below, see there.
                        Left::Other(_) if !refused && matches!(called, Ok(Called::Failed { .. })) => {
                            ". The file of the record changed while the call ran, and what was there was replaced by the record that was sent, with its failure. Find out whether the other change is still wanted".into()
                        }
                        _ => ". The file of the record changed while the call ran, so its new state was kept".into(),
                    };
                    if matches!(left, Left::Lost(_)) {
                        lost.insert(id.clone());
                    }
                    match known {
                        Some(known) => {
                            report.called.insert(id.clone(), format!("{known}{file}"));
                        }
                        None => not_started.push(id.clone()),
                    }
                    let result = match called {
                        Ok(Called::Done(id)) => Some(id),
                        Ok(Called::Failed { status, error }) => {
                            record.data["status"] = json!(status);
                            record.data["lastError"] = json!(error);
                            record.data.as_object_mut().unwrap().remove("nextRetryAt");
                            // Only recognized no-effect values count as failed.
                            // Anything else is held now, with its next step.
                            if error == FAILED || crate::provider::no_effect(&error) {
                                report.failed.push(id.clone());
                            } else {
                                // A newly unresolved insert blocks every later
                                // insert of its kind in this run, also one that
                                // was refused. The fixture says how to
                                // recover now: the next drain would, but may
                                // never run.
                                let next = (!sim.live())
                                    .then(|| self.next_step(&sim, &ledger, record))
                                    .flatten();
                                let reason = match next {
                                    Some(next) => next.map(|next| format!("{error}. {next}")),
                                    None => Reason::plain(error),
                                };
                                if record.new_insert()
                                    || record.unfinished_insert(self, &sim, &ledger)
                                {
                                    holds.block_kind(self, &sim, record, &reason);
                                }
                                report.held.insert(id.clone(), reason);
                            }
                            None
                        }
                        Err(error) => {
                            report.held.insert(id, Reason::of(&error));
                            continue;
                        }
                    };
                    let Some(result) = result else {
                        // Only the fixture has a failure to keep. A live
                        // record must not wait for an unchanged receipt file.
                        if !sim.live() {
                            sim.save()?;
                        }
                        record.data["attempts"] = json!(
                            record.data["attempts"]
                                .as_u64()
                                .unwrap_or(0)
                                .saturating_add(1)
                        );
                        record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                        // Another change in the file stays if this call had no
                        // effect. Without the evidence of one that may have had
                        // one, the change could be sent twice. atask never sends
                        // or writes a record of the desktop.
                        let error = record.data["lastError"].as_str().unwrap_or_default();
                        match left {
                            // The file was written back, or never changed.
                            Left::Ours => record.save_result(self)?,
                            left if refused || left == Left::Web => {
                                let reason = format!("{error}{file}");
                                if let Left::Other(data) = left {
                                    let path = record.path.clone();
                                    Record { path, data }.use_up(self)?;
                                }
                                report.failed.retain(|failed| *failed != id);
                                report.held.insert(id, Reason::plain(reason));
                            }
                            Left::Other(_) => record.save_result(self)?,
                            _ => {
                                // It may be one of the desktop.
                                record.save_apart()?;
                                lost.remove(&id);
                                let known = crate::provider::outcome(error).unwrap_or(error);
                                report.called.insert(id.clone(), format!(
                                    "{known}. The file of the record changed while the call ran, and it could not be read or written back. What is there was left as it is, and the attempt was saved beside it, so the next command is refused and names the section of docs/live-run.md to follow"
                                ));
                            }
                        }
                        continue;
                    };
                    let result = Some(result);
                    // call only stages the fake effect in memory. Promote before
                    // publishing it, leaving rejected preparations byte-identical.
                    if record.data["status"] == "prepared" {
                        record.data["status"] = json!("ready");
                        record.save(self)?;
                    }
                    if !self.preview {
                        // Only this error is left to name a record that is gone.
                        sim.save().with_context(|| {
                            format!("the call of record {id} was made, and its result is not settled{file}")
                        })?;
                    }
                    record.data["attempts"] = json!(
                        record.data["attempts"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_add(1)
                    );
                    result
                };
                if let Some(remote_id) = result {
                    let settled = if replaced {
                        Err(anyhow::anyhow!(
                            "the file of record {id} changed while the call ran, so it was not written and the change was not settled"
                        ))
                    } else if record.calendar() {
                        let called = looked_at.is_some();
                        if looked_at
                            .is_some_and(|files| self.call_files(record).ok() != Some(files))
                        {
                            let path = record.data["taskPath"].as_str().unwrap();
                            Err(naming!(
                                [path],
                                "the ledger or the note at {path:?} changed while the call ran, so neither was written"
                            )
                            .into())
                        } else {
                            // Other notes can have changed too, so the result
                            // passes the checks of a receipt that waited.
                            let checked = if called {
                                let receipt = Some(remote_id.clone());
                                self.check_apply(&sim, &ledger, record, receipt, true)
                            } else {
                                Ok(Replay::Apply {
                                    receipt: None,
                                    targets,
                                })
                            };
                            checked.and_then(|replay| {
                                let Replay::Apply { targets, .. } = replay else {
                                    bail!("record {} changed while the call ran", record.id());
                                };
                                let (_, dest) = sim.destination(None)?;
                                ledger.settle(self, &record.data, &remote_id, dest, &targets)
                            })
                        }
                    } else if record.data["op"] == "upsert" {
                        self.task_upsert(&sim, &record.data, Some(&remote_id), true)
                            .and_then(|edit| {
                                edit.map_or(Ok(()), |(path, old, new)| {
                                    self.write_note(
                                        path,
                                        &old,
                                        new,
                                        "task changed. Inspect the note, then run google drain --dry-run, which shows the next step",
                                    )
                                })
                            })
                    } else {
                        Ok(())
                    };
                    if let Err(error) = settled {
                        // The view made no call, so it has no receipt to finish.
                        let assumed = self.preview && report.called.contains_key(&id);
                        let reason = if assumed {
                            Reason::of(&error).map(|error| {
                                format!(
                                    "a drain would make this call but could not settle its result: {error}. Repair that before you name this record"
                                )
                            })
                        } else {
                            settlement_failed(record, &error)
                        };
                        if !receipts && record.unfinished_insert(self, &sim, &ledger) {
                            holds.block_kind(self, &sim, record, &reason);
                        }
                        report.held.insert(id, reason);
                        let receipt = left(self, &sim, record);
                        unsettled.extend(receipt.map(|u| Unsettled { assumed, ..u }));
                        continue;
                    }
                    record.data["googleTaskId"] = json!(remote_id);
                    record.data["status"] = json!("synced");
                    let obj = record.data.as_object_mut().unwrap();
                    obj.remove("lastError");
                    obj.remove("nextRetryAt");
                    obj.remove(NOTE_LINKED);
                    report.synced.push(id);
                } else {
                    record.data["status"] = json!("retryNeeded");
                    record.data["lastError"] = json!(FAILED);
                    record.data.as_object_mut().unwrap().remove("nextRetryAt");
                    report.failed.push(id);
                }
                record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                record.save_result(self)?;
            }
        }
        // A claim is looked for in the full text, which can name its note.
        let mut claimed = BTreeMap::new();
        for record in &records {
            if let Some(reason) = report.held.get(record.id())
                && let Some(claim) = holds.claims.instead(self, &sim, record, reason)
            {
                claimed.insert(record.id().to_owned(), claim);
            }
        }
        // An approval can also end without a call, after others were told to wait
        // for its record, which is the first blocker of its kind. The notes
        // are read before this, because that takes time.
        let ended: Vec<_> = [&holds.calendar_insert, &holds.task_insert]
            .into_iter()
            .flatten()
            .filter_map(|(id, _)| {
                let why = if not_started.contains(id) {
                    "the client could not be started, so nothing was sent and its approval is used up"
                } else {
                    let first = records.iter().find(|r| r.id() == id)?;
                    if first.data["status"] == "synced"
                        || report.called.contains_key(id)
                        || first.approved(&sim, &ledger)
                    {
                        return None;
                    }
                    "its approval no longer counts, so it was not sent"
                };
                Some((id, waits_for(id, Reason::plain(APPROVED)), why))
            })
            .collect();
        let outdated = sim.live() && !self.preview && !report.called.is_empty();
        for (id, reason) in &mut report.held {
            let claim = claimed.remove(id);
            if lost.contains(id) {
                // No view shows it, so this stays also beside a claim.
                let told = report.called.get(id).map_or(reason.as_str(), |known| known);
                let claim = claim.map_or(String::new(), |claim| format!(". {claim}"));
                *reason = Reason::plain(format!("{told}{claim}"));
            } else if let Some(claim) = claim {
                *reason = claim;
            } else if outdated {
                let after = after_a_call(id);
                *reason = Reason::plain(match report.called.get(id) {
                    Some(known) => format!("{known}. {after}"),
                    None => after,
                });
            } else if let Some((first, _, why)) = ended
                .iter()
                .find(|(_, waits, _)| reason.as_str().contains(waits.as_str()))
            {
                *reason = Reason::plain(format!(
                    "insert {first} came first, but {why}. Run google drain --dry-run, which shows the next step of record {id}"
                ));
            }
        }
        Ok(report)
    }
}

#[test]
fn discard_failure_names_the_recovery_command_for_each_status() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".maru")).unwrap();
    fs::write(dir.path().join("atask-fixture.json"), "{}").unwrap();
    let ws = Workspace::open_fixture(dir.path()).unwrap();
    let prepared = "cannot remove unsent prepared record pending. Check outbox permissions and run google drain --dry-run, which shows its next step";
    let superseded = "cannot remove superseded record pending. Check outbox permissions and run calendar sync --dry-run";
    for (status, op, message) in [
        ("prepared", "upsert", prepared),
        ("prepared", "calendarDelete", prepared),
        ("ready", "calendarDelete", superseded),
    ] {
        let record = Record {
            path: dir.path().join("missing.json"),
            data: json!({"id":"pending","status":status,"op":op}),
        };
        assert_eq!(record.discard_unsent(&ws).unwrap_err().to_string(), message);
    }
}

#[test]
fn another_key_order_is_another_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.json");
    let text = r#"{"id":"a","payload":{"title":"T","notes":"N"}}"#;
    let data = serde_json::from_str(text).unwrap();
    let record = Record { path, data };
    assert!(!record.unchanged());
    fs::write(&record.path, text.replace(',', ", ")).unwrap();
    assert!(record.unchanged());
    let swapped = r#"{"id":"a","payload":{"notes":"N","title":"T"}}"#;
    let value: Value = serde_json::from_str(swapped).unwrap();
    assert_eq!(value, record.data);
    fs::write(&record.path, swapped).unwrap();
    assert!(!record.unchanged());
}

// One reading decides it all. Nothing here can show the time between that
// reading and the write, in which another program can still change the file.
#[test]
fn one_reading_says_what_a_call_left() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".maru")).unwrap();
    fs::write(dir.path().join("atask-fixture.json"), "{}").unwrap();
    let ws = Workspace::open_fixture(dir.path()).unwrap();
    let path = dir.path().join("a.json");
    let old = json!({"id":"a","op":"complete","status":"ready","payload":{"title":"T"}});
    let with = |key: &str, value: Value| {
        let mut data = old.clone();
        data[key] = value;
        data
    };
    let record = Record {
        path: path.clone(),
        data: with("status", json!("syncing")),
    };
    let before = old.to_string();
    let (state, other) = (
        with("status", json!("retryNeeded")),
        with("payload", json!({"title":"Another"})),
    );
    let web = with("webActionId", json!("w"));
    let read = |data: &Value| Ok(Some(data.clone()));
    for made in [false, true] {
        let same = if made {
            Left::Stale
        } else {
            Left::Other(state.clone())
        };
        for (now, left) in [
            (read(&record.data), Left::Ours),
            (read(&old), Left::Stale),
            (read(&state), same),
            (read(&other), Left::Other(other.clone())),
            (read(&web), Left::Web),
            (Ok(None), Left::Gone),
            (Err(Unreadable), Left::Unclear),
        ] {
            assert_eq!(record.left(now, &before, made), left, "{made}");
        }
    }

    // Only a stale file is replaced, and one that is gone only if none is there.
    let ours = serde_json::to_string_pretty(&record.data).unwrap();
    for (left, there, after, text) in [
        (Left::Stale, Some("{}"), Left::Ours, Some(ours.as_str())),
        (Left::Gone, None, Left::Ours, Some(&ours)),
        (Left::Gone, Some("new"), Left::Unclear, Some("new")),
        (Left::Web, Some("new"), Left::Web, Some("new")),
        (Left::Unclear, Some("new"), Left::Unclear, Some("new")),
    ] {
        let _ = fs::remove_file(&path);
        if let Some(there) = there {
            fs::write(&path, there).unwrap();
        }
        assert_eq!(record.write_back(&ws, left), after);
        assert_eq!(fs::read_to_string(&path).ok().as_deref(), text);
    }
    // A folder that became a file holds no record either.
    fs::write(dir.path().join("outbox"), "").unwrap();
    let inside = Record {
        path: dir.path().join("outbox/a.json"),
        data: record.data.clone(),
    };
    let left = inside.left(read_object(&inside.path), &before, true);
    assert_eq!(left, Left::Gone);
    assert!(matches!(inside.write_back(&ws, left), Left::Lost(_)));
    fs::remove_dir_all(dir.path()).unwrap();
    assert!(matches!(record.write_back(&ws, Left::Gone), Left::Lost(_)));
    assert!(!dir.path().exists());
}

// The folder can be written but not opened, so only its sync fails.
#[cfg(unix)]
#[test]
fn an_attempt_that_is_there_is_not_called_unsaved() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("outbox");
    fs::create_dir(&folder).unwrap();
    let record = Record {
        path: folder.join("a.json"),
        data: json!({"id":"a"}),
    };
    let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o300);
    if fs::read_dir(&folder).is_ok() {
        return; // root opens every folder
    }
    let synced = record.save_apart().unwrap_err().to_string();
    // Now there is a file in the place. Its content is the same, but this write
    // did not save it.
    let taken = record.save_apart().unwrap_err().to_string();
    fs::write(&record.path, "{").unwrap();
    let there = record.save_apart().unwrap_err().to_string();
    // Nothing shows whether it is there, so nothing says that it is gone.
    mode(0o000);
    let hidden = record.save_apart().unwrap_err().to_string();
    mode(0o700);
    // Nor does anything if the folder above cannot be searched.
    let above = |mode| fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).unwrap();
    above(0o000);
    let closed = record.save_apart().unwrap_err().to_string();
    above(0o700);
    assert!(synced.contains("could not be synced"), "{synced}");
    assert!(taken.contains("a.json"), "{taken}");
    for (error, gone) in [
        (&taken, true),
        (&there, false),
        (&hidden, false),
        (&closed, false),
    ] {
        assert!(error.contains("cannot be saved"), "{error}");
        assert_eq!(error.contains(GONE), gone, "{error}");
        let stays = "Leave the file as it is and make no other call";
        assert_eq!(error.contains(stays), !gone, "{error}");
    }
    for error in [synced, taken, there, hidden, closed] {
        assert!(error.contains("record a may have been applied"), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn a_command_never_names_another_workspace() {
    use std::os::unix::ffi::OsStrExt;
    let root = Path::new("/tmp/it's here");
    assert_eq!(command(root), r"atask --workspace '/tmp/it'\''s here'");
    assert_eq!(command_note(root), "");
    let root = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
    let record = Record {
        path: root.join(".maru/today/outbox/a.json"),
        data: json!({"id":"a","op":"delete","status":"syncing"}),
    };
    let (confirm, note) = record.confirm_command();
    assert!(!confirm.contains(char::REPLACEMENT_CHARACTER), "{confirm}");
    assert!(confirm.contains("atask --workspace \"$WORKSPACE\" google confirm"));
    assert!(note.contains("set WORKSPACE to the path you gave"));
}

// Every path to these asks for the hold first. This is what stops a new one.
#[test]
fn a_web_record_is_never_written_or_removed() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".maru")).unwrap();
    fs::write(dir.path().join("atask-fixture.json"), "{}").unwrap();
    let ws = Workspace::open_fixture(dir.path()).unwrap();
    let path = dir.path().join("web.json");
    fs::write(&path, "original").unwrap();
    let mut record = Record {
        path: path.clone(),
        data: json!({"id":"web","op":"complete","status":"prepared","webActionId":"old"}),
    };
    for result in [record.save(&ws), record.discard_unsent(&ws)] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("google drain --dry-run"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }
    record.data["webActionId"] = json!("");
    record.save(&ws).unwrap();
    record.discard_unsent(&ws).unwrap();
    assert!(!path.exists());
}

// The hour can end during any reading, also the last one before the call. The
// clock jumps at each of them in turn.
#[cfg(unix)]
#[test]
fn no_call_starts_after_the_hour_however_late_the_hour_ends() {
    use std::{cell::Cell, os::unix::fs::PermissionsExt, rc::Rc};
    const EVENT: &str = "---\ntitle: A\ncalendarStart: '2026-07-21T10:00:00Z'\n";
    const NOTE: &str = "tasks/active/a.md";
    let linked = format!("{EVENT}calendarEventId: evt\n---\n");
    let planned = format!("{EVENT}---\n");
    let cancelled = linked.replacen("---\n", "---\nstatus: cancelled\n", 1);
    let task = "---\ntitle: A\nstatus: active\ngoogleTaskId: evt\n---\n";
    let update = json!({"id":"a","op":"calendarUpsert","taskPath":NOTE,"googleTaskId":"evt",
        "calendarId":"team@example.com","status":"ready","attempts":0,
        "calendar":{"summary":"A","startIso":"2026-07-21T19:00:00+09:00",
            "endIso":"2026-07-21T20:00:00+09:00","timeZone":"Asia/Seoul"}});
    let upsert = json!({"id":"a","op":"upsert","taskPath":NOTE,"googleTaskId":"evt",
        "status":"ready","attempts":0,"payload":{"title":"A","notes":"","due":null,"status":"needsAction"}});
    // Its approval says that an earlier call was not applied, which no longer
    // counts after the hour either.
    let uncertain = |mut record: Value| {
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!("provider_outcome_unknown: no answer");
        record
    };
    let new = "---\ntitle: A\nstatus: active\n---\n";
    let insert = |id: &str, path: &str| {
        let mut record = upsert.clone();
        record["id"] = json!(id);
        record["taskPath"] = json!(path);
        record["googleTaskId"] = json!("");
        record
    };
    // Another insert that waits for the first one, before or after it.
    for (note, record, other) in [
        (planned.as_str(), None, None),
        (cancelled.as_str(), None, None),
        (linked.as_str(), Some(update), None),
        (task, Some(upsert.clone()), None),
        (task, Some(uncertain(upsert.clone())), None),
        (new, Some(uncertain(insert("m", NOTE))), Some("a")),
        (new, Some(uncertain(insert("m", NOTE))), Some("z")),
    ] {
        let (mut held, mut sent) = (0, 0);
        for at in 1.. {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for name in [OUTBOX, "tasks/active", "calendar"] {
                fs::create_dir_all(root.join(name)).unwrap();
            }
            fs::write(root.join(".maru/atask.lock"), "").unwrap();
            let stub = root.join("gws");
            let script = "#!/bin/sh\necho call >> \"${0%/*}/sent\"\necho '{\"id\":\"evt\"}'\n";
            fs::write(&stub, script).unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            let config = json!({"task_management":{"provider":"gws","gws_binary":stub,
                "timezone":"Asia/Seoul","google":{"calendar":{"default_calendar":"team",
                    "calendars":{"team":{"id":"team@example.com"}}}}}});
            fs::write(root.join("workspace.config.yaml"), config.to_string()).unwrap();
            fs::write(root.join(NOTE), note).unwrap();
            if note == cancelled {
                let entry = json!({"calendarId":"team@example.com","relPath":NOTE,"payload":{}});
                let ledger = json!({"schema":1,"events":{"evt":entry}});
                let file = root.join(crate::calendar::LEDGER);
                fs::write(file, ledger.to_string()).unwrap();
            }
            let ws = Workspace::open_fixture(root).unwrap();
            if let Some(record) = &record {
                let id = record["id"].as_str().unwrap();
                let file = root.join(OUTBOX).join(format!("{id}.json"));
                fs::write(file, record.to_string()).unwrap();
                let intent = crate::simulation::intent(&ws.records().unwrap()[0].data);
                let not_applied = record["status"] == "authBlocked";
                ws.approve(id, &intent, not_applied, false).unwrap();
            } else {
                let plan = ws.calendar_sync(None, false, None).unwrap().fingerprint;
                ws.calendar_sync(None, true, Some(&plan)).unwrap();
            }
            let record = ws.records().unwrap().remove(0);
            let before = fs::read(&record.path).unwrap();
            let row = |view: &DrainView, id: &str| {
                let found = view.records.iter().find(|r| r.id == id).unwrap();
                (found.outcome, found.reason.clone().unwrap_or_default())
            };
            let mut names = vec![record.name()];
            if let Some(id) = other {
                let path = "tasks/active/b.md";
                fs::write(root.join(path), new).unwrap();
                let file = root.join(OUTBOX).join(format!("{id}.json"));
                fs::write(file, insert(id, path).to_string()).unwrap();
                // A claim on a note of no record, for which the end of a drain
                // reads the notes of a held record again.
                let claimed = "---\ntaskId: t9\ntitle: C\nstatus: active\n---\n";
                fs::write(root.join("tasks/active/c.md"), claimed).unwrap();
                fs::create_dir(root.join(".maru/task-execution")).unwrap();
                fs::write(root.join(".maru/task-execution/t9.json"), "{}").unwrap();
                let all = ws.records().unwrap();
                names.push(all.iter().find(|r| r.id() == id).unwrap().name());
            }
            // What a view says after the hour. Another insert names the first one,
            // with its reason, or the view when the approval ended after the
            // holds were made.
            clock::LATE.set(true);
            let after = ws.drain_view(&names, false).unwrap();
            clock::LATE.set(false);
            let first = record.id();
            let what = format!("{} at reading {at}", record.data["op"]);
            let (outcome, why) = row(&after, first);
            assert_eq!(outcome, "hold", "{what}");
            assert!(!why.contains("cannot be approved"), "{what}: {why}");
            let waits = format!("insert {first} remains unresolved. {why}");
            let ended = |id: &str| {
                format!(
                    "insert {first} came first, but its approval no longer counts, so it was not sent. Run google drain --dry-run, which shows the next step of record {id}"
                )
            };
            if let Some(id) = other {
                assert_eq!(row(&after, id), ("hold", waits.clone()), "{what}");
            }
            // The hour can end during the view too, before or after the call that
            // it takes as made. Gives back which of them, if the jump came.
            let view = |at: usize, settle_only: bool| {
                let before_call = Rc::new(Cell::new(None));
                let (jump, mut reads) = (before_call.clone(), 0);
                clock::ASSUMED.set(false);
                clock::ON_READ.set(Some(Box::new(move || {
                    reads += 1;
                    if reads == at {
                        clock::LATE.set(true);
                        jump.set(Some(!clock::ASSUMED.get()));
                    }
                })));
                let view = ws.drain_view(&names, settle_only).unwrap();
                clock::ON_READ.set(None);
                clock::LATE.set(false);
                (view, before_call.get())
            };
            let (during, before_call) = view(at, false);
            if before_call == Some(true) {
                assert_eq!(row(&during, first), ("hold", why.clone()), "{what}");
                if let Some(id) = other {
                    let (outcome, told) = row(&during, id);
                    let known = told == waits || told == ended(id);
                    assert!(outcome == "hold" && known, "{what}, {id}: {told}");
                }
            } else {
                assert_eq!(row(&during, first).0, "send", "{what}");
            }
            // Without a call the readings go on to the end of the report.
            if let Some(id) = other.filter(|_| at == 1) {
                for at in 1.. {
                    let (settled, jump) = view(at, true);
                    let (outcome, told) = row(&settled, id);
                    let what = format!("settle only, at reading {at}, {id}: {told}");
                    assert_eq!(outcome, "hold", "{what}");
                    if jump.is_none() {
                        assert!(told.contains(APPROVED), "{what}");
                        break;
                    }
                    assert!(told == waits || told == ended(id), "{what}");
                }
            }
            // Whether the approval was still there at the jump, if it came.
            let unused = Rc::new(Cell::new(None));
            let (jump, path, mut reads) = (unused.clone(), record.path.clone(), 0);
            clock::ON_READ.set(Some(Box::new(move || {
                reads += 1;
                if reads == at {
                    clock::LATE.set(true);
                    let now = fs::read_to_string(&path).unwrap();
                    jump.set(Some(now.contains(SEND_APPROVAL)));
                }
            })));
            let report = ws.drain(&names, false).unwrap();
            clock::ON_READ.set(None);
            clock::LATE.set(false);
            let called = root.join("sent").exists();
            match unused.get() {
                Some(true) => {
                    assert!(!called, "{what}: the call started after the hour");
                    // As the view says from then on.
                    assert_eq!(report.held[first].to_string(), why, "{what}");
                    if let Some(id) = other {
                        let told = report.held[id].to_string();
                        assert!(told == waits || told == ended(id), "{what}, {id}: {told}");
                    }
                    assert_eq!(fs::read(&record.path).unwrap(), before, "{what}");
                    held += 1;
                }
                late => {
                    assert!(
                        called && report.synced == [record.id()],
                        "{}",
                        json!(report)
                    );
                    sent += 1;
                    if late.is_none() {
                        break;
                    }
                }
            }
        }
        assert!(held > 5 && sent > 1, "{held} {sent}");
    }
}

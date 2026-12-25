//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{
    Status, Workspace,
    calendar::{Ledger, all_note_paths},
    provider::Called,
    simulation::Simulation,
    storage::atomic,
    text,
};
use anyhow::{Context, Result, bail, ensure};
use atask_frontmatter::Document;
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf};

const OUTBOX: &str = ".maru/today/outbox";
pub(crate) const FAILED: &str = "simulated failure. Run google retry with this id";
const RELEASED_DELETE: &str = "previous outcome not recorded. Check the fixture before replay";

// Missing and default list names may refer to the same list.
fn distinct_task_lists(a: Option<&str>, b: Option<&str>) -> bool {
    let explicit = |s: &&str| !s.is_empty() && *s != "@default";
    a.map(str::trim)
        .filter(explicit)
        .zip(b.map(str::trim).filter(explicit))
        .is_some_and(|(a, b)| a != b)
}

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

impl Record {
    pub fn id(&self) -> &str {
        self.data["id"].as_str().unwrap()
    }

    pub fn discard_unsent(&self) -> Result<()> {
        fs::remove_file(&self.path).with_context(|| {
            let id = self.id();
            if self.data["status"] == "prepared" {
                format!("cannot remove unsent prepared record {id}. Check outbox permissions and run google drain again")
            } else {
                format!("cannot remove superseded record {id}. Check outbox permissions and run calendar sync --dry-run")
            }
        })
    }

    fn save(&self) -> Result<()> {
        atomic(&self.path, &serde_json::to_vec_pretty(&self.data)?, false)
            .context("cannot save outbox status. Check permissions and inspect google status before retrying")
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

    fn uncertain(&self) -> bool {
        // Only known no-effect fixture failures can authorize another call.
        // This also fences new inserts on malformed or future outcome markers.
        let error = &self.data["lastError"];
        if error.is_null() {
            return false;
        }
        match error.as_str() {
            Some(
                FAILED | "simulated failure" | "simulated auth failure" | "previous attempt failed",
            ) => false,
            Some(e) if crate::provider::no_effect(e) => false,
            Some(RELEASED_DELETE) => self.data["op"] != "calendarDelete",
            _ => true,
        }
    }

    // The provider call may have been, or was, applied, but no receipt says
    // so. The recovery text and `google confirm` share this one test, so a
    // confirmation the text offers is never refused for its marker.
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

    // States `google retry` accepts. Recovery text names retry only for these.
    fn retryable(&self) -> bool {
        matches!(
            self.data["status"].as_str(),
            Some("retryNeeded" | "authBlocked" | "syncing")
        )
    }

    // A saved ID without a binding remains unfinished in every unsynced
    // state. Only an empty-ID insert needs evidence of an attempted call.
    fn unfinished_insert(&self, ws: &Workspace, sim: &Simulation, ledger: &Ledger) -> bool {
        let r = &self.data;
        if r["status"] == "synced" {
            return false;
        }
        if self.new_insert() {
            return r["status"] == "syncing"
                || self.uncertain()
                || sim.has_receipt(self.id())
                || (r["status"] == "prepared" && !self.preparation_conflicts(sim).is_empty());
        }
        ledger.unbound(r) || self.unlinked_task(ws)
    }

    fn missing_calendar_note(&self, ws: &Workspace) -> Option<String> {
        let path = self.data["taskPath"].as_str().unwrap();
        if self.data["op"] != "calendarUpsert" || ws.fixture_note(path).is_ok_and(|p| p.is_file()) {
            return None;
        }
        Some(format!(
            "{} calendar upsert {} has no accessible note at {path:?}. Put the note back at that path, run google drain, then move it again",
            self.data["status"].as_str().unwrap(),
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
        conflicts
    }

    // Only Q1 permits a live link to authorize a PATCH without a receipt.
    // A damaged receipt must go through the ordinary verification failure.
    pub(crate) fn link_retry(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        let r = &self.data;
        ledger.unbound(r)
            && r["status"] == "retryNeeded"
            && !sim.has_receipt(self.id())
            && (r["lastError"].is_null()
                || r["lastError"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("write_back_failed:")))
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

    // Recovery for an unknown live outcome. It never asks for a hand-written
    // receipt: an effect the person found applied is recorded through
    // `google confirm`, bound to the record's intent and every replay guard;
    // otherwise the next step is a fresh call. Every command in backticks runs
    // as printed.
    fn live_recovery(&self, ws: &Workspace, ledger: &Ledger) -> String {
        let id = self.id();
        let file = self.path.display();
        // .maru/today/outbox/<id>.json -> workspace root
        let root = self
            .path
            .ancestors()
            .nth(4)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".into());
        let r = &self.data;
        let unlinked = self.unlinked_task(ws);
        let ws = format!("atask --workspace {}", quoted(&root));
        let op = r["op"].as_str().unwrap_or_default();
        let calendar = op.starts_with("calendar");
        let place = if calendar {
            "the calendar named by calendarId"
        } else {
            "the task list named by googleTaskListId (@default when absent)"
        };
        let retry = if self.retryable() {
            format!("`{ws} google retry {id}`, then ")
        } else {
            String::new()
        };
        let release = format!("remove lastError from {file} and run {retry}`{ws} google drain`");
        let step = match (op, self.new_insert()) {
            _ if !self.new_insert() && ledger.unbound(r) => self.unbound_step(),
            // The desktop saves a new task's ID before it links the note, so
            // the call may have been the insert that created the item.
            _ if unlinked => format!(
                "Its saved googleTaskId is not linked on a live note, so retry cannot release it yet. Look in {place} for the item with that ID. If it exists and matches the record (its fields are in {file}), run `{ws} google confirm {id} --intent {intent} --remote-id {remote}`, then `{ws} google drain` to link it without another call. If it exists but does not match, first put its ID on {note} as googleTaskId. If neither it nor another item for this record exists, first empty googleTaskId in {file}. In both of these cases then {release}",
                intent = crate::simulation::intent(r),
                remote = quoted(r["googleTaskId"].as_str().unwrap_or_default()),
                note = r["taskPath"].as_str().unwrap_or("its note")
            ),
            (_, true) => format!(
                "Look in {place} for an item created for this record (its fields are in {file}). If one exists and matches the record, run `{ws} google confirm {id} --intent {intent} --remote-id <ID of that item>`, then `{ws} google drain` to link it without another call. If none exists, {release}. Replay inserts it once",
                intent = crate::simulation::intent(r)
            ),
            ("calendarDelete" | "delete", _) => format!(
                "Look in {place} for the item with this record's googleTaskId. If it still exists, {release}. If it is already gone, run `{ws} google confirm {id} --intent {intent} --remote-id {remote}`, then `{ws} google drain`",
                intent = crate::simulation::intent(r),
                remote = quoted(r["googleTaskId"].as_str().unwrap_or_default())
            ),
            _ => format!(
                "Replaying this record sends the same fields again to the item with its googleTaskId, so it is safe whether or not the first call was applied. To release it, {release}"
            ),
        };
        // A client that is still running could apply the call after the check.
        let first = if r["lastError"]
            .as_str()
            .is_some_and(|e| e.contains(crate::provider::STRAY))
        {
            "First make sure no gws or node process from that call is still running. "
        } else {
            ""
        };
        format!(
            "uncertain or interrupted record {id} has no matching receipt, so the gws call may or may not have changed {place}. {first}{step}"
        )
    }

    // A saved task ID that no live note carries. Replay is held until the
    // note is linked or the ID is cleared.
    fn unlinked_task(&self, ws: &Workspace) -> bool {
        self.data["op"] == "upsert"
            && !self.new_insert()
            && !ws.task_linked(self.data["googleTaskId"].as_str().unwrap())
    }

    fn unbound_step(&self) -> String {
        format!(
            "Its saved ID has no ledger binding, so retry cannot release it. Keep lastError in {}. Confirm the item with that ID belongs to {} and reconcile ownership as docs/outbox-recovery.md Q1 describes before any replay",
            self.path.display(),
            self.data["taskPath"].as_str().unwrap_or("its note")
        )
    }

    // Clearing the ID leaves an ordinary retryNeeded insert, so name the
    // retry step when drain alone would hold it again.
    fn link_retry_guidance(&self) -> String {
        let next = if self.due() {
            "google drain again".to_owned()
        } else {
            format!("google retry {}, then google drain", self.id())
        };
        let unowned = if self.data["lastError"].is_null() {
            format!(
                "Only clear the record's ID if the event does not belong to that note, because replay then creates a new event. After clearing it, run {next}"
            )
        } else {
            format!(
                "If the event does not belong to that note, verify the provider has no event created for this note. Then clear both the record's ID and the write_back_failed: marker (empty googleTaskId and remove lastError) and run {next}. Replay creates a new event"
            )
        };
        format!(
            "Confirm the event belongs to the note, then link it on exactly one live note with calendarEventId and run google drain again. {unowned}"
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
        if status == "prepared" {
            ensure!(
                !retry,
                "prepared record {id} cannot be retried. Check the original note and outbox, then run google drain instead"
            );
            let conflicts = self.preparation_conflicts(sim);
            ensure!(
                conflicts.is_empty(),
                "prepared record {id} has conflicting evidence ({}). Reconcile the original note with the outbox. Reset attempts to 0 and clear any error, retry time or receipt only after verifying the change was never sent. Then run google drain again",
                conflicts.join(", ")
            );
        }
        ensure!(
            status != "synced",
            "record {id} already synced. Inspect google status"
        );
        if let Some(result) = sim.receipt(r)? {
            ensure!(
                !retry,
                "record {id} already has a receipt. Run google drain to finish local settlement"
            );
            return Ok(Some(result));
        }
        let error = r["lastError"].as_str().unwrap_or_default();
        if self.link_retry(sim, ledger) {
            bail!(
                "saved event ID on {id} has no ledger entry or verified receipt. {}",
                self.link_retry_guidance()
            );
        }
        if self.uncertain() {
            if self.effect_unrecorded() {
                if sim.live() {
                    bail!("{}", self.live_recovery(ws, ledger));
                }
                bail!(
                    "uncertain or interrupted record {id} has no matching receipt. Reconcile the original fixture and restore its receipt before running google drain"
                );
            }
            // Provider output can contain private details. Point to the field
            // on the record instead of copying it into other inserts' holds.
            let next = if self.retryable() {
                format!("google retry {id}, then google drain")
            } else {
                "google drain".to_owned()
            };
            if !self.new_insert() && ledger.unbound(r) {
                bail!(
                    "record {id} has an unrecognized lastError and an uncertain outcome. Inspect it with google status. {}",
                    self.unbound_step()
                );
            }
            let link = if self.unlinked_task(ws) {
                "put its googleTaskId back on the note, "
            } else {
                ""
            };
            bail!(
                "record {id} has an unrecognized lastError and an uncertain outcome. Inspect it with google status. Verify nothing was sent for this record, then {link}clear lastError and run {next}. If you cannot verify that, keep the record held"
            );
        }
        ensure!(
            !ledger.unbound(r),
            "saved event ID on {id} has no matching receipt. Reconcile the event and restore its fixture receipt before running google drain"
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
                self.retryable(),
                "record {id} cannot be retried in state {status}. Check google status and reconcile its last error"
            );
        } else {
            ensure!(
                status == "ready" || self.due(),
                "record {id} is {status} and has no receipt. Verify no effect was committed, then run google retry {id} and google drain"
            );
        }
        Ok(None)
    }
}

/// POSIX single quoting for a value printed inside a command to paste.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Default, Serialize)]
pub struct DrainReport {
    synced: Vec<String>,
    discarded: Vec<String>,
    failed: Vec<String>,
    held: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct Holds {
    pub reasons: BTreeMap<String, String>,
    pub calendar_insert: Option<String>,
    task_insert: Option<String>,
}

impl Holds {
    fn block_kind(&mut self, record: &Record, reason: &str) {
        let blocker = if record.calendar() {
            &mut self.calendar_insert
        } else {
            &mut self.task_insert
        };
        blocker
            .get_or_insert_with(|| format!("insert {} remains unresolved. {reason}", record.id()));
    }

    fn reason(&self, record: &Record) -> Option<&str> {
        if let Some(reason) = self.reasons.get(record.id()) {
            return Some(reason);
        }
        if !record.new_insert() {
            return None;
        }
        if record.calendar() {
            self.calendar_insert.as_deref()
        } else {
            self.task_insert.as_deref()
        }
    }

    pub fn inspect(ws: &Workspace, sim: &Simulation, ledger: &Ledger, records: &[Record]) -> Self {
        let mut holds = Self::default();
        let mut inserts = BTreeMap::new();
        for record in records.iter().filter(|r| r.data["status"] != "synced") {
            let r = &record.data;
            let id = record.id();
            let path = r["taskPath"].as_str().unwrap();
            if record.link_retry(sim, ledger) {
                // The confirmed update itself may run. Keep other inserts
                // blocked until the binding is durable, in either ID order.
                let reason = match ws.preflight(sim, ledger, record) {
                    Ok(_) => format!("Run google drain again after the event on {id} is bound"),
                    Err(error) => {
                        let reason = format!("{error:#}");
                        holds.reasons.insert(id.into(), reason.clone());
                        reason
                    }
                };
                holds.block_kind(record, &reason);
                continue;
            }
            let mut missing = record.missing_calendar_note(ws);
            if missing.is_some() && r["status"] == "prepared" {
                // A missing path must not hide a contradictory preparation.
                match ws.preflight(sim, ledger, record) {
                    Ok(Replay::Discard) => continue,
                    Err(error) => missing = Some(format!("{error:#}")),
                    Ok(_) => {}
                }
            }
            if let Some(reason) = &missing {
                holds.reasons.insert(id.into(), reason.clone());
            }
            if record.unfinished_insert(ws, sim, ledger) {
                let saved_task = r["op"] == "upsert" && !record.new_insert();
                let reason = if let Some(reason) = missing {
                    reason
                } else if saved_task
                    && r["status"] == "syncing"
                    && !record.uncertain()
                    && !sim.has_receipt(id)
                {
                    format!(
                        "saved task ID {} has no live link or receipt. Restore the matching receipt and run google drain, or put the ID back on the note and run google retry {id}",
                        r["googleTaskId"]
                    )
                } else {
                    match record.check_replay(ws, sim, ledger, false) {
                        Err(error) => error.to_string(),
                        Ok(Some(_)) => format!(
                            "Check the receipt and note at {path:?}, then run google drain to finish binding"
                        ),
                        Ok(None) => format!(
                            "Check the saved task link at {path:?} and rerun google drain after binding"
                        ),
                    }
                };
                // Freeze the block for this pass regardless of ID order. The
                // saved task itself still follows its normal replay/retry rules.
                holds.block_kind(record, &reason);
                if !saved_task || r["status"] == "syncing" {
                    holds.reasons.insert(id.into(), reason);
                }
                continue;
            }
            // A missing calendar note also blocks never-sent calendar inserts.
            if let Some(reason) = missing
                && record.new_insert()
            {
                holds.block_kind(record, &reason);
            }
            if record.new_insert() {
                let file = ws.fixture_note(path);
                let identity = file
                    .ok()
                    .and_then(|p| p.canonicalize().ok())
                    .unwrap_or_else(|| ws.root.join(path));
                if let Some(first) = inserts.insert((record.calendar(), identity), id) {
                    let why = format!(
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
        }
        holds
    }
}

impl Workspace {
    pub(crate) fn records(&self) -> Result<Vec<Record>> {
        let dir = self.checked(OUTBOX)?;
        let mut records = vec![];
        if !dir.try_exists()? {
            return Ok(records);
        }
        for item in
            fs::read_dir(dir).context("cannot list outbox. Check .maru/today/outbox permissions")?
        {
            let entry =
                item.context("cannot read outbox directory entry. Check fixture permissions")?;
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            ensure!(
                entry.file_type()?.is_file(),
                "invalid outbox entry. Use only regular JSON files"
            );
            let data: Value = serde_json::from_slice(&fs::read(&path).with_context(|| {
                format!(
                    "cannot read outbox entry. Check permissions on {}",
                    path.display()
                )
            })?)
            .with_context(|| format!("repair malformed outbox record {}", path.display()))?;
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
                    Some(
                        "prepared" | "ready" | "syncing" | "synced" | "authBlocked" | "retryNeeded"
                    )
                ) && data["taskPath"].is_string()
                    && data["googleTaskId"].is_string(),
                "unsupported outbox record {id}. Check its operation, status, taskPath and googleTaskId"
            );
            records.push(Record { path, data });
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
        let _sim = Simulation::open(self, false)?;
        Ok(self
            .records()?
            .into_iter()
            .map(|r| {
                let file = r.path.display().to_string();
                let v = r.data;
                // The destination and record file are what a held live
                // record's recovery tells the operator to inspect.
                json!({
                    "id": v["id"], "op": v["op"], "status": v["status"],
                    "googleTaskId": v["googleTaskId"], "attempts": v["attempts"],
                    "lastError": v["lastError"], "nextRetryAt": v["nextRetryAt"],
                    "calendarId": v["calendarId"], "googleTaskListId": v["googleTaskListId"],
                    "taskPath": v["taskPath"], "recordFile": file,
                    "intent": crate::simulation::intent(&v)
                })
            })
            .collect())
    }

    fn task_note(&self, path: &str) -> Result<Document> {
        let raw = fs::read_to_string(self.fixture_note(path)?).with_context(|| {
            format!("cannot verify task links. Restore read access and UTF-8 encoding at {path:?}")
        })?;
        let doc = Document::parse(&raw)
            .with_context(|| format!("repair YAML frontmatter in {path:?} before replay"))?;
        ensure!(
            doc.field("<<").is_none(),
            "cannot verify task links in {path:?}. Expand the YAML merge before replay"
        );
        for key in ["googleTaskId", "googleTaskListId"] {
            ensure!(
                doc.field(key).is_none_or(|v| v.is_string() || v.is_null()),
                "invalid {key} in {path:?}. Restore a single ID or remove the field, then rerun google drain"
            );
        }
        Ok(doc)
    }

    fn task_linked(&self, id: &str) -> bool {
        // Only a readable note with valid links proves an insert has settled.
        all_note_paths(self).is_ok_and(|paths| {
            paths.iter().any(|path| {
                self.task_note(path)
                    .is_ok_and(|doc| text(&doc, "googleTaskId").as_deref() == Some(id))
            })
        })
    }

    fn check_other_task_links(
        &self,
        path: &str,
        id: &str,
        recorded: Option<&str>,
        current: Option<&str>,
    ) -> Result<()> {
        for other in all_note_paths(self)? {
            if other == path {
                continue;
            }
            let doc = self.task_note(&other)?;
            if text(&doc, "googleTaskId").as_deref() != Some(id) {
                continue;
            }
            // Check the recorded list and any newer list the note will keep.
            let other_list = text(&doc, "googleTaskListId");
            ensure!(
                distinct_task_lists(recorded, other_list.as_deref())
                    && current
                        .is_none_or(|list| distinct_task_lists(Some(list), other_list.as_deref())),
                "task {id} is linked at {other:?}. Reconcile that link or restore the original note at {path:?} before replay"
            );
        }
        Ok(())
    }

    fn task_upsert(&self, data: &Value, result: Option<&str>, bind: bool) -> Result<()> {
        let path = data["taskPath"].as_str().unwrap();
        let mut doc = self.task_note(path)?;
        self.ensure_unclaimed(&doc)?;
        let expected = result.unwrap_or_else(|| data["googleTaskId"].as_str().unwrap());
        let current = text(&doc, "googleTaskId");
        ensure!(
            current.as_deref().is_none_or(|id| id == expected),
            "task relinked. Reconcile the existing googleTaskId with the outbox before retrying"
        );
        // Preflight both receipt settlement and direct updates. A fresh insert
        // acquires its ID only after the call and has no prior link to check.
        let current_list = text(&doc, "googleTaskListId");
        if !bind && current.is_none() && !expected.is_empty() {
            self.check_other_task_links(
                path,
                expected,
                data["googleTaskListId"].as_str(),
                current_list.as_deref(),
            )?;
        }
        if bind {
            let file = self.checked(path)?;
            let raw = doc.raw().to_owned();
            // The note may have acquired a newer list since the record was queued.
            if current.is_none() {
                doc.patch("googleTaskId", Some(expected))?;
            }
            if current_list.is_none()
                && let Some(list) = data["googleTaskListId"].as_str()
            {
                doc.patch("googleTaskListId", Some(list))?;
            }
            if raw != doc.raw() {
                ensure!(
                    fs::read_to_string(&file)? == raw,
                    "task changed. Inspect the note before resuming google drain"
                );
                atomic(&file, doc.raw().as_bytes(), false)?;
            }
        }
        Ok(())
    }

    /// Record a live effect a person found applied after an unknown outcome.
    /// The record must be held as `provider_outcome_unknown:` without a
    /// receipt, and `expected_intent` must be the intent `google status`
    /// showed, so the confirmation binds to that exact record version. The
    /// receipt uses the existing schema and is saved only after every replay
    /// guard accepts it under the workspace lock; drain then settles it
    /// locally without another call.
    pub fn confirm_applied(&self, id: &str, expected_intent: &str, remote_id: &str) -> Result<()> {
        let mut sim = Simulation::open(self, true)?;
        ensure!(
            sim.live(),
            "google confirm applies only to provider gws. Reconcile the offline fixture and restore its receipt instead"
        );
        let ledger = Ledger::load(self)?;
        let record = self
            .records()?
            .into_iter()
            .find(|r| r.id() == id)
            .context("unknown outbox id. Run google status")?;
        let r = &record.data;
        ensure!(
            r["status"] != "synced" && !sim.has_receipt(id),
            "record {id} already has a receipt or is synced. Run google drain"
        );
        if !record.effect_unrecorded() {
            let next = match record.check_replay(self, &sim, &ledger, false) {
                Err(reason) => format!("{reason:#}"),
                Ok(_) => "Run google drain to send it".into(),
            };
            bail!(
                "record {id} is not held with an unrecorded provider outcome, so it cannot be confirmed. {next}"
            );
        }
        ensure!(
            crate::simulation::intent(r) == expected_intent,
            "record {id} changed since its intent was shown. Run google status again and check the provider before confirming"
        );
        ensure!(
            !remote_id.is_empty()
                && remote_id.trim() == remote_id
                && (record.new_insert() || r["googleTaskId"] == remote_id),
            "remote ID for {id} must be the non-empty ID of the item this record changed; a saved googleTaskId must match it exactly"
        );
        ensure!(
            record.new_insert() || !ledger.unbound(r),
            "saved ID on {id} has no ledger binding. Reconcile ownership as docs/outbox-recovery.md Q1 describes before confirming"
        );
        sim.stage_confirmed(r, remote_id)?;
        match self.preflight(&sim, &ledger, &record)? {
            Replay::Apply {
                receipt: Some(_), ..
            } => sim.save(),
            _ => bail!("record {id} cannot settle from a confirmation. Reconcile it by hand"),
        }
    }

    pub fn retry(&self, id: &str) -> Result<()> {
        let sim = Simulation::open(self, true)?;
        let records = self.records()?;
        let ledger = Ledger::load(self)?;
        let holds = Holds::inspect(self, &sim, &ledger, &records);
        let mut record = records
            .into_iter()
            .find(|r| r.id() == id)
            .context("unknown outbox id. Run google status")?;
        record.check_replay(self, &sim, &ledger, true)?;
        // An explicit retry can release an empty-ID interruption, but
        // cannot erase the evidence of a saved ID awaiting its binding.
        if record.new_insert() && record.data["status"] == "syncing" {
            if let Some(reason) = record.missing_calendar_note(self) {
                anyhow::bail!("{reason}");
            }
        } else if let Some(reason) = holds.reasons.get(id) {
            anyhow::bail!("{reason}");
        }
        if record.calendar() {
            ledger.authorize(&sim, &record.data, None)?;
        }
        let r = &mut record.data;
        // An imported interruption may have zero attempts. An explicit retry
        // must not turn it into a delete eligible for automatic removal.
        if r["op"] == "calendarDelete" && r["attempts"] == 0 && r["lastError"].is_null() {
            r["lastError"] = json!(RELEASED_DELETE);
        }
        r["status"] = json!("ready");
        r["updatedAt"] = json!(Utc::now().to_rfc3339());
        r.as_object_mut().unwrap().remove("nextRetryAt");
        record.save()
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
                "incomplete task scan for {path:?}. Please restore its parent folder or create it empty if the notes were removed"
            );
        }
        let mut found = None;
        let mut skipped = None;
        for path in all_note_paths(self)? {
            // Transitions require a positive match. A delete needs proof
            // of absence, so any unreadable note must hold that delete.
            let doc = match self.task_note(&path) {
                Err(error) if !deleting => {
                    skipped.get_or_insert(error);
                    continue;
                }
                result => result?,
            };
            if text(&doc, "googleTaskId").as_deref() != data["googleTaskId"].as_str() {
                continue;
            }
            let recorded = data["googleTaskListId"].as_str();
            if deleting {
                ensure!(
                    distinct_task_lists(recorded, text(&doc, "googleTaskListId").as_deref()),
                    "task is still linked at {path:?}. Reconcile the task and list links before deleting"
                );
            } else if text(&doc, "googleTaskListId").as_deref() == recorded {
                ensure!(
                    found.is_none(),
                    "ambiguous task. Reconcile duplicate Google task links before replay"
                );
                self.ensure_unclaimed(&doc)?;
                found = Some(Status::explicit(&doc).context(
                    "missing or invalid transition status. Check the current task before replay",
                )?);
            }
        }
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
                "missing prepared note directory for {path:?}. Restore the directory and check the original note"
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
                && (current.as_deref() == list || (op == "upsert" && current.is_none())),
            "prepared task links changed at {path:?}. Restore the original task and list links before replay"
        );
        if !id.is_empty() {
            self.check_other_task_links(path, id, list, current.as_deref())?;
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

    pub(crate) fn preflight(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
    ) -> Result<Replay> {
        let data = &record.data;
        let note = data["taskPath"].as_str().unwrap();
        if record.link_retry(sim, ledger) {
            self.fixture_note(note)?;
            let owner = ledger.confirmed_owner(self, sim, data).with_context(|| {
                format!(
                    "saved event ID on {} at {note:?} has no ledger entry or verified receipt. {}",
                    record.id(),
                    record.link_retry_guidance()
                )
            })?;
            ensure!(
                data["nextRetryAt"].is_null()
                    || data["nextRetryAt"]
                        .as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|t| t <= Utc::now()),
                "confirmed update is not due or has an invalid retry time. Check nextRetryAt and run google drain when due"
            );
            return Ok(Replay::LinkedPatch(owner));
        }
        let receipt = record.check_replay(self, sim, ledger, false)?;
        self.fixture_note(note)?;
        if record.calendar() {
            ledger.authorize(sim, data, receipt.as_deref())?;
        } else if data["op"] == "upsert" {
            ensure!(
                data["payload"]["title"].is_string(),
                "missing task upsert payload. Repair the outbox before replay"
            );
        }
        // The desktop sends a blank list ID as is. Never redirect it to the
        // default list: hold the record before any call instead.
        if !record.calendar() && receipt.is_none() {
            ensure!(
                data["googleTaskListId"].is_null()
                    || data["googleTaskListId"]
                        .as_str()
                        .is_some_and(|v| !v.is_empty() && v.trim() == v),
                "invalid {} task list. Restore the original list ID",
                data["status"].as_str().unwrap()
            );
        }
        if data["status"] == "prepared" && !self.prepared_landed(record)? {
            return Ok(Replay::Discard);
        }
        if record.calendar() {
            if receipt.is_none()
                && let Some(reason) = record.missing_calendar_note(self)
            {
                bail!("{reason}");
            }
            let targets = ledger.validate_note(self, sim, data, receipt.as_deref())?;
            return Ok(Replay::Apply { receipt, targets });
        }
        if data["op"] == "upsert" {
            self.task_upsert(data, receipt.as_deref(), false)?;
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

    pub fn drain(&self) -> Result<DrainReport> {
        self.drain_locked(Simulation::open(self, true)?)
    }

    /// Restrict MCP replay to the selected fixture. Check the same locked
    /// backend used for the entire drain, before changing any records.
    pub fn drain_fixture(&self) -> Result<DrainReport> {
        let sim = Simulation::open(self, true)?;
        ensure!(
            !sim.live(),
            "MCP drain requires an offline fixture. Use an isolated workspace with fake-gws"
        );
        self.drain_locked(sim)
    }

    fn drain_locked(&self, mut sim: Simulation) -> Result<DrainReport> {
        let mut ledger = Ledger::load(self)?;
        let mut records = self.records()?;
        let mut report = DrainReport::default();
        let mut holds = Holds::default();
        // Settle every receipt before reserving notes or considering new calls.
        // A failed settlement remains on disk with its receipt for the next run.
        for settle_only in [true, false] {
            if !settle_only {
                holds = Holds::inspect(self, &sim, &ledger, &records);
            }
            for record in &mut records {
                if record.data["status"] == "synced" || sim.has_receipt(record.id()) != settle_only
                {
                    continue;
                }
                let id = record.id().to_owned();
                if let Some(reason) = holds.reason(record) {
                    report.held.insert(id, reason.to_owned());
                    continue;
                }
                let replay = self.preflight(&sim, &ledger, record);
                // A signal during an earlier call or its saves ends the run
                // before this record changes in any way. Every outcome so far
                // is saved. Dropping `sim` then delivers the signal.
                if sim.interrupted() {
                    return Ok(report);
                }
                let (receipt, targets) = match replay {
                    Ok(Replay::Discard) => {
                        record.discard_unsent()?;
                        report.discarded.push(id);
                        continue;
                    }
                    Ok(Replay::LinkedPatch(owner)) => {
                        // No receipt exists yet. A due retry can resume on
                        // either side of the ledger save: confirmed link
                        // before adoption, ordinary owned PATCH afterwards.
                        record.data["taskPath"] = json!(owner);
                        record.data["nextRetryAt"] = json!(Utc::now().to_rfc3339());
                        record.data.as_object_mut().unwrap().remove("lastError");
                        record.save()?;
                        ledger.adopt_confirmed(self, &sim, &record.data, &owner)?;
                        (None, vec![owner])
                    }
                    Ok(Replay::Apply { receipt, targets }) => (receipt, targets),
                    Err(error) => {
                        report.held.insert(id, format!("{error:#}"));
                        continue;
                    }
                };
                // The fake effect and receipt are committed together under the lock.
                let result = if receipt.is_some() {
                    receipt
                } else {
                    // A real client has no atomic receipt. Leave durable
                    // evidence of the attempt first, so a crash during the
                    // call is held as an unknown outcome, never resent.
                    let unsent = record.data.clone();
                    if sim.live() {
                        sim.arm();
                        record.data["status"] = json!("syncing");
                        record.data["lastError"] = json!(
                            "provider_outcome_unknown: gws call started and no result was recorded. Check the provider for this record before replay"
                        );
                        record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                        record.save()?;
                    }
                    let result = match sim.call(&record.data) {
                        Ok(Called::Done(id)) => Some(id),
                        // Interrupted before the client started: take the
                        // marker back, since nothing was sent.
                        Ok(Called::NotSent) => {
                            record.data = unsent;
                            record.save()?;
                            return Ok(report);
                        }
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
                                // insert of its kind in this run, as it would
                                // on the next one.
                                if record.unfinished_insert(self, &sim, &ledger) {
                                    holds.block_kind(record, &error);
                                }
                                report.held.insert(id.clone(), error);
                            }
                            None
                        }
                        Err(error) => {
                            report.held.insert(id, format!("{error:#}"));
                            continue;
                        }
                    };
                    let Some(result) = result else {
                        sim.save()?;
                        record.data["attempts"] = json!(
                            record.data["attempts"]
                                .as_u64()
                                .unwrap_or(0)
                                .saturating_add(1)
                        );
                        record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                        record.save()?;
                        continue;
                    };
                    let result = Some(result);
                    // call only stages the fake effect in memory. Promote before
                    // publishing it, leaving rejected preparations byte-identical.
                    if record.data["status"] == "prepared" {
                        record.data["status"] = json!("ready");
                        record.save()?;
                    }
                    sim.save()?;
                    record.data["attempts"] = json!(
                        record.data["attempts"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_add(1)
                    );
                    result
                };
                if let Some(remote_id) = result {
                    let settled = if record.calendar() {
                        sim.destination(None).and_then(|(_, dest)| {
                            ledger.settle(self, &record.data, &remote_id, dest, &targets)
                        })
                    } else if record.data["op"] == "upsert" {
                        self.task_upsert(&record.data, Some(&remote_id), true)
                    } else {
                        Ok(())
                    };
                    if let Err(error) = settled {
                        let reason = format!(
                            "receipt saved but local settlement failed: {error:#}. Repair the fixture and run google drain to finish without another call"
                        );
                        if !settle_only && record.unfinished_insert(self, &sim, &ledger) {
                            holds.block_kind(record, &reason);
                        }
                        report.held.insert(id, reason);
                        continue;
                    }
                    record.data["googleTaskId"] = json!(remote_id);
                    record.data["status"] = json!("synced");
                    let obj = record.data.as_object_mut().unwrap();
                    obj.remove("lastError");
                    obj.remove("nextRetryAt");
                    report.synced.push(id);
                } else {
                    record.data["status"] = json!("retryNeeded");
                    record.data["lastError"] = json!(FAILED);
                    record.data.as_object_mut().unwrap().remove("nextRetryAt");
                    report.failed.push(id);
                }
                record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                record.save()?;
            }
        }
        Ok(report)
    }
}

#[test]
fn discard_failure_names_the_recovery_command_for_each_status() {
    let dir = tempfile::tempdir().unwrap();
    let prepared = "cannot remove unsent prepared record pending. Check outbox permissions and run google drain again";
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
        assert_eq!(record.discard_unsent().unwrap_err().to_string(), message);
    }
}

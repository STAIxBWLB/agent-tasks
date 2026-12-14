//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{
    Status, Workspace,
    calendar::{Ledger, all_note_paths},
    simulation::Simulation,
    storage::atomic,
    text,
};
use anyhow::{Context, Result, ensure};
use atask_frontmatter::Document;
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf};

const OUTBOX: &str = ".maru/today/outbox";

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
impl Record {
    pub fn id(&self) -> &str {
        self.data["id"].as_str().unwrap()
    }

    pub fn discard_unsent(&self) -> Result<()> {
        fs::remove_file(&self.path).with_context(|| format!(
            "cannot remove superseded record {}. Check outbox permissions and run calendar sync --dry-run", self.id()
        ))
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
        let error = self.data["lastError"].as_str().unwrap_or_default();
        [
            "provider_outcome_unknown:",
            "provider_succeeded_local_commit_failed:",
            "write_back_failed:",
        ]
        .iter()
        .any(|prefix| error.starts_with(prefix))
    }

    // A saved ID without a binding remains unfinished in every unsynced
    // state. Only an empty-ID insert needs evidence of an attempted call.
    fn unfinished_insert(&self, ws: &Workspace, sim: &Simulation, ledger: &Ledger) -> bool {
        let r = &self.data;
        if r["status"] == "synced" {
            return false;
        }
        if self.new_insert() {
            return r["status"] == "syncing" || self.uncertain() || sim.has_receipt(self.id());
        }
        ledger.unbound(r)
            || (r["op"] == "upsert" && !ws.task_linked(r["googleTaskId"].as_str().unwrap()))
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
        r["status"] == "ready"
            && r["attempts"] == 0
            && r["lastError"].is_null()
            && !sim.has_receipt(self.id())
    }

    // A verified receipt allows local settlement only. Explicit retry releases
    // an unmarked interruption after the operator has checked the fixture.
    pub fn check_replay(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        retry: bool,
    ) -> Result<Option<String>> {
        let r = &self.data;
        let id = self.id();
        let status = r["status"].as_str().unwrap();
        ensure!(
            status != "prepared",
            "prepared record {id} has no confirmed local change. Inspect the original note and reconcile the outbox before replay"
        );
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
        ensure!(
            !self.uncertain(),
            "uncertain or interrupted record {id} has no matching receipt. Reconcile the original fixture and restore its receipt before running google drain"
        );
        ensure!(
            !ledger.unbound(r),
            "saved event ID on {id} has no matching receipt. Reconcile the event and restore its fixture receipt before running google drain"
        );
        ensure!(
            status != "syncing" || error.is_empty(),
            "interrupted record {id} has an error and no receipt. Reconcile its fixture outcome before replay"
        );
        if retry {
            ensure!(
                matches!(status, "retryNeeded" | "authBlocked" | "syncing"),
                "record {id} cannot be retried in state {status}. Check google status and reconcile its last error"
            );
        } else {
            let due = status == "retryNeeded"
                && r["nextRetryAt"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|t| t <= Utc::now());
            ensure!(
                status == "ready" || due,
                "record {id} is {status} and has no receipt. Verify no effect was committed, then run google retry {id} and google drain"
            );
        }
        Ok(None)
    }
}

#[derive(Default, Serialize)]
pub struct DrainReport {
    synced: Vec<String>,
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
            let missing = record.missing_calendar_note(ws);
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
                    match record.check_replay(sim, ledger, false) {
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
                let v = r.data;
                json!({
                    "id": v["id"], "op": v["op"], "status": v["status"],
                    "googleTaskId": v["googleTaskId"], "attempts": v["attempts"],
                    "lastError": v["lastError"], "nextRetryAt": v["nextRetryAt"]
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

    pub fn retry(&self, id: &str) -> Result<()> {
        let sim = Simulation::open(self, true)?;
        let records = self.records()?;
        let ledger = Ledger::load(self)?;
        let holds = Holds::inspect(self, &sim, &ledger, &records);
        let mut record = records
            .into_iter()
            .find(|r| r.id() == id)
            .context("unknown outbox id. Run google status")?;
        record.check_replay(&sim, &ledger, true)?;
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
            r["lastError"] =
                json!("previous outcome not recorded. Check the fixture before replay");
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

    fn preflight(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
    ) -> Result<(Option<String>, Vec<String>)> {
        let data = &record.data;
        let note = data["taskPath"].as_str().unwrap();
        let receipt = record.check_replay(sim, ledger, false)?;
        self.fixture_note(note)?;
        if record.calendar() {
            ledger.authorize(sim, data, receipt.as_deref())?;
            if let Some(reason) = record.missing_calendar_note(self) {
                anyhow::bail!("{reason}");
            }
            let targets = ledger.validate_note(self, sim, data, receipt.as_deref())?;
            return Ok((receipt, targets));
        }
        if data["op"] == "upsert" {
            self.task_upsert(data, receipt.as_deref(), false)?;
            ensure!(
                data["payload"]["title"].is_string(),
                "missing task upsert payload. Repair the outbox before replay"
            );
        } else {
            ensure!(
                data["googleTaskId"] != "",
                "missing task id. Repair the outbox before replay"
            );
            if receipt.is_none() {
                self.validate_task(data)?;
            }
        }
        Ok((receipt, Vec::new()))
    }

    pub fn drain(&self) -> Result<DrainReport> {
        let mut sim = Simulation::open(self, true)?;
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
                let (receipt, targets) = match self.preflight(&sim, &ledger, record) {
                    Ok(preflight) => preflight,
                    Err(error) => {
                        report.held.insert(id, format!("{error:#}"));
                        continue;
                    }
                };
                // The fake effect and receipt are committed together under the lock.
                // Leave the original outbox bytes untouched until settlement succeeds
                // or the adapter reports a known retryable failure.
                let result = if receipt.is_some() {
                    receipt
                } else {
                    let result = match sim.call(&record.data) {
                        Ok(result) => result,
                        Err(error) => {
                            report.held.insert(id, format!("{error:#}"));
                            continue;
                        }
                    };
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
                    record.data["lastError"] =
                        json!("simulated failure. Run google retry with this id");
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

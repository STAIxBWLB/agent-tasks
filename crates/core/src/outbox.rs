//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{
    Status, Workspace,
    calendar::{Ledger, check_other_backrefs},
    simulation::Simulation,
    storage::atomic,
    text,
};
use anyhow::{Context, Result, ensure};
use atask_frontmatter::Document;
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

const OUTBOX: &str = ".maru/today/outbox";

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

    fn insert(&self, ledger: &Ledger) -> bool {
        ledger.unbound(&self.data)
            || (matches!(self.data["op"].as_str(), Some("calendarUpsert" | "upsert"))
                && self.data["googleTaskId"] == "")
    }

    pub fn never_sent(&self, sim: &Simulation, ledger: &Ledger) -> bool {
        let r = &self.data;
        !ledger.unbound(r)
            && r["status"] == "ready"
            && r["attempts"] == 0
            && r["lastError"].is_null()
            && !sim.has_receipt(self.id())
    }

    fn ready(&self, ws: &Workspace) -> Result<bool> {
        let r = &self.data;
        if uncertain(r) {
            // A persisted insert ID can be settled locally, but authorize()
            // must prove the effect first. Never resend an uncertain call.
            return Ok(r["op"] == "calendarUpsert"
                && r["googleTaskId"] != ""
                && matches!(r["status"].as_str(), Some("syncing" | "ready")));
        }
        Ok(match r["status"].as_str() {
            Some("ready" | "syncing") => true,
            Some("retryNeeded") => r["nextRetryAt"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|t| t <= Utc::now()),
            Some("prepared") => {
                let note_path = r["taskPath"].as_str().unwrap();
                let path = ws.fixture_note(note_path)?;
                // Calendar deletion is owed independently of note existence.
                // Preflight still enforces the destination, ledger and live-note checks.
                if r["op"] == "calendarDelete" {
                    return Ok(true);
                }
                if r["op"] == "delete" {
                    let present = path.try_exists().with_context(|| {
                        format!("cannot verify task deletion. Check access to {note_path:?} before replay")
                    })?;
                    ensure!(
                        !present,
                        "prepared task deletion did not land. Reconcile the existing note at {note_path:?} before replay"
                    );
                    return Ok(true);
                }
                if !path.is_file() {
                    return Ok(false);
                }
                let note = Document::parse(
                    &fs::read_to_string(path)
                        .context("cannot read prepared task. Check the note before replay")?,
                )
                .with_context(|| {
                    format!("repair YAML frontmatter in {note_path:?} before replay")
                })?;
                let status = text(&note, "status");
                text(&note, "googleTaskId").as_deref() == r["googleTaskId"].as_str()
                    && match r["op"].as_str() {
                        Some("complete") => status.as_deref() == Some("done"),
                        Some("reopen") => status.as_deref() == Some("active"),
                        _ => false,
                    }
            }
            _ => false,
        })
    }
}

fn uncertain(r: &Value) -> bool {
    r["lastError"]
        .as_str()
        .is_some_and(|s| s.starts_with("provider_outcome_unknown:"))
}

#[derive(Default, Serialize)]
pub struct DrainReport {
    synced: Vec<String>,
    failed: Vec<String>,
    held: BTreeMap<String, String>,
}

// A receipt, attempted call or uncertain outcome can belong to a moved note.
// Until the original path is restored, a new insert could duplicate that event.
#[derive(Default)]
pub(crate) struct MissingUpserts {
    pub superseded: BTreeSet<String>,
    pub held: BTreeMap<String, String>,
}

impl MissingUpserts {
    pub fn inspect(ws: &Workspace, sim: &Simulation, ledger: &Ledger, records: &[Record]) -> Self {
        let mut missing = Self::default();
        for record in records {
            let r = &record.data;
            if r["op"] != "calendarUpsert" || r["status"] == "synced" {
                continue;
            }
            let path = r["taskPath"].as_str().unwrap();
            let file = ws.fixture_note(path);
            if file.as_ref().is_ok_and(|p| p.is_file()) {
                continue;
            }
            let id = record.id();
            if record.never_sent(sim, ledger) {
                if file.is_ok_and(|p| {
                    matches!(p.try_exists(), Ok(false)) && p.parent().is_some_and(|d| d.is_dir())
                }) && r["calendarId"]
                    .as_str()
                    .is_some_and(|v| sim.destination(Some(v)).is_ok())
                {
                    missing.superseded.insert(id.into());
                }
            } else if record.insert(ledger) {
                missing.held.insert(id.into(), format!(
                    "calendar insert {id} has no accessible note at {path:?}. Put the note back at that path, reconcile any uncertain outcome, run google drain, then move it"
                ));
            }
        }
        missing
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
        records.sort_by(|a, b| a.path.cmp(&b.path));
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

    // Reserve each note once per provider object kind, including failed or
    // interrupted inserts which can still be retried. A receipt does not
    // release the reservation until the note and record have been settled.
    pub(crate) fn check_inserts(&self, ledger: &Ledger, records: &[Record]) -> Result<()> {
        let mut inserts = BTreeMap::new();
        for r in records
            .iter()
            .filter(|r| r.insert(ledger) && r.data["status"] != "synced")
        {
            let path = r.data["taskPath"].as_str().unwrap();
            // Missing notes remain reserved by path. Their recovery is per record.
            let identity = self
                .fixture_note(path)
                .ok()
                .and_then(|p| p.canonicalize().ok())
                .unwrap_or_else(|| self.root.join(path));
            let id = r.data["id"].as_str().unwrap();
            if let Some(first) = inserts.insert((r.calendar(), identity), id) {
                anyhow::bail!(
                    "duplicate inserts {first} and {id} for {path:?}. Inspect google status and reconcile the duplicate records before retrying"
                )
            }
        }
        Ok(())
    }

    fn task_upsert(&self, data: &Value, result: Option<&str>, bind: bool) -> Result<()> {
        let file = self.checked(data["taskPath"].as_str().unwrap())?;
        let raw = fs::read_to_string(&file)
            .context("cannot read task upsert note. Restore the fixture note before replay")?;
        let mut doc = Document::parse(&raw).with_context(|| {
            format!(
                "repair YAML frontmatter in {} before replay",
                data["taskPath"]
            )
        })?;
        self.ensure_unclaimed(&doc)?;
        for key in ["googleTaskId", "googleTaskListId"] {
            ensure!(
                doc.field(key).is_none_or(|v| v.is_string() || v.is_null()),
                "invalid {key}. Restore a single ID before replay"
            );
        }
        let expected = result.unwrap_or_else(|| data["googleTaskId"].as_str().unwrap());
        let current = text(&doc, "googleTaskId");
        ensure!(
            current.as_deref().is_none_or(|id| id == expected),
            "task relinked. Reconcile the existing googleTaskId with the outbox before retrying"
        );
        if bind {
            // The note may have acquired a newer list since the record was queued.
            if current.is_none() {
                doc.patch("googleTaskId", Some(expected))?;
            }
            if text(&doc, "googleTaskListId").is_none()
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
        self.check_inserts(&ledger, &records)?;
        let mut record = records
            .into_iter()
            .find(|r| r.data["id"] == id)
            .context("unknown outbox id. Run google status")?;
        let local_only = record.calendar() && ledger.authorize(&sim, &record.data)?.is_some();
        ensure!(
            matches!(
                record.data["status"].as_str(),
                Some("retryNeeded" | "authBlocked")
            ) && (!uncertain(&record.data)
                || (local_only
                    && record.data["op"] == "calendarUpsert"
                    && record.data["googleTaskId"] != "")),
            "item is not safely retryable. Check google status and reconcile uncertain outcomes first"
        );
        // Preserve evidence of a prior attempt even for imported zero-count
        // failures. A retry must not become eligible for automatic removal.
        if record.calendar() && record.data["attempts"] == 0 && record.data["lastError"].is_null() {
            record.data["lastError"] =
                json!("previous outcome not recorded. Verify the fixture before replay");
        }
        let r = &mut record.data;
        r["status"] = json!("ready");
        r["updatedAt"] = json!(Utc::now().to_rfc3339());
        r.as_object_mut().unwrap().remove("nextRetryAt");
        record.save()
    }

    // A ready transition names the pre-move path. Completion and reopening
    // can move the note before drain, including to a conflict-free filename.
    fn validate_transition(&self, data: &Value) -> Result<()> {
        let path = data["taskPath"].as_str().unwrap();
        let linked = |doc: &Document| {
            text(doc, "googleTaskId").as_deref() == data["googleTaskId"].as_str()
                && text(doc, "googleTaskListId").as_deref() == data["googleTaskListId"].as_str()
        };
        let doc = if self.fixture_note(path)?.try_exists()? {
            self.load(path)?
        } else {
            let mut found = None;
            for task in self.list()? {
                let candidate = self.load(&task.path)?;
                if linked(&candidate) {
                    ensure!(
                        found.is_none(),
                        "ambiguous moved task. Reconcile duplicate Google task links before replay"
                    );
                    found = Some(candidate);
                }
            }
            found.context("moved task not found. Restore its task and list links before replay")?
        };
        ensure!(
            doc.field("<<").is_none() && linked(&doc),
            "task linkage changed. Check the current task and list IDs before replay"
        );
        let status = Status::explicit(&doc).context(
            "missing or invalid transition status. Check the current task before replay",
        )?;
        ensure!(
            (status == Status::Done) == (data["op"] == "complete"),
            "stale task transition. Reconcile the outbox with the current note status before replay"
        );
        Ok(())
    }

    fn preflight(
        &self,
        sim: &Simulation,
        ledger: &Ledger,
        record: &Record,
        missing: &MissingUpserts,
    ) -> Result<(Option<String>, Vec<String>)> {
        let data = &record.data;
        let note = data["taskPath"].as_str().unwrap();
        self.fixture_note(note)?;
        if record.calendar() {
            let receipt = ledger.authorize(sim, data)?;
            ensure!(
                !uncertain(data) || receipt.is_some(),
                "uncertain calendar outcome. Verify the original event before replay"
            );
            ensure!(
                !missing.superseded.contains(record.id()),
                "note missing at {note:?}. Run calendar sync --dry-run, then calendar sync --simulate to replace the unsent snapshot"
            );
            if record.insert(ledger)
                && receipt.is_none()
                && let Some(reason) = missing.held.values().next()
            {
                anyhow::bail!("new calendar insert held. {reason}");
            }
            let targets = ledger.validate_note(self, sim, data, receipt.as_deref())?;
            if ledger.unbound(data) {
                check_other_backrefs(self, note, data["googleTaskId"].as_str().unwrap())?;
            }
            return Ok((receipt, targets));
        }
        let receipt = sim.receipt(data)?;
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
            if receipt.is_none() && matches!(data["op"].as_str(), Some("complete" | "reopen")) {
                self.validate_transition(data)?;
            }
        }
        Ok((receipt, Vec::new()))
    }

    pub fn drain(&self) -> Result<DrainReport> {
        let mut sim = Simulation::open(self, true)?;
        let mut ledger = Ledger::load(self)?;
        let records = self.records()?;
        self.check_inserts(&ledger, &records)?;
        let missing = MissingUpserts::inspect(self, &sim, &ledger, &records);
        let mut report = DrainReport {
            held: missing.held.clone(),
            ..Default::default()
        };
        for mut record in records {
            let id = record.id().to_owned();
            if report.held.contains_key(&id) {
                continue;
            }
            // Check just before each effect. Earlier records can change the
            // ledger or the note, and a local conflict must leave this ID intact.
            let (receipt, targets) = match record.ready(self).and_then(|ready| {
                ready
                    .then(|| self.preflight(&sim, &ledger, &record, &missing))
                    .transpose()
            }) {
                Ok(None) => continue,
                Ok(Some(preflight)) => preflight,
                Err(error) => {
                    report.held.insert(id, format!("{error:#}. Inspect google status and repair this fixture record before running google drain"));
                    continue;
                }
            };
            let result = if receipt.is_some() {
                receipt
            } else {
                record.data["status"] = json!("syncing");
                record.data["attempts"] = json!(
                    record.data["attempts"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(1)
                );
                record.data["updatedAt"] = json!(Utc::now().to_rfc3339());
                record.save()?;
                sim.call(&record.data)?
            };
            if let Some(remote_id) = result {
                if record.calendar() {
                    ledger.settle(self, &record.data, &remote_id, sim.destination(None)?.1, &targets)
                        .context("fake calendar call committed. Inspect the note and ledger, then resume google drain")?;
                }
                if record.data["op"] == "upsert" {
                    self.task_upsert(&record.data, Some(&remote_id), true)
                        .context(
                            "fake task call committed. Inspect the note and resume google drain",
                        )?;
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
        Ok(report)
    }
}

//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{
    Status, Workspace,
    calendar::{Ledger, all_note_paths, check_other_backrefs},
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
            ![
                "provider_outcome_unknown:",
                "provider_succeeded_local_commit_failed:",
                "write_back_failed:"
            ]
            .iter()
            .any(|prefix| error.starts_with(prefix)),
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
    pub missing_insert: Option<String>,
}

impl Holds {
    pub fn inspect(ws: &Workspace, ledger: &Ledger, records: &[Record]) -> Self {
        let mut holds = Self::default();
        let mut inserts = BTreeMap::new();
        for record in records.iter().filter(|r| r.data["status"] != "synced") {
            let r = &record.data;
            let id = record.id();
            let path = r["taskPath"].as_str().unwrap();
            let file = ws.fixture_note(path);
            if r["op"] == "calendarUpsert" && !file.as_ref().is_ok_and(|p| p.is_file()) {
                let reason = format!(
                    "{} calendar upsert {id} has no accessible note at {path:?}. Put the note back at that path, run google drain, then move it again",
                    r["status"].as_str().unwrap()
                );
                if record.insert(ledger) {
                    holds.missing_insert.get_or_insert_with(|| reason.clone());
                }
                holds.reasons.insert(id.into(), reason);
            }
            if record.insert(ledger) {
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
        ensure!(
            doc.field("<<").is_none(),
            "cannot verify task links in {}. Expand the YAML merge before replay",
            data["taskPath"]
        );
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
        let holds = Holds::inspect(self, &ledger, &records);
        let mut record = records
            .into_iter()
            .find(|r| r.id() == id)
            .context("unknown outbox id. Run google status")?;
        record.check_replay(&sim, &ledger, true)?;
        if let Some(reason) = holds.reasons.get(id) {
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
        for path in all_note_paths(self)? {
            let raw = fs::read_to_string(self.fixture_note(&path)?).with_context(|| {
                format!("cannot check task links. Restore read access to {path:?}")
            })?;
            // A transition needs a positive link match. A delete needs proof
            // of absence, so even one unreadable link must stop that delete.
            let doc = match Document::parse(&raw) {
                Ok(doc) if doc.field("<<").is_none() => doc,
                _ if !deleting => continue,
                _ => anyhow::bail!(
                    "cannot verify task links in {path:?}. Repair the YAML and expand any merge before deleting"
                ),
            };
            if text(&doc, "googleTaskId").as_deref() != data["googleTaskId"].as_str() {
                continue;
            }
            let recorded = data["googleTaskListId"].as_str();
            if deleting {
                // Missing and default list names may refer to the same list.
                let explicit = |s: &&str| !s.is_empty() && *s != "@default";
                let current = doc.field("googleTaskListId").and_then(|v| v.as_str());
                ensure!(
                    recorded
                        .map(str::trim)
                        .filter(explicit)
                        .zip(current.map(str::trim).filter(explicit))
                        .is_some_and(|(a, b)| a != b),
                    "task is still linked at {path:?}. Reconcile the task and list links before deleting"
                );
            } else if text(&doc, "googleTaskListId").as_deref() == recorded {
                ensure!(
                    found.is_none(),
                    "ambiguous task. Reconcile duplicate Google task links before replay"
                );
                found = Some(Status::explicit(&doc).context(
                    "missing or invalid transition status. Check the current task before replay",
                )?);
            }
        }
        if !deleting {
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
        holds: &Holds,
    ) -> Result<(Option<String>, Vec<String>)> {
        let data = &record.data;
        let note = data["taskPath"].as_str().unwrap();
        let receipt = record.check_replay(sim, ledger, false)?;
        self.fixture_note(note)?;
        if record.calendar() {
            ledger.authorize(sim, data, receipt.as_deref())?;
            if record.insert(ledger)
                && receipt.is_none()
                && let Some(reason) = &holds.missing_insert
            {
                anyhow::bail!("new calendar insert held. {reason}");
            }
            let targets = ledger.validate_note(self, sim, data, receipt.as_deref())?;
            if ledger.unbound(data) {
                check_other_backrefs(self, note, data["googleTaskId"].as_str().unwrap())?;
            }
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
        let records = self.records()?;
        let holds = Holds::inspect(self, &ledger, &records);
        let mut report = DrainReport::default();
        for mut record in records.into_iter().filter(|r| r.data["status"] != "synced") {
            let id = record.id().to_owned();
            if let Some(reason) = holds.reasons.get(&id) {
                report.held.insert(id, reason.clone());
                continue;
            }
            let (receipt, targets) = match self.preflight(&sim, &ledger, &record, &holds) {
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
                    report.held.insert(id, format!(
                        "receipt saved but local settlement failed: {error:#}. Repair the fixture and run google drain to finish without another call"));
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
        Ok(report)
    }
}

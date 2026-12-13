//! Offline replay of desktop outbox records. Keep unknown fields on disk.
use crate::{Workspace, calendar::Ledger, simulation::Simulation, storage::atomic, text};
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

    fn insert(&self) -> bool {
        matches!(self.data["op"].as_str(), Some("calendarUpsert" | "upsert"))
            && self.data["googleTaskId"] == ""
    }

    fn ready(&self, ws: &Workspace) -> Result<bool> {
        let r = &self.data;
        if uncertain(r) {
            return Ok(false);
        }
        Ok(match r["status"].as_str() {
            Some("ready" | "syncing") => true,
            Some("retryNeeded") => r["nextRetryAt"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|t| t <= Utc::now()),
            Some("prepared") => {
                let path = ws.checked(r["taskPath"].as_str().unwrap())?;
                if !path.is_file() {
                    return Ok(false);
                }
                let note = Document::parse(
                    &fs::read_to_string(path)
                        .context("cannot read prepared task. Check the note before replay")?,
                )?;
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
    fn check_inserts(&self, records: &[Record]) -> Result<()> {
        let mut inserts = BTreeMap::new();
        for r in records
            .iter()
            .filter(|r| r.insert() && r.data["status"] != "synced")
        {
            let path = r.data["taskPath"].as_str().unwrap();
            let file = self.fixture_note(path)?;
            let identity = file.canonicalize().with_context(|| {
                format!("missing insert note {path:?}. Restore it before replay")
            })?;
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
        let mut doc = Document::parse(&raw)?;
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
        self.check_inserts(&records)?;
        let mut record = records
            .into_iter()
            .find(|r| r.data["id"] == id)
            .context("unknown outbox id. Run google status")?;
        ensure!(
            matches!(
                record.data["status"].as_str(),
                Some("retryNeeded" | "authBlocked")
            ) && !uncertain(&record.data),
            "item is not safely retryable. Check google status and reconcile uncertain outcomes first"
        );
        if record.calendar() {
            Ledger::load(self)?.authorize(&sim, &record.data)?;
        }
        let r = &mut record.data;
        r["status"] = json!("ready");
        r["updatedAt"] = json!(Utc::now().to_rfc3339());
        r.as_object_mut().unwrap().remove("nextRetryAt");
        record.save()
    }

    pub fn drain(&self) -> Result<DrainReport> {
        let mut sim = Simulation::open(self, true)?;
        let mut ledger = Ledger::load(self)?;
        let mut due = Vec::new();
        // Preflight the whole batch before the first effect. Reject foreign
        // destinations even when a valid operation sorts ahead of them.
        let records = self.records()?;
        self.check_inserts(&records)?;
        for r in records {
            if !r.ready(self)? {
                continue;
            }
            let data = &r.data;
            let note = data["taskPath"].as_str().unwrap();
            self.fixture_note(note)?;
            let receipt = sim.receipt(data)?;
            if r.calendar() {
                ledger.authorize(&sim, data)?;
                ledger.validate_note(self, &sim, data, receipt.as_deref())?;
            } else if data["op"] == "upsert" {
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
            }
            due.push((r, receipt));
        }
        let mut report = DrainReport::default();
        for (mut record, receipt) in due {
            let id = record.data["id"].as_str().unwrap().to_string();
            let result = if receipt.is_some() {
                receipt
            } else {
                if record.calendar() {
                    ledger.authorize(&sim, &record.data)?;
                } else if record.data["op"] == "upsert" {
                    // A preceding record in this batch can have linked the note.
                    self.task_upsert(&record.data, None, false)?;
                }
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
                    ledger.settle(self, &record.data, &remote_id, sim.destination(None)?.1)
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

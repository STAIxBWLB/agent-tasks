//! Durable provider intent comes before the local edit. Promote it before
//! moving the note, while desktop recovery can still resolve its old path.
use crate::{
    Clock, Status, Task, Workspace,
    outbox::check_destination,
    revision,
    storage::{Unsynced, atomic},
    text,
};
use anyhow::{Result, ensure};
use atask_frontmatter::Document;
use serde_json::{Value, json};
use std::{fs, io::Write, path::PathBuf};
use uuid::Uuid;

pub(crate) struct Pending {
    path: PathBuf,
    record: Value,
}

impl Pending {
    pub(crate) fn ready(mut self) -> Result<()> {
        self.record["status"] = json!("ready");
        atomic(&self.path, &serde_json::to_vec_pretty(&self.record)?, false)
    }
}

impl Workspace {
    fn synced_complete(&self, id: &str) -> Result<bool> {
        let dir = self.checked(".maru/today/outbox")?;
        if !dir.try_exists()? {
            return Ok(false);
        }
        // Every record is checked before one counts, because they come in any
        // order.
        let mut found = false;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() || entry.path().extension().is_none_or(|e| e != "json")
            {
                continue;
            }
            let Ok(r) = serde_json::from_slice::<Value>(&fs::read(entry.path())?) else {
                continue;
            };
            check_destination(&r, &entry.path())?;
            if r["op"] == "complete"
                && r["status"] == "synced"
                && r["googleTaskId"] == id
                && ["id", "taskPath", "createdAt", "updatedAt"]
                    .iter()
                    .all(|key| r[key].is_string())
            {
                found = true;
            }
        }
        Ok(found)
    }

    pub(crate) fn prepare(
        &self,
        before: &Task,
        doc: &Document,
        status: Status,
        clock: &Clock,
    ) -> Result<Option<Pending>> {
        // Same ID rule as google drain. Missing or empty means no link and
        // stays silent. A list or map is a link nobody can read: like the
        // desktop, keep the local change, but say why nothing was queued.
        let Some(google) = text(doc, "googleTaskId") else {
            if doc
                .field("googleTaskId")
                .is_some_and(|v| v.is_sequence() || v.is_mapping())
            {
                eprintln!(
                    "warning: googleTaskId is not a single ID, so no Google sync was queued \
                     for this change. Restore a single ID or remove the field."
                );
            }
            return Ok(None);
        };
        let op = if status == Status::Done {
            "complete"
        } else if self.synced_complete(&google)? {
            "reopen"
        } else {
            return Ok(None);
        };
        let now = clock.now.to_rfc3339();
        let stamp: String = now.chars().filter(char::is_ascii_alphanumeric).collect();
        let id = format!("{stamp}-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let path = self.checked(format!(".maru/today/outbox/{id}.json"))?;
        let mut record = json!({"id":id,"op":op,"taskPath":before.path,"googleTaskId":google});
        if let Some(list) = text(doc, "googleTaskListId") {
            record["googleTaskListId"] = json!(list);
        }
        record["status"] = json!("prepared");
        record["attempts"] = json!(0);
        record["createdAt"] = json!(now);
        record["updatedAt"] = json!(now);
        atomic(&path, &serde_json::to_vec_pretty(&record)?, true)?;
        Ok(Some(Pending { path, record }))
    }

    // Like the desktop, both projections are best effort once the local
    // mutation and any owed provider operation have committed.
    pub(crate) fn reflect(&self, before: &Task, after: &Task, status: Status, clock: &Clock) {
        if let Err(e) = self.event(before, after, status, clock) {
            eprintln!(
                "warning: task saved, event unavailable: {e}. \
                 Run atask show with the returned path in the same workspace. \
                 Check the logical day and write access to .maru/today/events/."
            );
        }
        if let Err(e) = self.snapshot(&before.task_id, status, clock) {
            let (what, next) = if e.is::<Unsynced>() {
                let what = format!(
                    "Today snapshot saved, but it can be lost if the computer stops now: {e:#}"
                );
                (what, "Check the permissions of .maru/today.")
            } else {
                let what = format!("Today snapshot unchanged: {e}");
                (what, "Verify the logical day and refresh Today.")
            };
            eprintln!(
                "warning: task saved, {what}. \
                 Run atask show with the returned path in the same workspace. {next}"
            );
        }
    }

    fn event(&self, before: &Task, after: &Task, status: Status, clock: &Clock) -> Result<()> {
        let month = clock.day.format("%Y-%m");
        let file = self.checked(format!(".maru/today/events/{month}.jsonl"))?;
        let mut payload = json!({"taskPath":after.path,"bucket":status.bucket()});
        let kind = if status == Status::Done {
            payload["displayTitle"] = json!(before.title);
            "task_completed"
        } else {
            "task_reopened"
        };
        let event = json!({"ts":clock.now.to_rfc3339(),"day":clock.day.to_string(),"kind":kind,"taskId":before.task_id,"payload":payload});
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        fs::create_dir_all(file.parent().unwrap())?;
        let mut stream = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)?;
        stream.write_all(&line)?;
        stream.sync_data()?;
        Ok(())
    }

    fn snapshot(&self, id: &str, status: Status, clock: &Clock) -> Result<()> {
        let file = self.checked(format!(".maru/today/{}.json", clock.day))?;
        if !file.try_exists()? {
            return Ok(());
        }
        let raw = fs::read(&file)?;
        let mut state: Value = serde_json::from_slice(&raw)?;
        ensure!(
            state["logicalDay"] == clock.day.to_string(),
            "wrong logical day"
        );
        let Some(items) = state["yesterday"].as_array_mut() else {
            return Ok(());
        };
        let mut touched = false;
        for item in items.iter_mut().filter(|item| item["taskId"] == id) {
            item["status"] = json!(status.name());
            touched = true;
        }
        if !touched {
            return Ok(());
        }
        // Desktop snapshots are emitted in struct field order. Preserve it,
        // including nested objects, while hashing with the revision blank.
        state["generatedAt"] = json!(clock.now.to_rfc3339());
        state["revision"] = json!("");
        state["revision"] = json!(revision(&serde_json::to_vec_pretty(&state)?));
        ensure!(fs::read(&file)? == raw, "Today revision changed");
        atomic(&file, &serde_json::to_vec_pretty(&state)?, false)
    }
}

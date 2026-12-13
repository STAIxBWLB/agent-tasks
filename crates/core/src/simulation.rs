//! A fixture is the complete provider. No executable, credentials or network.
use crate::{Workspace, revision, storage::atomic};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::PathBuf,
};

#[derive(Deserialize)]
pub(crate) struct Config {
    pub task_management: Settings,
}
#[derive(Deserialize)]
pub(crate) struct Settings {
    pub timezone: Option<String>,
    pub gws_binary: Option<String>,
    pub google: Option<Google>,
}
#[derive(Deserialize)]
pub(crate) struct Google {
    pub calendar: Option<Calendars>,
}
#[derive(Deserialize)]
pub(crate) struct Calendars {
    pub default_calendar: Option<String>,
    #[serde(default)]
    pub calendars: BTreeMap<String, Calendar>,
    #[serde(default)]
    pub read_only: BTreeMap<String, Calendar>,
}
#[derive(Deserialize)]
pub(crate) struct Calendar {
    pub id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    schema: String,
    #[serde(default)]
    calls: Vec<Value>,
    #[serde(default)]
    receipts: BTreeMap<String, Value>,
    #[serde(default)]
    fail_once: Vec<String>,
    #[serde(default)]
    tasks: BTreeMap<String, Value>,
    #[serde(default)]
    events: BTreeMap<String, Value>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

pub(crate) struct Simulation {
    _lock: File,
    file: PathBuf,
    fixture: Fixture,
    pub settings: Settings,
}

impl Workspace {
    pub(crate) fn fixture_note(&self, note: &str) -> Result<PathBuf> {
        ensure!(
            (note.starts_with("tasks/") || note.starts_with("calendar/"))
                && note
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
                && !note.contains(['\\', ':'])
                && note.split('/').all(|s| !matches!(s, "" | "." | "..")),
            "invalid fixture note path {note:?}. Choose a Markdown file under tasks/ or calendar/"
        );
        self.checked(note)
    }
}

impl Simulation {
    pub fn open(ws: &Workspace, write: bool) -> Result<Self> {
        let file = ws.checked("atask-fixture.json")?;
        ensure!(
            file.is_file(),
            "offline simulation only. Select an isolated workspace with atask-fixture.json"
        );
        // Windows uses a lock file. A preview must never create it.
        #[cfg(not(unix))]
        ensure!(
            ws.checked(".maru/atask.lock")?.is_file(),
            "create an empty .maru/atask.lock in the isolated Windows fixture before use"
        );
        let lock = ws.lock()?;
        let fixture: Fixture = serde_json::from_slice(
            &fs::read(&file)
                .context("cannot read fake provider state. Check atask-fixture.json permissions")?,
        )
        .context("invalid fake provider state. Check atask-fixture.json")?;
        ensure!(
            fixture.schema == "atask.fake.v1",
            "unknown fixture schema. Use an isolated atask.fake.v1 fixture"
        );
        let config: Config =
            serde_yaml::from_slice(&fs::read(ws.checked("workspace.config.yaml")?).context(
                "cannot read configuration. Restore workspace.config.yaml in the fixture",
            )?)
            .context("check task_management in the fixture workspace.config.yaml")?;
        let settings = config.task_management;
        if write {
            ensure!(
                settings.gws_binary.as_deref() == Some("fake-gws"),
                "offline writes require task_management.gws_binary: fake-gws in the fixture"
            );
        }
        Ok(Self {
            _lock: lock,
            file,
            fixture,
            settings,
        })
    }

    pub fn bridge_input(&self) -> Result<&Value> {
        self.fixture
            .other
            .get("bridge")
            .context("missing bridge input. Supply complete fixture pages")
    }

    pub fn destination(&self, requested: Option<&str>) -> Result<(&str, &str)> {
        const MISSING: &str = "calendar_destination_unresolved: configure task_management.google.calendar.default_calendar in the fixture";
        let config = self
            .settings
            .google
            .as_ref()
            .and_then(|g| g.calendar.as_ref())
            .context(MISSING)?;
        let key = config
            .default_calendar
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .context(MISSING)?;
        let target = config.calendars.get(key).map(|v| v.id.as_str());
        for value in [Some(key), target, requested].into_iter().flatten() {
            ensure!(
                !config
                    .read_only
                    .iter()
                    .any(|(name, c)| name == value || c.id.trim() == value.trim()),
                "calendar_destination_read_only: choose a writable default in the fixture"
            );
        }
        let id = target
            .filter(|v| !v.is_empty() && *v == v.trim())
            .context(MISSING)?;
        ensure!(
            requested.is_none_or(|v| v == id || v == key),
            "calendar_destination_not_default: check the fixture destination and reconcile the outbox with the configured default"
        );
        Ok((key, id))
    }

    // Notes may use another writable key for the same calendar. Explicit
    // destination overrides still have to name the configured default.
    pub fn matches_calendar(&self, note: &str, dest: &str) -> bool {
        let Some(config) = self
            .settings
            .google
            .as_ref()
            .and_then(|g| g.calendar.as_ref())
        else {
            return false;
        };
        note == dest
            || (!config
                .read_only
                .iter()
                .any(|(key, c)| key == note || c.id.trim() == note)
                && config
                    .calendars
                    .get(note)
                    .is_some_and(|c| c.id.trim() == dest))
    }

    pub fn has_receipt(&self, id: &str) -> bool {
        self.fixture.receipts.contains_key(id)
    }

    fn save(&self) -> Result<()> {
        atomic(
            &self.file,
            &serde_json::to_vec_pretty(&self.fixture)?,
            false,
        )
        .context("cannot persist fake provider state. Check fixture permissions before retrying")
    }

    pub fn matches_event(&self, id: &str, payload: &Value) -> bool {
        self.fixture.events.get(id) == Some(payload)
    }

    // A receipt and its effect share one atomic file. A crash before the local
    // record is marked synced will resume settlement without another call.
    pub fn receipt(&self, record: &Value) -> Result<Option<String>> {
        let Some(r) = self.fixture.receipts.get(record["id"].as_str().unwrap()) else {
            return Ok(None);
        };
        let expected = result_id(record);
        if r["intent"] != intent(record) {
            // The desktop can persist the returned ID before binding the note.
            // Only that one field may differ from the original insert intent.
            let mut original = record.clone();
            original["googleTaskId"] = json!("");
            ensure!(
                record["op"] == "calendarUpsert"
                    && expected == result_id(&original)
                    && r["intent"] == intent(&original),
                "outbox ID reused with different input. Restore the original fixture record"
            );
        }
        ensure!(
            r["result"] == expected,
            "invalid receipt ID. Restore the matching fake provider state before replay"
        );
        Ok(Some(expected))
    }

    pub fn call(&mut self, record: &Value) -> Result<Option<String>> {
        let key = record["id"].as_str().unwrap();
        let op = record["op"].as_str().unwrap();
        let original = record["googleTaskId"].as_str().unwrap();
        let id = result_id(record);
        let f = &mut self.fixture;
        let failed = f.fail_once.iter().any(|s| s == key);
        f.calls.push(
            json!({"shim":self.settings.gws_binary,"record":key,"op":op,"id":id,"failed":failed}),
        );
        if failed {
            f.fail_once.retain(|s| s != key);
            self.save()?;
            return Ok(None);
        }
        let collection = if op.starts_with("calendar") {
            &mut f.events
        } else {
            &mut f.tasks
        };
        if original.is_empty() {
            ensure!(
                !collection.contains_key(&id),
                "fake insert ID collision. Check the fixture and receipt history"
            );
        }
        match op {
            "calendarDelete" | "delete" => {
                collection.remove(&id);
            }
            "calendarUpsert" => {
                collection.insert(id.clone(), record["calendar"].clone());
            }
            "upsert" => {
                collection.insert(id.clone(), record["payload"].clone());
            }
            "complete" | "reopen" => {
                let task = collection.entry(id.clone()).or_insert_with(|| json!({}));
                ensure!(
                    task.is_object(),
                    "invalid fake task. Repair the fixture before retrying"
                );
                task["status"] = json!(if op == "complete" {
                    "completed"
                } else {
                    "needsAction"
                });
            }
            _ => anyhow::bail!("unknown operation. Inspect the outbox before retrying"),
        }
        f.receipts
            .insert(key.into(), json!({"intent":intent(record),"result":id}));
        self.save()?;
        Ok(Some(id))
    }
}

fn result_id(record: &Value) -> String {
    match record["googleTaskId"].as_str().unwrap() {
        "" => format!(
            "fake-{}",
            revision(record["id"].as_str().unwrap().as_bytes())
        ),
        id => id.to_owned(),
    }
}

fn intent(record: &Value) -> String {
    let fields = [
        "id",
        "op",
        "taskPath",
        "googleTaskId",
        "googleTaskListId",
        "calendarId",
        "calendar",
        "payload",
    ];
    revision(&serde_json::to_vec(&fields.map(|key| &record[key])).unwrap())
}

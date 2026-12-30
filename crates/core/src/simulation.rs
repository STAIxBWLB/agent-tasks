//! A fixture is the complete provider. No executable, credentials or network.
//! The only other backend is the gws client in provider.rs, chosen solely by
//! an explicit `task_management.provider: gws`.
use crate::{
    Workspace,
    provider::{self, Called, Gws},
    revision,
    storage::atomic,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    hash::{BuildHasher, RandomState},
    path::PathBuf,
};

#[derive(Deserialize)]
pub(crate) struct Config {
    pub task_management: Settings,
}
#[derive(Clone, Deserialize)]
pub(crate) struct Settings {
    pub timezone: Option<String>,
    pub gws_binary: Option<String>,
    pub provider: Option<String>,
    pub gws_timeout_seconds: Option<u64>,
    pub google: Option<Google>,
}
#[derive(Clone, Deserialize)]
pub(crate) struct Google {
    pub calendar: Option<Calendars>,
}
#[derive(Clone, Deserialize)]
pub(crate) struct Calendars {
    pub default_calendar: Option<String>,
    #[serde(default)]
    pub calendars: BTreeMap<String, Calendar>,
    #[serde(default)]
    pub read_only: BTreeMap<String, Calendar>,
}
#[derive(Clone, Deserialize)]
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
    write: bool,
    backend: Backend,
    pub settings: Settings,
}

enum Backend {
    Fixture { file: PathBuf, fixture: Fixture },
    Gws(Gws),
}

// Reached only through a defect: a preview takes neither path.
const READ_ONLY: &str = "a preview cannot call the provider or save its state. Nothing was sent. Report this as a defect in atask";

impl Workspace {
    pub(crate) fn fixture_note(&self, note: &str) -> Result<PathBuf> {
        ensure!(
            (note.starts_with("tasks/") || note.starts_with("calendar/"))
                && note
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
                && !note.contains(['\\', ':'])
                && note.split('/').all(|s| !matches!(s, "" | "." | "..")),
            "invalid note path {note:?}. Choose a Markdown file under tasks/ or calendar/"
        );
        self.checked(note)
    }
}

/// The provider named in workspace.config.yaml, if any. A file that does not
/// parse yields none, so the fixture checks report it as before.
pub(crate) fn explicit_provider(ws: &Workspace) -> Result<Option<String>> {
    Ok(fs::read(ws.checked("workspace.config.yaml")?)
        .ok()
        .and_then(|raw| serde_yaml::from_slice::<Config>(&raw).ok())
        .and_then(|c| c.task_management.provider))
}

impl Simulation {
    pub fn open(ws: &Workspace, write: bool) -> Result<Self> {
        // Only an explicit provider key leaves the fixture path. Anything the
        // peek cannot read falls through to the fixture checks unchanged.
        if let Some(name) = explicit_provider(ws)? {
            ensure!(
                name == "gws",
                "unknown task_management.provider. Use gws, or remove the key for the offline fixture"
            );
            return Self::open_gws(ws, write);
        }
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
        let sim = Self {
            _lock: lock,
            write,
            backend: Backend::Fixture { file, fixture },
            settings,
        };
        if write {
            sim.check_adapter()?;
        }
        Ok(sim)
    }

    /// The fixture takes calls and writes only with its own adapter.
    pub fn check_adapter(&self) -> Result<()> {
        ensure!(
            self.live() || self.settings.gws_binary.as_deref() == Some("fake-gws"),
            "offline writes require task_management.gws_binary: fake-gws in the fixture"
        );
        Ok(())
    }

    fn open_gws(ws: &Workspace, write: bool) -> Result<Self> {
        #[cfg(not(unix))]
        ensure!(
            ws.checked(".maru/atask.lock")?.is_file(),
            "create an empty .maru/atask.lock in the workspace before using the gws provider"
        );
        let lock = ws.lock()?;
        let config: Config = serde_yaml::from_slice(
            &fs::read(ws.checked("workspace.config.yaml")?)
                .context("cannot read configuration. Restore workspace.config.yaml")?,
        )
        .context("check task_management in workspace.config.yaml")?;
        Self::with_gws(ws, lock, config.task_management, write)
    }

    fn with_gws(ws: &Workspace, lock: File, settings: Settings, write: bool) -> Result<Self> {
        let gws = Gws::open(
            settings.gws_binary.as_deref().unwrap_or_default(),
            settings.gws_timeout_seconds,
            ws.checked(provider::RECEIPTS)?,
        )?;
        Ok(Self {
            _lock: lock,
            write,
            backend: Backend::Gws(gws),
            settings,
        })
    }

    /// The real client under the same lock, with only the receipts on disk. A
    /// view holds more: one for every call that it takes as made.
    pub(crate) fn on_disk(&self, ws: &Workspace) -> Result<Self> {
        ensure!(self.live(), READ_ONLY);
        let lock = self
            ._lock
            .try_clone()
            .context("cannot keep the workspace lock")?;
        Self::with_gws(ws, lock, self.settings.clone(), false)
    }

    /// True when calls reach a real client and need a durable marker first.
    pub fn live(&self) -> bool {
        matches!(self.backend, Backend::Gws(_))
    }

    /// True when a call needs no approval. With the real client every record
    /// needs its own (`Record::check_send`). Only the tests lift this, for
    /// their stub client. The variable does nothing in a build without debug
    /// assertions, which every release build is.
    pub fn sends(&self) -> bool {
        !self.live()
            || (cfg!(debug_assertions) && std::env::var_os("ATASK_TEST_LIVE_SEND").is_some())
    }

    pub fn bridge_input(&self) -> Result<&Value> {
        let Backend::Fixture { fixture, .. } = &self.backend else {
            anyhow::bail!(
                "calendar bridge reads fixture pages only. Live bridge sources are out of scope; run it in an isolated fixture"
            );
        };
        fixture
            .other
            .get("bridge")
            .context("missing bridge input. Supply complete fixture pages")
    }

    pub fn destination(&self, requested: Option<&str>) -> Result<(&str, &str)> {
        const MISSING: &str = "calendar_destination_unresolved: configure task_management.google.calendar.default_calendar in workspace.config.yaml";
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
                "calendar_destination_read_only: choose a writable default_calendar in workspace.config.yaml"
            );
        }
        let id = target
            .filter(|v| !v.is_empty() && *v == v.trim())
            .context(MISSING)?;
        ensure!(
            requested.is_none_or(|v| v == id || v == key),
            "calendar_destination_not_default: this change names another calendar than default_calendar in workspace.config.yaml. Find out which of the two is right before you change either"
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

    /// Whether a note and a record name one calendar, by key or by ID. A note
    /// that names none is on the default. An event ID says nothing without its
    /// calendar, so compare both. This does not ask whether a drain could send
    /// there: `destination` does.
    ///
    /// The ID of one calendar may also be the key of another. The default comes
    /// first, as in `destination` and `matches_calendar`. Then a note names a
    /// key, unless a writable key is also a read-only ID, and a record the ID
    /// that atask saved in it.
    pub fn same_calendar(&self, note: Option<&str>, record: &str) -> bool {
        let default = (self.calendars()).and_then(|c| c.default_calendar.as_deref());
        note.or(default)
            .is_some_and(|note| self.calendar_id(note, false) == self.calendar_id(record, true))
    }

    /// A name that stands in a note for the calendar with this saved ID. The ID
    /// itself can be the key of another calendar.
    pub fn note_name<'a>(&'a self, saved: &'a str) -> Option<&'a str> {
        let config = self.calendars();
        let keys = config.map(|c| c.calendars.keys().chain(c.read_only.keys()));
        std::iter::once(saved)
            .chain(keys.into_iter().flatten().map(String::as_str))
            .find(|name| self.same_calendar(Some(name), saved))
    }

    fn calendars(&self) -> Option<&Calendars> {
        self.settings.google.as_ref()?.calendar.as_ref()
    }

    /// The calendar that a name stands for: one in a note, or one that atask
    /// saved in a record or the ledger. See `same_calendar`.
    pub fn calendar_id(&self, name: &str, saved: bool) -> String {
        let Some(config) = self.calendars() else {
            return name.trim().to_owned();
        };
        let key = config.default_calendar.as_deref();
        let default = key.map(|key| {
            (config.calendars.get(key))
                .map_or(key, |c| c.id.as_str())
                .trim()
        });
        if let Some(default) = default
            && (key == Some(name) || default == name.trim())
        {
            return default.to_owned();
        }
        let is_id = |c: &Calendar| c.id.trim() == name.trim();
        let read_only = config.read_only.values().any(is_id);
        let named = if saved && (read_only || config.calendars.values().any(is_id)) {
            None
        } else {
            let writable = config.calendars.get(name).filter(|_| !read_only);
            config.read_only.get(name).or(writable)
        };
        named.map_or(name, |c| c.id.as_str()).trim().to_owned()
    }

    pub fn has_receipt(&self, id: &str) -> bool {
        match &self.backend {
            Backend::Fixture { fixture, .. } => fixture.receipts.contains_key(id),
            Backend::Gws(gws) => gws.receipt(id).is_some(),
        }
    }

    pub fn save(&self) -> Result<()> {
        ensure!(self.write, READ_ONLY);
        match &self.backend {
            Backend::Fixture { file, fixture } => {
                atomic(file, &serde_json::to_vec_pretty(fixture)?, false).context(
                    "cannot persist fake provider state. Check fixture permissions before retrying",
                )
            }
            Backend::Gws(gws) => gws.save(),
        }
    }

    /// The item a stored receipt names, also one that does not match its record.
    /// Enough to reserve the item. Settling it takes `receipt`.
    pub(crate) fn receipt_result(&self, id: &str) -> Option<&str> {
        let receipt = match &self.backend {
            Backend::Fixture { fixture, .. } => fixture.receipts.get(id),
            Backend::Gws(gws) => gws.receipt(id),
        };
        receipt?["result"].as_str()
    }

    // A receipt and its effect share one atomic file. A crash before the local
    // record is marked synced will resume settlement without another call.
    pub fn receipt(&self, record: &Value) -> Result<Option<String>> {
        let key = record["id"].as_str().unwrap();
        let (r, expected) = match &self.backend {
            Backend::Fixture { fixture, .. } => match fixture.receipts.get(key) {
                Some(r) => (r, result_id(record)),
                None => return Ok(None),
            },
            // A real insert returns the provider's ID. A saved ID must match it.
            Backend::Gws(gws) => match gws.receipt(key) {
                Some(r) => (
                    r,
                    match record["googleTaskId"].as_str().unwrap() {
                        "" => r["result"].as_str().unwrap_or_default().to_owned(),
                        id => id.to_owned(),
                    },
                ),
                None => return Ok(None),
            },
        };
        if r["intent"] != intent(record) {
            // The desktop can persist the returned ID before binding the note.
            // Only that one field may differ from the original insert intent.
            let mut original = record.clone();
            original["googleTaskId"] = json!("");
            ensure!(
                matches!(record["op"].as_str(), Some("upsert" | "calendarUpsert"))
                    && r["intent"] == intent(&original),
                "outbox ID reused with different input. Restore the record's original values"
            );
        }
        ensure!(
            r["result"] == expected,
            "invalid receipt ID. Restore the record's original googleTaskId, or the receipt if that was changed"
        );
        Ok(Some(expected))
    }

    /// Stage, in memory only, a receipt for a live effect a person found
    /// applied. It uses the existing receipt schema; the caller validates it
    /// with `receipt` and every replay guard before saving.
    pub(crate) fn stage_confirmed(&mut self, record: &Value, result: &str) -> Result<()> {
        match &mut self.backend {
            Backend::Gws(gws) => {
                gws.stage(record["id"].as_str().unwrap(), intent(record), result);
                Ok(())
            }
            Backend::Fixture { .. } => anyhow::bail!(
                "google confirm applies only to provider gws. Reconcile the offline fixture and restore its receipt instead"
            ),
        }
    }

    /// Take a call as successful in a preview, with its receipt in memory only.
    /// A live insert gets its real ID only from the provider. Its stand-in is
    /// random, so no saved ID can be made to match it.
    pub fn assume(&mut self, record: &Value) -> String {
        let key = record["id"].as_str().unwrap();
        let result = match record["googleTaskId"].as_str().unwrap() {
            "" if self.live() => stand_in(key),
            _ => result_id(record),
        };
        match &mut self.backend {
            Backend::Fixture { fixture, .. } => {
                let receipt = json!({"intent":intent(record),"result":result});
                fixture.receipts.insert(key.into(), receipt);
            }
            Backend::Gws(gws) => gws.stage(key, intent(record), &result),
        }
        result
    }

    /// `calendar` is what `Ledger::destination` says for a calendar change,
    /// empty for a task. The intent stays that of the record as it is saved.
    pub fn call(&mut self, record: &Value, calendar: &str) -> Result<Called> {
        ensure!(self.write, READ_ONLY);
        let f = match &mut self.backend {
            Backend::Fixture { fixture, .. } => fixture,
            Backend::Gws(gws) => return Ok(gws.call(record, calendar, intent(record))),
        };
        let key = record["id"].as_str().unwrap();
        let op = record["op"].as_str().unwrap();
        let original = record["googleTaskId"].as_str().unwrap();
        let id = result_id(record);
        let failed = f.fail_once.iter().any(|s| s == key);
        let call =
            json!({"shim":self.settings.gws_binary,"record":key,"op":op,"id":id,"failed":failed});
        if failed {
            f.fail_once.retain(|s| s != key);
            f.calls.push(call);
            return Ok(Called::Failed {
                status: "retryNeeded",
                error: crate::outbox::FAILED.into(),
            });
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
        f.calls.push(call);
        f.receipts
            .insert(key.into(), json!({"intent":intent(record),"result":id}));
        Ok(Called::Done(id))
    }
}

/// An ID for an item that has none yet.
pub(crate) fn stand_in(key: &str) -> String {
    format!("pending-{:x}", RandomState::new().hash_one(key))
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

pub(crate) fn intent(record: &Value) -> String {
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

#[cfg(unix)]
#[test]
fn a_calendar_change_goes_to_the_calendar_that_the_checks_resolved() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".maru/today")).unwrap();
    fs::write(root.join(".maru/atask.lock"), "").unwrap();
    let (stub, sent) = (root.join("gws"), root.join("sent"));
    // Google answers a delete with no body.
    let script = "#!/bin/sh\nprintf '%s\\n' \"$5\" >> \"${0%/*}/sent\"\n[ \"$3\" = delete ] || echo '{\"id\":\"evt\"}'\n";
    fs::write(&stub, script).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let config = json!({"task_management":{"provider":"gws","gws_binary":stub,
        "google":{"calendar":{"default_calendar":"primary",
            "calendars":{"primary":{"id":"team@example.com"}}}}}});
    fs::write(root.join("workspace.config.yaml"), config.to_string()).unwrap();
    let ws = Workspace::open_fixture(root).unwrap();
    let mut sim = Simulation::open(&ws, true).unwrap();
    // Google reads `primary` as the main calendar of the account.
    for saved in ["primary", "team@example.com"] {
        for (op, event) in [
            ("calendarUpsert", ""),
            ("calendarUpsert", "evt"),
            ("calendarDelete", "evt"),
        ] {
            let record = json!({"id":format!("{op} {event} {saved}"),"op":op,
                "googleTaskId":event,"calendarId":saved,
                "calendar":{"summary":"A","startIso":"2026-07-21T10:00:00+09:00",
                    "endIso":"2026-07-21T11:00:00+09:00","timeZone":"Asia/Seoul"}});
            let calendar = crate::calendar::Ledger::destination(&sim, &record).unwrap();
            let calendar = calendar.to_owned();
            assert_eq!(sim.receipt(&record).unwrap(), None);
            fs::write(&sent, "").unwrap();
            let called = sim.call(&record, &calendar).unwrap();
            assert_eq!(called, Called::Done("evt".into()));
            let params: Value = serde_json::from_str(&fs::read_to_string(&sent).unwrap()).unwrap();
            assert_eq!(params["calendarId"], "team@example.com", "{op} {saved}");
            // The receipt belongs to the record as it was saved. `receipt` also
            // takes the one of an insert for a later record of its event.
            let Backend::Gws(gws) = &sim.backend else {
                unreachable!()
            };
            let staged = gws.receipt(record["id"].as_str().unwrap()).unwrap();
            assert_eq!(staged["intent"], intent(&record));
            assert_eq!(sim.receipt(&record).unwrap().as_deref(), Some("evt"));
        }
    }
    let other = json!({"id":"a","op":"calendarDelete","googleTaskId":"evt","calendarId":"other"});
    assert!(crate::calendar::Ledger::destination(&sim, &other).is_err());
}

//! Plan from a complete synthetic note scan. Only simulation enqueues work.
use crate::{
    Workspace,
    outbox::{
        Claims, Holds, Record, Replay, SEND_APPROVAL, Unsettled, VIEW_NEXT, settlement_failed,
    },
    reason::{Reason, naming},
    simulation::Simulation,
    storage::{NoteFile, atomic},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use atask_frontmatter::Document;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::Arc,
};
use walkdir::WalkDir;

pub(crate) const LEDGER: &str = ".maru/today/calendar-sync.json";

fn require_parent(ws: &Workspace, path: &str) -> Result<()> {
    let file = ws.checked(path)?;
    ensure!(
        file.parent().is_some_and(|p| p.is_dir()),
        naming!(
            [path],
            "incomplete calendar scan for {path:?}. Restore the missing folder or create it empty if its notes were intentionally removed"
        )
    );
    Ok(())
}

/// The second part has the files of entry paths that were looked up before. Only
/// the copies that `plan_sync` compares have any: every other check looks again.
#[derive(Clone, Default)]
pub(crate) struct Ledger(Value, Arc<BTreeMap<String, NoteFile>>);

// Path, current text and new text.
pub(crate) type NoteEdit = (String, String, String);
impl Ledger {
    pub fn load(ws: &Workspace) -> Result<Self> {
        Self::parse(ws, &Self::read(ws)?)
    }
    /// The file as it is on disk, if there is one.
    fn read(ws: &Workspace) -> Result<Option<Vec<u8>>> {
        match fs::read(ws.checked(LEDGER)?) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            read => (read.map(Some))
                .context("cannot read calendar ledger. Check calendar-sync.json permissions"),
        }
    }
    fn parse(ws: &Workspace, read: &Option<Vec<u8>>) -> Result<Self> {
        let data: Value = match read {
            Some(raw) => {
                serde_json::from_slice(raw).context("invalid calendar ledger. Restore schema 1")?
            }
            None => json!({"schema":1,"events":{}}),
        };
        ensure!(
            data["schema"] == 1 && data["events"].is_object(),
            "unsupported calendar ledger. Restore schema 1 and its events map"
        );
        for (id, entry) in data["events"].as_object().unwrap() {
            ensure!(
                !id.is_empty()
                    && entry["calendarId"].is_string()
                    && entry["relPath"].is_string()
                    && entry["payload"].is_object(),
                "invalid calendar ledger entry. Restore its destination, path and payload"
            );
            ws.fixture_note(entry["relPath"].as_str().unwrap())?;
        }
        Ok(Self(data, Arc::default()))
    }
    fn save(&self, ws: &Workspace) -> Result<()> {
        if ws.preview {
            return Ok(());
        }
        self.write(&ws.checked(LEDGER)?)
    }
    /// Save what a plan changes in the ledger, see `check_read`.
    fn publish(&self, ws: &Workspace, read: &Option<Vec<u8>>) -> Result<()> {
        let path = ws.checked(LEDGER)?;
        Self::check_read(ws, read)?;
        self.write(&path)
    }
    /// `read` is the file that the plan was made from. A program that does not
    /// take the workspace lock can have written it during the scan.
    fn check_read(ws: &Workspace, read: &Option<Vec<u8>>) -> Result<()> {
        ensure!(
            Self::read(ws)? == *read,
            "another program changed {LEDGER} while atask checked the plan, so nothing was queued and that change stays. Make sure that nothing else writes to the workspace, then review a new calendar sync --dry-run"
        );
        Ok(())
    }
    fn write(&self, path: &Path) -> Result<()> {
        atomic(
            path,
            &serde_json::to_vec_pretty(&self.0)?,
            !path.try_exists()?,
        )
        .context("ledger save failed. Inspect calendar-sync.json before replay")
    }
    fn bind(&mut self, id: &str, path: &str, dest: &str, payload: &Value) {
        let entry = &mut self.0["events"][id];
        entry["relPath"] = json!(path);
        entry["calendarId"] = json!(dest);
        entry["payload"] = payload.clone();
        entry["syncedAt"] = json!(Utc::now().to_rfc3339());
    }
    // A nonempty ID without a ledger binding may be an interrupted insert.
    // Reserve it conservatively, but require evidence before settling it.
    pub fn unbound(&self, r: &Value) -> bool {
        r["op"] == "calendarUpsert"
            && r["googleTaskId"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && !self.owns(id))
    }

    /// Whether the ledger has an entry for this event ID.
    pub fn owns(&self, id: &str) -> bool {
        self.0["events"].get(id).is_some()
    }

    /// The calendar on which the ledger has the event of this record.
    pub fn calendar_of(&self, r: &Value) -> Option<&Value> {
        let entry = self.0["events"].get(r["googleTaskId"].as_str()?)?;
        Some(&entry["calendarId"])
    }

    /// The events that the ledger has for this note, each with its calendar. With
    /// the real client an entry counts however it spells the path, also when the
    /// note is gone.
    fn events_of(&self, ws: &Workspace, sim: &Simulation, note: &str) -> Vec<(&str, &str)> {
        let file = sim.live().then(|| ws.note_file(note));
        let same = |path: &str, file: &NoteFile| match self.1.get(path) {
            Some(known) => known.same(file),
            None => ws.note_file(path).same(file),
        };
        let events = self.0["events"].as_object().unwrap().iter();
        events
            .filter(|(_, entry)| {
                let path = entry["relPath"].as_str().unwrap();
                path == note || file.as_ref().is_some_and(|file| same(path, file))
            })
            .map(|(event, entry)| (event.as_str(), entry["calendarId"].as_str().unwrap()))
            .collect()
    }

    /// A note has one event at most, on whatever calendars. The fixture looks at
    /// the calendar of the change only. `event` is the one that the change is for.
    ///
    /// Any event of the path may be the right one, so no text says which link the
    /// note should have. It does not tell what the note links either: a view shows
    /// the note as a waiting receipt will leave it, not as it is on disk.
    ///
    /// With the real client the path that the ledger has for `event` counts too:
    /// a change for another path takes it away from the note there.
    pub fn check_only_event(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        note: &str,
        dest: &str,
        event: Option<&str>,
    ) -> Result<()> {
        self.check_only_event_at(ws, sim, &[note], dest, event)
    }

    /// [`Self::check_only_event`] for a note that moved, with the paths it had.
    /// One reason names the events of them all. The fixture looks at the first
    /// path only.
    fn check_only_event_at(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        notes: &[&str],
        dest: &str,
        event: Option<&str>,
    ) -> Result<()> {
        let mut paths = vec![notes[0]];
        if sim.live() {
            let from = event.and_then(|id| self.0["events"][id]["relPath"].as_str());
            for path in notes.iter().copied().chain(from) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        // Two spellings of a path can have the same events. Each is named once.
        let mut seen: Vec<_> = event.into_iter().collect();
        let mut found = vec![];
        for note in &paths {
            let mut others = self.events_of(ws, sim, note);
            others.retain(|(id, _)| !seen.contains(id));
            if others.iter().any(|(_, on)| sim.live() || *on == dest) {
                seen.extend(others.iter().map(|(id, _)| id));
                let others: Vec<_> = (others.iter())
                    .map(|(id, on)| format!("event {id:?} on calendar {on:?}"))
                    .collect();
                found.push(format!(
                    "calendar note {note:?} already has {}",
                    others.join(" and ")
                ));
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        let own = event.map_or(String::new(), |id| {
            format!(" This change is for event {id:?}.")
        });
        bail!(naming!(
            paths,
            "{} in the ledger, and a note has one event at most.{own} Leave the link of the note and the ledger as they are and keep any record of this note held, until the person has decided which event belongs to the note",
            found.join(", and ")
        ));
    }

    /// Whether the real client may delete the event of `r`. It says what is
    /// allowed, and holds everything else. `scan` has every link of every note,
    /// and every note. Without it they are all read here.
    ///
    /// Whichever check fails first, the delete is about the notes at two paths:
    /// the one of the record and the one that the ledger has for the event.
    pub fn check_delete(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
        scan: Option<(&Links, &[(String, NoteFile)])>,
    ) -> Result<()> {
        self.allows_delete(ws, sim, r, scan).map_err(|error| {
            let entry = &self.0["events"][r["googleTaskId"].as_str().unwrap()];
            let dest = Self::destination(sim, r).ok();
            let from = entry["relPath"].as_str();
            let from = from.filter(|_| entry["calendarId"].as_str() == dest);
            let paths = r["taskPath"].as_str().into_iter().chain(from);
            Reason::of(&error).also(paths).into()
        })
    }

    fn allows_delete(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
        scan: Option<(&Links, &[(String, NoteFile)])>,
    ) -> Result<()> {
        let id = r["googleTaskId"].as_str().unwrap();
        let path = r["taskPath"].as_str().unwrap();
        ensure!(
            crate::provider::google_id(id),
            "{id:?} cannot be a Google ID. {LINKS_STAY}"
        );
        let dest = Self::called(sim, r)?;
        let entry = &self.0["events"][id];
        ensure!(
            entry["calendarId"] == dest,
            "the ledger has no entry for event {id:?} on calendar {dest:?}"
        );
        let linked = match scan {
            Some((links, _)) => links.get(id).cloned().unwrap_or_default(),
            None => (linked_notes(ws, id)?.into_iter())
                .map(|(path, _)| path)
                .collect(),
        };
        let docs =
            (linked.iter().map(|note| read_replay_note(ws, note))).collect::<Result<Vec<_>>>()?;
        // The same ID on another calendar is another event. The note is not named,
        // so that a desktop claim on it replaces this reason only at a path that
        // the delete is about.
        let mut named = docs.iter().filter_map(calendar);
        if let Some(named) = named.find(|c| !sim.same_calendar(Some(c), dest)) {
            bail!(
                "a note has the same event ID and names calendar {named:?}, so the ID may mean another event there. {LINKS_STAY}"
            );
        }
        // An ignored note is not in the plan, so its path can differ from both.
        for note in linked.iter().map(String::as_str).chain([path]) {
            self.check_only_event(ws, sim, note, dest, Some(id))?;
        }
        let from = entry["relPath"].as_str().unwrap();
        for place in [from, path] {
            require_parent(ws, place)?;
            // The last look reads the note, and a scan does not list this.
            ensure!(
                !ws.checked(place)?.is_dir(),
                naming!(
                    [place],
                    "{place:?} is a folder, so atask cannot tell whether the note of this event is gone. {LINKS_STAY}"
                )
            );
        }
        ensure!(
            linked.len() < 2,
            naming!(
                &linked,
                "more than one note has this event, now or after the waiting receipts: {linked:?}. {LINKS_STAY}"
            )
        );
        for (note, doc) in linked.iter().zip(&docs) {
            ensure!(
                cancelled(doc),
                naming!(
                    [note],
                    "this event is that of the note at {note:?}, now or after the waiting receipts, and that note is not cancelled. {LINKS_STAY}. If the event has to go, set status: cancelled in that note"
                )
            );
        }
        let places = [ws.note_file(from), ws.note_file(path)];
        let read;
        let files = match scan {
            Some((_, files)) => files,
            None => {
                read = note_files(ws)?;
                &read
            }
        };
        for (other, file) in files {
            ensure!(
                linked.contains(other) || !places.iter().any(|place| place.same(file)),
                naming!(
                    [other],
                    "the scan found the note at {other:?} at the path of the event, now or after the waiting receipts, but not among the notes with this event, so the event may still belong to that note. {LINKS_STAY}"
                )
            );
        }
        Ok(())
    }

    /// The ID of the calendar that a change is for. The checks and the call both
    /// ask here: the record can name it by a key of the settings, and Google can
    /// read that key, such as `primary`, as another calendar.
    pub fn destination<'a>(sim: &'a Simulation, r: &Value) -> Result<&'a str> {
        let target = r["calendarId"]
            .as_str()
            .context("missing calendarId. Restore the outbox destination")?;
        let (_, dest) = sim.destination(Some(target))?;
        if r["op"] == "calendarUpsert" {
            ensure!(
                ["summary", "startIso", "endIso", "timeZone"]
                    .iter()
                    .all(|k| r["calendar"][k].is_string()),
                "invalid calendar payload. Restore the timed note and outbox record"
            );
        }
        Ok(dest)
    }

    /// The calendar that the call of this record went to or goes to. An older
    /// version passed a key on, which Google may take for another calendar. A
    /// saved ID can also have become the key of another calendar since.
    pub fn called<'a>(sim: &'a Simulation, r: &Value) -> Result<&'a str> {
        let dest = Self::destination(sim, r)?;
        ensure!(
            r["calendarId"] == dest,
            "the record names its calendar by the key {} of workspace.config.yaml, so it may be for another calendar than the one that key stands for now. If it was the ID of the calendar before these settings changed, restore them",
            r["calendarId"]
        );
        Ok(dest)
    }

    /// What a confirmation needs beside the checks of a receipt: a call whose
    /// event and calendar are known.
    pub fn check_tracked(&self, sim: &Simulation, r: &Value, event: Option<&str>) -> Result<()> {
        let dest = Self::called(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
        // Only an insert has no event yet.
        let insert = id.is_empty() && r["op"] == "calendarUpsert";
        ensure!(
            insert || self.0["events"][id]["calendarId"] == dest,
            "the ledger has no entry for its event {id:?} on its calendar, so nothing shows that atask made this event"
        );
        ensure!(
            insert || crate::outbox::plausible(id),
            "the record holds {id:?} as its event, which cannot be a Google ID, so nothing shows which event its call changed"
        );
        // A receipt follows an event to the note that links it now. An insert has
        // no event yet, so one with an entry elsewhere belongs to that note.
        if let Some(event) = event.filter(|_| insert) {
            let owner = &self.0["events"][event]["relPath"];
            ensure!(
                owner.is_null() || owner == &r["taskPath"],
                naming!(
                    owner.as_str(),
                    "event {event:?} already has a ledger entry for the note at {owner}, so this record did not create it"
                )
            );
        }
        Ok(())
    }

    /// The event that the note of this insert links, or that the ledger has for
    /// its path.
    pub fn known_event(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
    ) -> Result<Option<String>> {
        let path = r["taskPath"].as_str().unwrap();
        let dest = Self::destination(sim, r)?;
        if let Some(linked) = backref(&read_replay_note(ws, path)?) {
            return Ok(Some(linked));
        }
        let events = self.events_of(ws, sim, path);
        Ok((events.iter().find(|(_, on)| *on == dest)).map(|(id, _)| (*id).to_owned()))
    }

    // Resolve without writing. Only drain can adopt a pending event.
    pub fn confirmed_owner(&self, ws: &Workspace, sim: &Simulation, r: &Value) -> Result<String> {
        let dest = Self::called(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
        let owner = live_owner(ws, sim, id, dest, false)?;
        self.check_only_event(ws, sim, &owner, dest, Some(id))?;
        ws.ensure_unclaimed(&read_replay_note(ws, &owner)?)?;
        Ok(owner)
    }

    /// What an approved update of an event without a ledger entry needs before
    /// its call. The ledger gets the entry only from the receipt of that call.
    pub fn check_unbound(&self, ws: &Workspace, sim: &Simulation, r: &Value) -> Result<()> {
        let dest = Self::called(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
        let path = r["taskPath"].as_str().unwrap();
        ensure!(
            crate::provider::google_id(id),
            "the record holds {id:?} as its event, which cannot be a Google ID"
        );
        // First, so that no text asks for a link on a note with another event.
        if let Err(error) = self.check_only_event(ws, sim, path, dest, Some(id)) {
            // The event can be one of another calendar all the same.
            if let Ok(linked) = linked_notes(ws, id)
                && let Err(other) = check_calendars(&linked, sim, id, dest)
            {
                let other = Reason::of(&other);
                bail!(
                    Reason::of(&error)
                        .map(|error| format!("{error}. Also: {other}"))
                        .also(other.notes())
                );
            }
            return Err(error);
        }
        let owner = live_owner(ws, sim, id, dest, false)?;
        ensure!(
            owner == path,
            naming!(
                [&*owner, path],
                "event {id:?} is linked by the note at {owner:?}, and the record is for {path:?}. If that is the original note and no other note is at {path:?}, put it back there"
            )
        );
        Ok(())
    }

    // The operator confirmed the existing insert by linking it. Preserve
    // that binding even if the subsequent PATCH needs another retry.
    pub fn adopt_confirmed(
        &mut self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
        owner: &str,
    ) -> Result<()> {
        let (_, dest) = sim.destination(None)?;
        self.bind(
            r["googleTaskId"].as_str().unwrap(),
            owner,
            dest,
            &r["calendar"],
        );
        self.save(ws)
    }

    // Some(id) means the effect already happened: local settlement only.
    pub fn authorize(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
        receipt: Option<&str>,
    ) -> Result<()> {
        let id = r["googleTaskId"].as_str().unwrap();
        // The ledger shows the calendar of an event that exists, but a real call
        // goes only where the record says. Nothing else shows the one of an
        // insert.
        let upsert = r["op"] == "calendarUpsert";
        let dest = if receipt.is_some() || (upsert && (sim.live() || id.is_empty())) {
            Self::called(sim, r)?
        } else {
            Self::destination(sim, r)?
        };
        if r["op"] == "calendarUpsert" {
            ensure!(
                !self.unbound(r) || receipt.is_some(),
                "saved calendar ID has no ledger binding or matching receipt. Reconcile the original fixture event before replay"
            );
            if receipt.is_some() {
                // validate_note checks the receipt ID against both the recorded
                // path and the current owner, including a partially saved move.
                return Ok(());
            }
            if id.is_empty() {
                let path = r["taskPath"].as_str().unwrap();
                return self.check_only_event(ws, sim, path, dest, None);
            }
        }
        let entry = &self.0["events"][id];
        if entry.is_null() && r["op"] == "calendarDelete" && receipt.is_some() {
            return Ok(());
        }
        ensure!(
            !id.is_empty() && entry["calendarId"] == dest,
            "calendar event is not ledger-owned at the default destination. Inspect calendar sync --dry-run"
        );
        ensure!(
            entry["relPath"] == r["taskPath"],
            "calendar ledger path changed. Reconcile the note before replay"
        );
        // The fixture sends an update whatever else its note has.
        if sim.live() && r["op"] == "calendarUpsert" {
            let path = r["taskPath"].as_str().unwrap();
            self.check_only_event(ws, sim, path, dest, Some(id))?;
        }
        Ok(())
    }
    pub fn validate_note(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
        receipt: Option<&str>,
        links: Option<&Links>,
    ) -> Result<Vec<String>> {
        let path = r["taskPath"].as_str().unwrap();
        if r["op"] == "calendarDelete" {
            require_parent(ws, path)?;
            let id = r["googleTaskId"].as_str().unwrap();
            return delete_targets(ws, sim, id, links);
        }
        let (_, dest) = sim.destination(None)?;
        if let Some(id) = receipt {
            let target = if ws.fixture_note(path)?.try_exists().with_context(|| {
                naming!([path], "cannot inspect {path:?}. Restore read access, then run google drain --dry-run again")
            })? {
                path.to_owned()
            } else {
                live_owner(ws, sim, id, dest, true)
                    .map_err(|error| naming!([path], "calendar upsert {} has no note at {path:?}. Restore the original note or reconcile its move, then run google drain --dry-run again", r["id"]).around(error))?
            };
            let entry = &self.0["events"][id];
            ensure!(
                entry.is_null()
                    || (entry["calendarId"] == dest
                        && (entry["relPath"] == path || entry["relPath"] == target)),
                "receipt event {id} has a conflicting ledger owner. Reconcile its destination and note path before replay"
            );
            // A receipt gives no note a second event. One whose event the ledger
            // has for the note already adds none, whatever else is there. A path
            // that is gone is not the note, however alike it is spelled: the note
            // moved from there, and the check looks at both paths. The record
            // tells that path also if the ledger has no entry for the event.
            let there = (entry["relPath"].as_str())
                .is_some_and(|path| ws.identity(path) == ws.identity(&target));
            if !there {
                self.check_only_event_at(ws, sim, &[&target, path], dest, Some(id))?;
            }
            if target != path {
                return Ok(vec![target]);
            }
        }
        let doc = read_replay_note(ws, path)?;
        ws.ensure_unclaimed(&doc)?;
        ensure!(
            calendar(&doc).is_none_or(|v| sim.matches_calendar(&v, dest)),
            "note now targets a foreign calendar. Reconcile before replay"
        );
        let linked = backref(&doc);
        let original = r["googleTaskId"].as_str().unwrap();
        let expected = receipt.unwrap_or(original);
        if r["status"] == "prepared" {
            ensure!(
                !cancelled(&doc) && payload(&doc, path, sim)?.is_some(),
                naming!(
                    [path],
                    "prepared event has no live timed note at {path:?}. Reconcile the note before replay"
                )
            );
        }
        // A real call waits until every note can be read, because its receipt
        // would: also an insert, whose event no note can link yet.
        let call = sim.live() && receipt.is_none();
        if !expected.is_empty() || call {
            // Checked before any send, while a duplicate link is still harmless.
            // Creating a link needs every note readable. An update of an
            // existing link in the fixture does not.
            let complete =
                linked.is_none() || receipt.is_some() || r["status"] == "prepared" || call;
            let next = "Reconcile the moved or duplicate note with the queued path before replay";
            check_other_backrefs(ws, path, expected, complete, links, next)?;
        }
        ensure!(
            linked
                .as_deref()
                .is_some_and(|id| id == original || Some(id) == receipt)
                || (linked.is_none()
                    && (original.is_empty() || (self.unbound(r) && receipt == Some(original)))),
            "note now points at another event. Reconcile before replay"
        );
        // The queued times are stale. A verified receipt still settles locally.
        if receipt.is_none() && !cancelled(&doc) && all_day(&doc, path)? {
            anyhow::bail!(all_day_hold(original, path, sim.live(), None));
        }
        // An upsert may fill missing links only on its original note.
        Ok(vec![path.to_owned()])
    }

    // The ledger and note edits that finish a completed call. Writes nothing.
    fn plan_settlement(
        &self,
        ws: &Workspace,
        r: &Value,
        id: &str,
        dest: &str,
        paths: &[String],
    ) -> Result<(Self, Vec<NoteEdit>)> {
        let mut edits = Vec::new();
        let deleting = r["op"] == "calendarDelete";
        for path in paths {
            if !deleting && r["taskPath"] != *path {
                // The moved note already owns the event. Only the ledger moves.
                continue;
            }
            let mut doc = read_replay_note(ws, path)?;
            let raw = doc.raw().to_owned();
            if deleting && backref(&doc).as_deref() == Some(id) {
                for key in [
                    "calendarEventId",
                    "calendar_event_id",
                    "calendarId",
                    "calendar_id",
                ] {
                    doc.patch(key, None)?;
                }
            } else if !deleting {
                if backref(&doc).is_none() {
                    doc.patch("calendarEventId", Some(id))?;
                }
                if calendar(&doc).is_none() {
                    doc.patch("calendarId", Some(dest))?;
                }
            }
            if raw != doc.raw() {
                edits.push((path.clone(), raw, doc.raw().to_owned()));
            }
        }
        let mut next = self.clone();
        if deleting {
            next.0["events"].as_object_mut().unwrap().remove(id);
        } else {
            let [owner] = paths else {
                anyhow::bail!(
                    "missing or ambiguous event owner. Reconcile the note links before replay"
                );
            };
            next.bind(id, owner, dest, &r["calendar"]);
        }
        Ok((next, edits))
    }

    pub fn settle(
        &mut self,
        ws: &mut Workspace,
        r: &Value,
        id: &str,
        dest: &str,
        paths: &[String],
    ) -> Result<()> {
        let (next, edits) = self.plan_settlement(ws, r, id, dest, paths)?;
        for (path, raw, text) in edits {
            ws.write_note(
                path,
                &raw,
                text,
                "calendar note changed. Inspect its event ID before replay",
            )?;
        }
        // Only publish a new in-memory binding after the durable write succeeds.
        next.save(ws)?;
        *self = next;
        Ok(())
    }
}

// A malformed or ambiguous value must never look like a missing link or time.
fn validate_links(doc: &Document) -> Result<()> {
    // Document preserves merge keys without expanding inherited fields. A
    // hidden destination, backref or start must never look absent to the sweep.
    ensure!(
        doc.field("<<").is_none(),
        "unsupported YAML merge key. Expand inherited fields into explicit top-level fields before calendar sync or replay"
    );
    validate_field(doc, "calendarId", "calendar_id")?;
    validate_field(doc, "calendarEventId", "calendar_event_id")
}

fn validate_field(doc: &Document, key: &str, alias: &str) -> Result<()> {
    for k in [key, alias] {
        ensure!(
            doc.field(k).is_none_or(|v| v.is_null() || v.is_string()),
            "invalid {k}. Use a single string or remove the field"
        );
    }
    if let (Some(a), Some(b)) = (text(doc, key), text(doc, alias)) {
        ensure!(
            a == b,
            "conflicting {key} and {alias}. Keep one value before syncing"
        );
    }
    Ok(())
}

pub(crate) fn backref(doc: &Document) -> Option<String> {
    text(doc, "calendarEventId").or_else(|| text(doc, "calendar_event_id"))
}
pub(crate) fn calendar(doc: &Document) -> Option<String> {
    text(doc, "calendarId").or_else(|| text(doc, "calendar_id"))
}
fn cancelled(doc: &Document) -> bool {
    text(doc, "status").is_some_and(|s| s.eq_ignore_ascii_case("cancelled"))
}
fn instant(s: &str, tz: Tz) -> Result<DateTime<Tz>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&tz));
    }
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .context("invalid local time. Use RFC3339")?;
    tz.from_local_datetime(&naive)
        .single()
        .context("ambiguous local time. Include an offset")
}

// A date without a time is an all-day note. Those are reported, not synced.
fn all_day(doc: &Document, path: &str) -> Result<bool> {
    validate_field(doc, "calendarStart", "calendar_start")
        .with_context(|| naming!([path], "check calendar fields in {path:?}"))?;
    Ok(text(doc, "calendarStart")
        .or_else(|| text(doc, "calendar_start"))
        .is_some_and(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").is_ok()))
}

// With gws no step here changes a note: the person decides what the event needs.
fn all_day_hold(id: &str, path: &str, live: bool, delete: Option<&str>) -> Reason {
    let what = if id.is_empty() {
        "an event is queued".to_owned()
    } else {
        format!("event {id} is synced")
    };
    let next = match live {
        true => delete.unwrap_or(LINKS_STAY).to_owned(),
        false if id.is_empty() => format!("Restore a time in calendarStart, then {VIEW_NEXT}"),
        false => format!(
            "Restore a time in calendarStart. To delete the event instead, set status: cancelled and keep the note at this path. After either change {VIEW_NEXT}. If that shows no delete of a cancelled event, calendar sync --dry-run shows one once no update of the event waits"
        ),
    };
    naming!(
        [path],
        "{what}, but {path:?} is now an all-day note, which is not supported. {next}"
    )
}

fn payload(doc: &Document, path: &str, sim: &Simulation) -> Result<Option<Value>> {
    validate_field(doc, "calendarStart", "calendar_start")?;
    let Some(start) = text(doc, "calendarStart").or_else(|| text(doc, "calendar_start")) else {
        return Ok(None);
    };
    let tz: Tz = match text(doc, "timezone").and_then(|name| name.parse().ok()) {
        Some(tz) => tz,
        None => sim
            .settings
            .timezone
            .as_deref()
            .unwrap_or("UTC")
            .parse()
            .context(
                "invalid configured timezone. Use an IANA time zone in workspace.config.yaml",
            )?,
    };
    let start = instant(&start, tz)?;
    let end = ["calendarEnd", "calendar_end"]
        .iter()
        .find_map(|key| {
            doc.field(key)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .and_then(|s| instant(s, tz).ok())
        .filter(|end| *end > start)
        .or_else(|| start.checked_add_signed(Duration::hours(1)))
        .context("time overflow. Check calendarStart")?;
    let summary = text(doc, "title").unwrap_or_else(|| {
        std::path::Path::new(path)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    });
    Ok(Some(
        json!({"summary":summary,"startIso":start.to_rfc3339(),"endIso":end.to_rfc3339(),"timeZone":tz.name()}),
    ))
}

/// What a person reviewed is what a planned change sends: its note still has to
/// give the queued values, by the function that made the plan.
pub(crate) fn check_values(ws: &Workspace, sim: &Simulation, r: &Value) -> Result<()> {
    let id = r["googleTaskId"].as_str().unwrap();
    // Only an insert has none. A plan lists no other ID, but the file can be from
    // an older version or can have changed since.
    ensure!(
        id.is_empty() || crate::provider::google_id(id),
        "the record holds {id:?} as its event, which cannot be a Google ID"
    );
    let path = r["taskPath"].as_str().unwrap();
    let doc = read_replay_note(ws, path)?;
    ensure!(
        !cancelled(&doc),
        naming!(
            [path],
            "the note at {path:?} is cancelled, so its event is not inserted or updated"
        )
    );
    let mut now = r.clone();
    now["calendar"] = match all_day(&doc, path)? {
        true => Value::Null,
        false => payload(&doc, path, sim)?.unwrap_or_default(),
    };
    ensure!(
        crate::simulation::intent(&now) == crate::simulation::intent(r),
        naming!(
            [path],
            "the note at {path:?} no longer gives the values that were reviewed and queued. Only a new plan sends what it gives now"
        )
    );
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarAction {
    pub rel_path: String,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// The values the record is queued with, under its name in the record.
    #[serde(rename = "calendar", skip_serializing_if = "Option::is_none")]
    payload: Option<Value>,
}

impl CalendarAction {
    fn published(&self) -> bool {
        !matches!(self.action, "skipForeign" | "skipAllDay" | "pending")
    }

    /// The record that publishing this action queues, without an approval.
    fn draft(&self, dest: &str, now: &str) -> Value {
        let op = if self.action == "delete" {
            "calendarDelete"
        } else {
            "calendarUpsert"
        };
        let mut record = json!({
            "id": uuid::Uuid::new_v4().to_string(), "op": op, "taskPath": self.rel_path,
            "calendarId": dest, "googleTaskId": self.event_id.as_deref().unwrap_or(""),
            "status": "ready", "attempts": 0, "createdAt": now, "updatedAt": now
        });
        if let Some(payload) = &self.payload {
            record["calendar"] = payload.clone();
        }
        record
    }
}

/// An event whose ledger entry publishing the plan puts at another note path.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarMove {
    pub event_id: String,
    pub from: String,
    pub to: String,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CalendarPlan {
    pub destination: String,
    pub dry_run: bool,
    pub actions: Vec<CalendarAction>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<CalendarMove>,
    pub counts: Value,
    pub superseded: BTreeSet<String>,
    pub held: BTreeMap<String, String>,
    /// Hash of what publishing this plan queues, adopts and moves, with the real
    /// client also of the ledger it was made from. Not of `superseded`.
    pub fingerprint: String,
    #[serde(skip)]
    ledger_changed: bool,
    #[serde(skip)]
    links: Links,
}

// Maru patterns use full relative paths when a slash is present, otherwise
// each path segment is matched independently. No negation or character classes.
struct Ignore(Vec<String>);
impl Ignore {
    fn load(ws: &Workspace) -> Result<Self> {
        let mut patterns = [".DS_Store", ".gitkeep", ".keep", "Thumbs.db", "Icon\r"]
            .map(String::from)
            .to_vec();
        for name in [".maruignore", ".anchorignore"] {
            let file = ws.checked(name)?;
            if !file.try_exists()? {
                continue;
            }
            let raw = fs::read_to_string(file).with_context(|| {
                format!("incomplete calendar scan. Check permissions and encoding of {name}")
            })?;
            for line in raw.lines().map(str::trim).filter(|s| !s.starts_with('#')) {
                let normalized = line.replace('\\', "/");
                let pattern = normalized.trim_matches('/');
                if !pattern.is_empty() {
                    patterns.push(pattern.into());
                }
            }
            break;
        }
        Ok(Self(patterns))
    }
    fn matches(&self, path: &str) -> bool {
        self.0.iter().any(|pattern| {
            if pattern.contains(['*', '?']) {
                if pattern.contains('/') {
                    wildcard(pattern, path)
                } else {
                    path.split('/').any(|part| wildcard(pattern, part))
                }
            } else {
                path.strip_prefix(pattern)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    || path.split('/').any(|part| part == pattern)
            }
        })
    }
}

fn wildcard(pattern: &str, text: &str) -> bool {
    let mut pattern = pattern.chars();
    let mut text = text.chars();
    let mut retry = None;
    while let Some(c) = text.clone().next() {
        match pattern.next() {
            Some('*') => retry = Some((pattern.clone(), text.clone())),
            Some(p) if p == '?' || p == c => {
                text.next();
            }
            _ => {
                let Some((p, t)) = &mut retry else {
                    return false;
                };
                if t.next().is_none() {
                    return false;
                }
                pattern = p.clone();
                text = t.clone();
            }
        }
    }
    pattern.all(|p| p == '*')
}

// Exclusions affect planning only. Link and deletion checks need every note.
fn note_files(ws: &Workspace) -> Result<Vec<(String, NoteFile)>> {
    let paths = all_note_paths(ws)?.into_iter();
    Ok(paths.map(|p| (p.clone(), ws.note_file(&p))).collect())
}

pub(crate) fn all_note_paths(ws: &Workspace) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for name in ["tasks", "calendar"] {
        let dir = ws.checked(name)?;
        if !dir.try_exists()? {
            continue;
        }
        ensure!(
            dir.is_dir(),
            "incomplete calendar scan. Restore the fixture note directory"
        );
        let mut bucket = vec![];
        for entry in WalkDir::new(dir).follow_links(false) {
            let entry = entry.context("incomplete calendar scan. Check read permissions")?;
            ensure!(
                !entry.path_is_symlink(),
                naming!(
                    entry.path().strip_prefix(&ws.root)?.to_str(),
                    "incomplete calendar scan at {:?}. Replace the symbolic link with a regular fixture file",
                    entry.path().strip_prefix(&ws.root)?
                )
            );
            // `Path::extension` has none for a file named `.md`, which is a note too.
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if entry.file_type().is_file() && name.ends_with(".md") {
                let p = entry
                    .path()
                    .strip_prefix(&ws.root)?
                    .to_str()
                    .context("rename calendar note with UTF-8")?
                    .replace(std::path::MAIN_SEPARATOR, "/");
                ensure!(
                    !p.contains(['\\', ':']),
                    "invalid note path. Use relative workspace paths"
                );
                bucket.push(p);
            }
        }
        bucket.sort();
        paths.extend(bucket);
    }
    Ok(paths)
}

// What a scan can see when all_note_paths refuses the whole of it: a link or an
// unreadable folder elsewhere does not hide the other notes.
pub(crate) fn seen_note_paths(ws: &Workspace) -> Vec<String> {
    let walk = |name| Some(WalkDir::new(ws.checked(name).ok()?).follow_links(false));
    let files = ["tasks", "calendar"].into_iter().filter_map(walk).flatten();
    let path = |entry: walkdir::DirEntry| {
        let path = entry.path().strip_prefix(&ws.root).ok()?.to_str()?;
        (entry.file_type().is_file() && path.to_ascii_lowercase().ends_with(".md"))
            .then(|| path.replace(std::path::MAIN_SEPARATOR, "/"))
    };
    files.flatten().filter_map(path).collect()
}

fn read_note(ws: &Workspace, path: &str) -> Result<Document> {
    calendar_note(ws, path, "retry the scan")
}

fn read_replay_note(ws: &Workspace, path: &str) -> Result<Document> {
    calendar_note(ws, path, "run google drain --dry-run again")
}

fn calendar_note(ws: &Workspace, path: &str, next_step: &str) -> Result<Document> {
    let raw = match ws.projected(path) {
        Some(text) => text.clone(),
        None => fs::read_to_string(ws.checked(path)?).with_context(|| {
            naming!(
                [path],
                "incomplete calendar scan. Check permissions and encoding of {path:?}"
            )
        })?,
    };
    let doc = Document::parse(&raw).with_context(|| {
        naming!(
            [path],
            "Repair the frontmatter in {path:?}, then {next_step}"
        )
    })?;
    validate_links(&doc).with_context(|| naming!([path], "check calendar fields in {path:?}"))?;
    Ok(doc)
}

const DRAIN_VIEW: &str = "Run google drain --dry-run and go by what it shows for that record";
// Said with the links that a live preview holds.
const LINKS_STAY: &str = "Leave the notes, their links and the ledger as they are until the person has decided what the event needs";
const UNLINK: &str = "Reconcile its calendar link and run calendar sync --dry-run before deleting";

fn check_inactive(
    doc: &Document,
    path: &str,
    sim: &Simulation,
    id: &str,
    next: &str,
) -> Result<()> {
    ensure!(
        cancelled(doc)
            || (!all_day(doc, path)?
                && payload(doc, path, sim)
                    .with_context(|| naming!([path], "check calendar fields in {path:?}"))?
                    .is_none()),
        naming!([path], "event {id} has a live note at {path:?}. {next}")
    );
    Ok(())
}

// Resolve current note paths under the workspace lock without changing the
// queued path, which is part of the receipt identity. Only live default-calendar
// references veto the delete. Inactive references must be cleared on success.
fn delete_targets(
    ws: &Workspace,
    sim: &Simulation,
    id: &str,
    links: Option<&Links>,
) -> Result<Vec<String>> {
    let (_, dest) = sim.destination(None)?;
    // `check_delete` holds a delete that is still to be sent before this is said
    // of it, so with the real client its event is gone.
    let next = if sim.live() {
        "If the event is gone and the note file carries that link (calendarEventId or calendar_event_id), remove that link first. If the file does not carry it yet, settle the earlier receipt that writes it, then run google drain --dry-run again"
    } else {
        UNLINK
    };
    let mut targets = Vec::new();
    let paths = match links {
        Some(links) => links.get(id).cloned().unwrap_or_default(),
        None => all_note_paths(ws)?,
    };
    for path in paths {
        let doc = read_note(ws, &path)?;
        if backref(&doc).as_deref() != Some(id)
            || calendar(&doc).is_some_and(|key| !sim.matches_calendar(&key, dest))
        {
            continue;
        }
        check_inactive(&doc, &path, sim, id, next)?;
        ws.ensure_unclaimed(&doc)?;
        targets.push(path);
    }
    Ok(targets)
}

// Ignored files are among them too.
fn linked_notes(ws: &Workspace, id: &str) -> Result<Vec<(String, Document)>> {
    let mut linked = Vec::new();
    for path in all_note_paths(ws)? {
        let doc = read_replay_note(ws, &path)?;
        if backref(&doc).as_deref() == Some(id) {
            linked.push((path, doc));
        }
    }
    Ok(linked)
}

fn check_calendars(
    linked: &[(String, Document)],
    sim: &Simulation,
    id: &str,
    dest: &str,
) -> Result<()> {
    // Each of them has to be put right, so none is left out.
    let others: Vec<_> = (linked.iter())
        .filter_map(|(path, doc)| Some((path, calendar(doc)?)))
        .filter(|(_, named)| !sim.matches_calendar(named, dest))
        .collect();
    if others.is_empty() {
        return Ok(());
    }
    let named: Vec<_> = (others.iter())
        .map(|(path, named)| {
            format!("event {id} at {path:?} targets another calendar: the note names {named:?}")
        })
        .collect();
    bail!(naming!(
        others.iter().map(|(path, _)| path.as_str()),
        "{}, and the change is for {dest:?}. Check the destination before replay",
        named.join("; ")
    ))
}

// Both a linked retry and a moved receipt need a unique, live backref.
// Settling a receipt changes only local files, so an all-day note may own it.
fn live_owner(
    ws: &Workspace,
    sim: &Simulation,
    id: &str,
    dest: &str,
    settling: bool,
) -> Result<String> {
    let linked = linked_notes(ws, id)?;
    // Of every note first, so that no other reason hides it.
    check_calendars(&linked, sim, id, dest)?;
    let mut owner = None;
    for (path, doc) in linked {
        ensure!(
            owner.is_none(),
            naming!(
                [&path],
                "duplicate backref for {id} at {path:?}. Reconcile both event links before replay"
            )
        );
        // A receipt still settles on it, because that sends no time.
        ensure!(
            settling || cancelled(&doc) || !all_day(&doc, &path)?,
            naming!(
                [&path],
                "event {id} is linked at {path:?}, which is now an all-day note. Restore a time in calendarStart before replay"
            )
        );
        ensure!(
            !cancelled(&doc)
                && ((settling && all_day(&doc, &path)?) || payload(&doc, &path, sim)?.is_some()),
            naming!(
                [&path],
                "event {id} at {path:?} is inactive. Reconcile the timed note before replay"
            )
        );
        owner = Some(path);
    }
    owner.with_context(|| {
        format!(
            "no live backref for {id}{}",
            // For a receipt the caller names the way out itself, and the note may
            // have moved to a path of another event.
            if settling || sim.live() {
                ""
            } else {
                ". Restore the original event link before replay, but only on a note without an event link"
            }
        )
    })
}

// Every note that names an event, live or not.
type Links = BTreeMap<String, Vec<String>>;

fn readable_note(ws: &Workspace, path: &str) -> Option<Document> {
    let raw = match ws.projected(path) {
        Some(text) => text.clone(),
        None => fs::read_to_string(ws.checked(path).ok()?).ok()?,
    };
    Document::parse(&raw).ok()
}

// The event a note names, even if its other calendar fields are invalid. No
// answer does not mean that the note has no link.
fn readable_link(ws: &Workspace, path: &str) -> Option<String> {
    let doc = readable_note(ws, path)?;
    validate_field(&doc, "calendarEventId", "calendar_event_id").ok()?;
    backref(&doc)
}

// Every note that can be read and names one of these events, live or not.
pub(crate) fn notes_naming(ws: &Workspace, events: &[String]) -> Vec<String> {
    if events.is_empty() {
        return Vec::new();
    }
    let mut paths = seen_note_paths(ws);
    paths.retain(|path| readable_link(ws, path).is_some_and(|id| events.contains(&id)));
    paths
}

// A caller that just scanned every note under this lock passes its links.
// Replay reads the notes again.
fn check_other_backrefs(
    ws: &Workspace,
    path: &str,
    id: &str,
    complete: bool,
    links: Option<&Links>,
    next: &str,
) -> Result<()> {
    let check = |current: &str| {
        if current == path {
            return Ok(());
        }
        bail!(naming!(
            [current, path],
            "event {id} is linked at {current:?}, and its queued path is {path:?}. {next}"
        ))
    };
    if let Some(links) = links {
        return links
            .get(id)
            .into_iter()
            .flatten()
            .try_for_each(|p| check(p));
    }
    for current in all_note_paths(ws)? {
        if current == path {
            continue;
        }
        let link = match read_note(ws, &current) {
            Err(_) if !complete => readable_link(ws, &current),
            result => backref(&result?),
        };
        if link.as_deref() == Some(id) {
            check(&current)?;
        }
    }
    Ok(())
}

// What drain does with a receipt, on the preview's copies.
// ponytail: checks the links again for each receipt, as drain does. Pass the
// index of plan_sync if a preview ever has many receipts waiting.
fn project_receipt(
    view: &mut Workspace,
    sim: &Simulation,
    ledger: &mut Ledger,
    record: &Record,
) -> Result<()> {
    if let Replay::Apply {
        receipt: Some(id),
        targets,
    } = view.preflight(sim, ledger, record)?
    {
        let (_, dest) = sim.destination(None)?;
        ledger
            .settle(view, &record.data, &id, dest, &targets)
            .map_err(|error| anyhow::anyhow!(settlement_failed(record, &error)))?;
    }
    Ok(())
}

fn plan_sync(
    ws: &Workspace,
    sim: &Simulation,
    ledger: &mut Ledger,
    records: &[Record],
    destination: &str,
) -> Result<CalendarPlan> {
    let ignore = Ignore::load(ws)?;
    let paths = all_note_paths(ws)?;
    let on_disk = serde_json::to_vec(&ledger.0)?;
    let mut superseded = BTreeSet::new();
    let pending: Vec<_> = records
        .iter()
        .filter(|r| r.calendar() && r.data["status"] != "synced")
        .collect();
    // Drain settles receipts first and then decides which records to hold.
    // Follow it on copies, because sync must not publish these bindings.
    let mut after = ledger.clone();
    let mut view = ws.replay(true);
    let mut settled = BTreeSet::new();
    let mut failed = BTreeMap::new();
    // Only a live drain keeps to the order of its receipts.
    let mut unsettled = Vec::new();
    for record in records.iter().filter(|r| r.data["status"] != "synced") {
        let id = record.id();
        if !sim.has_receipt(id) {
            continue;
        }
        if !record.calendar() {
            // Its own hold is not listed here, but a changed one holds calendar
            // records, and one of a web action leaves them without a step.
            if sim.live() && (record.web_action() || sim.receipt(&record.data).is_err()) {
                unsettled.extend(Unsettled::new(&view, sim, record));
            }
            continue;
        }
        if let Some(reason) = Unsettled::blocks(&unsettled, &view, sim, &after, record, None) {
            failed.insert(id.to_owned(), reason);
            unsettled.extend(Unsettled::new(&view, sim, record));
            continue;
        }
        match project_receipt(&mut view, sim, &mut after, record) {
            Ok(()) => {
                settled.insert(id);
            }
            Err(error) => {
                failed.insert(id.to_owned(), Reason::of(&error));
                if sim.live() {
                    unsettled.extend(Unsettled::new(&view, sim, record));
                }
            }
        }
    }
    // With the real client a calendar change without a receipt gets no reason
    // here: what holds it depends on the whole outbox, which a drain judges.
    let drains = |r: &Record| sim.live() && r.calendar() && !sim.has_receipt(r.id());
    // The holds of a task are not listed here, and judging one that is approved
    // would read every note again.
    let events = || records.iter().filter(|r| r.calendar());
    let left = events().filter(|r| !settled.contains(r.id()) && !drains(r));
    let mut holds = Holds::inspect(&view, sim, &after, left, &failed);
    holds.reasons.extend(failed);
    // New work still waits for every unfinished insert, settled or not.
    // For a receipt one check decides that. Its reason would take another
    // reading of all notes.
    let (receipts, others): (Vec<_>, Vec<_>) =
        (pending.iter().copied()).partition(|r| sim.has_receipt(r.id()));
    let insert_waits = (receipts.iter()).any(|r| r.unfinished_insert(ws, sim, ledger))
        || Holds::inspect(ws, sim, ledger, others, &BTreeMap::new())
            .calendar_insert
            .is_some();
    // Reserve every event a stored receipt names. A receipt that no longer
    // matches its record can name one too, whatever the record says now. An
    // independent adoption must not publish an unverified binding.
    let mut receipt_ids: BTreeSet<_> = (records.iter())
        .filter(|r| r.data["status"] != "synced")
        .filter(|r| r.calendar() || sim.receipt(&r.data).is_err())
        .filter_map(|r| sim.receipt_result(r.id()).map(str::to_owned))
        .collect();
    let mut replays = Vec::new();
    for record in &pending {
        if drains(record) {
            if !view.discards(sim, &after, record) {
                let id = record.id();
                holds.reasons.insert(
                    id.into(),
                    Reason::plain(format!("record {id} is not settled. {DRAIN_VIEW}")),
                );
            }
            continue;
        }
        if record.link_retry(sim, &after) {
            // Holds::inspect already projected the linked retry and reserved
            // the original path and event ID through pending.
            continue;
        }
        if record.data["op"] == "calendarUpsert"
            && record.data["googleTaskId"] == ""
            && sim.has_receipt(record.id())
        {
            // The fixture's own ID, in case the stored result was damaged.
            receipt_ids.insert(format!("fake-{}", crate::revision(record.id().as_bytes())));
        }
        if sim.has_receipt(record.id()) {
            continue;
        }
        if view.discards(sim, &after, record) {
            continue;
        }
        // An unresolved insert also holds every other new insert.
        if let Some(reason) = holds.reason(record).cloned() {
            holds.reasons.insert(record.id().into(), reason);
        } else if record.data["status"] == "prepared" {
            if let Err(error) = view.preflight(sim, &after, record) {
                (holds.reasons).insert(record.id().into(), Reason::of(&error));
            }
        } else if let Err(error) = record.check_replay(&view, sim, &after, false) {
            holds
                .reasons
                .entry(record.id().into())
                .or_insert_with(|| Reason::of(&error));
        } else {
            replays.push(*record);
        }
    }
    let busy = |path: &str, id: Option<&str>, superseded: &BTreeSet<String>| {
        id.is_some_and(|id| receipt_ids.contains(id))
            || pending.iter().any(|r| {
                !superseded.contains(r.id())
                    && (r.data["taskPath"] == path
                        || id.is_some_and(|id| r.data["googleTaskId"] == id))
            })
    };
    let mut actions = vec![];
    let mut moved = Vec::new();
    let mut scanned = 0;
    let mut unchanged = 0;
    let mut live = BTreeSet::new();
    let mut refs = BTreeMap::new();
    // Ignored notes can veto deletion. If a link cannot be read, keep
    // processing visible notes and hold deletions until the scan is complete.
    let mut ignored_links = BTreeMap::new();
    let mut unreadable = None;
    let mut notes = Vec::new();
    let mut links = Links::new();
    // Notes that may be for another calendar. The same event ID is another
    // event there.
    let mut elsewhere = BTreeSet::new();
    // The same index once the receipts have settled.
    let mut links_after = Links::new();
    for path in paths {
        let ignored = ignore.matches(&path);
        let doc = match read_note(ws, &path) {
            Err(error) if ignored => {
                unreadable.get_or_insert_with(|| Reason::of(&error));
                if let Some(id) = readable_link(ws, &path) {
                    // A field that cannot be read may name any calendar.
                    let here = readable_note(ws, &path).is_some_and(|doc| {
                        validate_links(&doc).is_ok()
                            && sim.same_calendar(calendar(&doc).as_deref(), destination)
                    });
                    if !here {
                        elsewhere.insert(path.clone());
                    }
                    links.entry(id).or_default().push(path);
                }
                continue;
            }
            result => result?,
        };
        let id = backref(&doc);
        if !sim.same_calendar(calendar(&doc).as_deref(), destination) {
            elsewhere.insert(path.clone());
        }
        // Other notes cannot affect the plan. Do not keep their bodies.
        if id.is_some()
            || ["calendarStart", "calendar_start"]
                .iter()
                .any(|key| doc.field(key).is_some())
        {
            notes.push((path.clone(), ignored, doc));
        }
        let after = match view.projected(&path) {
            Some(_) => readable_link(&view, &path),
            None => id.clone(),
        };
        if let Some(id) = after {
            links_after.entry(id).or_default().push(path.clone());
        }
        if let Some(id) = id {
            links.entry(id).or_default().push(path);
        }
    }
    // Choosing an owner among several notes would be a guess, and an all-day
    // note cannot update its event.
    let must_hold =
        |id: &str, all_day: bool, tracked: bool| links[id].len() > 1 || (all_day && tracked);
    let hold_reason = |id: &str, path: &str| {
        let paths = &links[id];
        // A delete that only has to settle wants the link gone. Without a receipt
        // it changes nothing with the real client, so the links stay. A record that
        // no longer matches its receipt does not show which event that was for.
        let delete = pending.iter().find(|r| {
            sim.live()
                && matches!(sim.receipt(&r.data), Ok(Some(_)))
                && r.data["op"] == "calendarDelete"
                && r.data["googleTaskId"] == id
                && (r.data["calendarId"].as_str())
                    .is_some_and(|c| sim.same_calendar(Some(destination), c))
        });
        let delete = delete.map(|r| format!("Its delete waits as record {}. {DRAIN_VIEW}", r.id()));
        if paths.len() == 1 {
            return all_day_hold(id, path, sim.live(), delete.as_deref());
        }
        let next = match &delete {
            Some(delete) => delete,
            None if sim.live() => LINKS_STAY,
            None if paths.iter().any(|p| elsewhere.contains(p)) => {
                "The notes may name different calendars, so the ID may not mean the same event on each. Leave their links as they are until the person has decided which event belongs to each note"
            }
            None => "Keep its calendarEventId on one note, then run calendar sync --dry-run again",
        };
        naming!(
            paths,
            "event {id} is linked by {}. {next}",
            paths
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(" and ")
        )
    };
    let next = if sim.live() { LINKS_STAY } else { UNLINK };
    for (path, ignored, doc) in notes {
        let id = backref(&doc);
        let calendar = calendar(&doc);
        let other = calendar
            .as_ref()
            .is_some_and(|s| !sim.matches_calendar(s, destination));
        if ignored {
            if !other
                && let Some(id) = id
                && let Err(error) = check_inactive(&doc, &path, sim, &id, next)
            {
                if ledger.0["events"][&id]["calendarId"] == destination
                    && must_hold(&id, all_day(&doc, &path).unwrap_or(false), true)
                {
                    holds
                        .reasons
                        .entry(format!("calendarEvent:{id}"))
                        .or_insert_with(|| hold_reason(&id, &path));
                    live.insert(id);
                } else {
                    ignored_links.insert(id, Reason::of(&error));
                }
            }
            continue;
        }
        if !other && let Some(id) = &id {
            refs.entry(id.clone()).or_insert_with(|| path.clone());
        }
        let entry = id
            .as_ref()
            .map(|id| &ledger.0["events"][id])
            .filter(|v| !v.is_null());
        let skip = other || entry.is_some_and(|e| e["calendarId"] != destination);
        if skip || cancelled(&doc) {
            // Count timed notes without interpreting irrelevant times. Cancelled
            // events remain eligible for the ledger sweep below.
            let timed = ["calendarStart", "calendar_start"].iter().any(|key| {
                doc.field(key).is_some_and(|v| {
                    !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty())
                })
            });
            if timed {
                scanned += 1;
                if skip {
                    actions.push(CalendarAction {
                        rel_path: path,
                        action: "skipForeign",
                        event_id: id,
                        payload: None,
                    });
                }
            }
            continue;
        }
        let all_day = all_day(&doc, &path)?;
        let data = if all_day {
            None
        } else {
            let Some(data) = payload(&doc, &path, sim)
                .with_context(|| naming!([&path], "check calendar fields in {path:?}"))?
            else {
                continue;
            };
            Some(data)
        };
        scanned += 1;
        // Hold before the sweep, which would delete an event no live note claims.
        let held = id
            .as_ref()
            .is_some_and(|id| must_hold(id, all_day, entry.is_some()));
        if all_day {
            actions.push(CalendarAction {
                rel_path: path.clone(),
                action: "skipAllDay",
                event_id: id.clone(),
                payload: None,
            });
        }
        if held {
            let id = id.unwrap();
            holds
                .reasons
                .entry(format!("calendarEvent:{id}"))
                .or_insert_with(|| hold_reason(&id, &path));
            live.insert(id);
            continue;
        }
        let Some(data) = data else { continue };
        // A live backref cancels a queued delete only if no effect was possible.
        // Ignore that delete immediately so this scan can plan the current note.
        // The real client drops no record that nobody reviewed, so there it waits.
        if let Some(event) = id.as_deref().filter(|_| !sim.live()) {
            for record in &pending {
                let r = &record.data;
                if r["op"] == "calendarDelete"
                    && r["googleTaskId"] == event
                    && record.never_sent(sim)
                    && !record.web_action()
                    && ledger.authorize(ws, sim, r, None).is_ok()
                {
                    require_parent(ws, r["taskPath"].as_str().unwrap())?;
                    superseded.insert(record.id().to_owned());
                }
            }
        }
        let action = if busy(&path, id.as_deref(), &superseded) || (id.is_none() && insert_waits) {
            "pending"
        } else if let Some(id) = &id {
            live.insert(id.clone());
            match entry {
                None => "adopt",
                Some(e) if e["payload"] == data => {
                    if e["relPath"] != path {
                        moved.push((id.clone(), path));
                    }
                    unchanged += 1;
                    continue;
                }
                Some(_) => "patch",
            }
        } else {
            "insert"
        };
        actions.push(CalendarAction {
            rel_path: path,
            action,
            event_id: id,
            payload: (action != "pending").then_some(data),
        });
    }
    // Replay checks the notes behind every queued record. Report the same holds
    // here, whether or not those notes qualify for new work.
    for record in replays {
        if superseded.contains(record.id()) {
            continue;
        }
        let r = &record.data;
        // Reread the notes if the scan missed a link.
        let links = unreadable.is_none().then_some(&links_after);
        let checked = after
            .authorize(ws, sim, r, None)
            .and_then(|()| after.validate_note(&view, sim, r, None, links));
        if let Err(error) = checked {
            holds
                .reasons
                .entry(record.id().into())
                .or_insert_with(|| Reason::of(&error));
        }
    }
    let entries: BTreeMap<_, _> = ledger.0["events"].as_object().unwrap().iter().collect();
    // Also the path in the ledger, whatever check holds the delete.
    let kept = |id: &str, path: &str, entry: &Value| {
        naming!(
            [path, entry["relPath"].as_str().unwrap()],
            "event {id:?} of calendar note {path:?} is not deleted, and its ledger entry stays"
        )
    };
    for (id, e) in entries {
        if live.contains(id) {
            continue;
        }
        if e["calendarId"] != destination {
            if !actions.iter().any(|a| a.event_id.as_ref() == Some(id)) {
                actions.push(CalendarAction {
                    rel_path: e["relPath"].as_str().unwrap().into(),
                    action: "skipForeign",
                    event_id: Some(id.clone()),
                    payload: None,
                });
            }
            continue;
        }
        let path = refs
            .get(id)
            .map(String::as_str)
            .unwrap_or(e["relPath"].as_str().unwrap());
        if busy(path, Some(id), &superseded) {
            continue;
        }
        let held = match (ignored_links.get(id), &unreadable) {
            (Some(used), _) if sim.live() => Some(kept(id, path, e).and(used)),
            (None, Some(error)) if sim.live() => Some(
                kept(id, path, e)
                    .map(|reason| {
                        format!("{reason}. A note that cannot be read may still need it: {error}")
                    })
                    .also(error.notes()),
            ),
            (used, unreadable) => used.or(unreadable.as_ref()).cloned(),
        };
        if let Some(reason) = held {
            (holds.reasons).insert(format!("calendarDelete:{id}"), reason);
            continue;
        }
        // With the real client a missing folder holds only this delete, below.
        if !sim.live() {
            require_parent(ws, e["relPath"].as_str().unwrap())?;
        }
        actions.push(CalendarAction {
            rel_path: path.into(),
            action: "delete",
            event_id: Some(id.clone()),
            payload: None,
        });
    }
    // Project all moves on the in-memory ledger before authorizing any insert.
    // An edited note can vacate a path that sorts before its new location.
    for a in &actions {
        if matches!(a.action, "patch" | "delete")
            && let Some(id) = &a.event_id
            && ledger.0["events"][id]["relPath"] != a.rel_path
        {
            moved.push((id.clone(), a.rel_path.clone()));
        }
    }
    if sim.live() {
        // What publishing or the drain would refuse is held here already, so a
        // person reviews only what can be done. The events of a note are looked
        // up in the ledger as it is and as this plan leaves it. An event that is
        // held stays where the first one has it, so the order of the moves does
        // not matter.
        let mut planned = after.clone();
        let adopted = actions.iter().filter(|a| a.action == "adopt");
        let adopted = adopted.filter_map(|a| Some((a.event_id.as_ref()?, &a.rel_path)));
        for (id, path) in adopted.chain(moved.iter().map(|(id, path)| (id, path))) {
            let entry = &mut planned.0["events"][id];
            entry["relPath"] = json!(path);
            entry["calendarId"] = json!(destination);
        }
        // Each change is compared with every entry of both ledgers, so look at
        // the file of each path once.
        let mut current = ledger.clone();
        if !moved.is_empty() || actions.iter().any(|a| a.published()) {
            let entries = [&current, &planned].map(|l| l.0["events"].as_object().unwrap());
            let paths: BTreeSet<_> = (entries.into_iter().flat_map(|events| events.values()))
                .map(|entry| entry["relPath"].as_str().unwrap())
                .collect();
            let known = paths.into_iter().map(|p| (p.to_owned(), ws.note_file(p)));
            current.1 = Arc::new(known.collect());
            planned.1 = current.1.clone();
        }
        let one_event = |path: &str, event: Option<&str>| {
            current.check_only_event(ws, sim, path, destination, event)?;
            planned.check_only_event(&view, sim, path, destination, event)
        };
        let files = match actions.iter().any(|a| a.action == "delete") {
            true => note_files(ws)?,
            false => vec![],
        };
        let check = |a: &CalendarAction| {
            let draft = a.draft(destination, "");
            if a.action == "delete" {
                current.check_delete(ws, sim, &draft, Some((&links, &files)))?;
                planned.check_delete(&view, sim, &draft, Some((&links_after, &files)))?;
                planned.authorize(&view, sim, &draft, None)?;
                planned.validate_note(&view, sim, &draft, None, Some(&links_after))?;
                return Ok(());
            }
            one_event(&a.rel_path, a.event_id.as_deref())?;
            if let Some(id) = &a.event_id {
                ensure!(
                    crate::provider::google_id(id),
                    naming!(
                        [&a.rel_path],
                        "calendar note {:?} links {id:?} as its event, which cannot be a Google ID, so nothing is done for it. Leave the link and the ledger as they are until the person has found the real ID",
                        a.rel_path
                    )
                );
            }
            if a.action == "adopt" {
                return Ok(());
            }
            if let Some(error) = &unreadable {
                bail!(naming!(
                    error.notes(),
                    "no event is inserted or updated while a note cannot be read. {error}"
                ));
            }
            planned.authorize(&view, sim, &draft, None)?;
            planned.validate_note(&view, sim, &draft, None, Some(&links_after))?;
            Ok(())
        };
        actions.retain(|a| {
            let Some(error) = a.published().then(|| check(a)).and_then(Result::err) else {
                return true;
            };
            let error = Reason::of(&error);
            let (key, reason) = match &a.event_id {
                Some(id) if a.action == "delete" => (
                    format!("calendarDelete:{id}"),
                    kept(id, &a.rel_path, &ledger.0["events"][id]).and(&error),
                ),
                Some(id) => (format!("calendarEvent:{id}"), error),
                None => (format!("calendarInsert:{}", a.rel_path), error),
            };
            holds.reasons.insert(key, reason);
            false
        });
        moved.retain(|(id, path)| {
            // The move of an update or a delete goes with it. A note on another
            // calendar can name the same ID, which is another event.
            let of = |a: &CalendarAction| a.published() && a.event_id.as_ref() == Some(id);
            if actions.iter().any(of) {
                return true;
            }
            let key = format!("calendarEvent:{id}");
            let delete = format!("calendarDelete:{id}");
            if [&key, &delete]
                .iter()
                .any(|key| holds.reasons.contains_key(*key))
            {
                return false;
            }
            let Err(error) = one_event(path, Some(id)) else {
                return true;
            };
            unchanged -= 1;
            holds.reasons.insert(key, Reason::of(&error));
            false
        });
    }
    let mut moves = Vec::new();
    for (id, path) in moved {
        let from = &mut ledger.0["events"][&id]["relPath"];
        moves.push(CalendarMove {
            from: from.as_str().unwrap().into(),
            to: path.clone(),
            event_id: id,
        });
        *from = json!(path);
    }
    // With the real client a path counts however it is spelled, which needs a
    // look at each file. Here that is once for the whole plan.
    let taken: Vec<_> = (ledger.0["events"].as_object().unwrap().values())
        .filter(|_| sim.live())
        .map(|entry| ws.note_file(entry["relPath"].as_str().unwrap()))
        .collect();
    actions.retain(|a| {
        if a.action == "insert"
            && (!sim.live() || {
                let note = ws.note_file(&a.rel_path);
                taken.iter().any(|entry| entry.same(&note))
            })
            && let Err(error) = ledger.check_only_event(ws, sim, &a.rel_path, destination, None)
        {
            holds
                .reasons
                .insert(format!("calendarInsert:{}", a.rel_path), Reason::of(&error));
            return false;
        }
        true
    });
    // Only calendar records are planned here. `google drain --dry-run` judges
    // the rest, and a task shown here could look settled or held when it is not.
    for record in records.iter().filter(|r| !r.calendar()) {
        holds.reasons.remove(record.id());
    }
    (holds.claims).over_plan(&view, sim, records, destination, &mut holds.reasons);
    // A preview also runs without the adapter, but no command of a reason does.
    let first = sim.check_adapter().map_or_else(
        |why| format!("{why}. No google drain or google retry runs until that is corrected. "),
        |()| String::new(),
    );
    let count = |kind: &str| actions.iter().filter(|a| a.action == kind).count();
    let counts = json!({
        "scanned": scanned, "unchanged": unchanged, "pending": count("pending"),
        "inserts": count("insert"), "patches": count("patch"), "deletes": count("delete"),
        "adopted": count("adopt"), "skippedForeign": count("skipForeign"),
        "skippedAllDay": count("skipAllDay")
    });
    let published: Vec<_> = actions.iter().filter(|a| a.published()).collect();
    let mut reviewed = serde_json::to_vec(&(destination, published))?;
    if !moves.is_empty() {
        reviewed.extend(serde_json::to_vec(&moves)?);
    }
    if sim.live() {
        reviewed.extend(on_disk);
    }
    let fingerprint = crate::revision(&reviewed);
    Ok(CalendarPlan {
        fingerprint,
        destination: destination.into(),
        dry_run: true,
        actions,
        counts,
        superseded,
        held: (holds.reasons.into_iter())
            .map(|(key, reason)| (key, format!("{first}{reason}")))
            .collect(),
        ledger_changed: !moves.is_empty(),
        moves,
        links,
    })
}

impl Workspace {
    /// `calendar_sync` for MCP. No MCP tool gives an approval, and publishing a
    /// plan with the real client approves every record in it.
    pub fn calendar_sync_fixture(
        &self,
        requested: Option<&str>,
        simulate: bool,
        reviewed: Option<&str>,
    ) -> Result<CalendarPlan> {
        self.sync_calendar(requested, simulate, reviewed, true)
    }

    /// `reviewed` is the fingerprint of the preview a person approved.
    pub fn calendar_sync(
        &self,
        requested: Option<&str>,
        simulate: bool,
        reviewed: Option<&str>,
    ) -> Result<CalendarPlan> {
        self.sync_calendar(requested, simulate, reviewed, false)
    }

    fn sync_calendar(
        &self,
        requested: Option<&str>,
        simulate: bool,
        reviewed: Option<&str>,
        fixture: bool,
    ) -> Result<CalendarPlan> {
        ensure!(
            simulate || reviewed.is_none(),
            "a preview does not check a plan. Leave plan out"
        );
        let sim = Simulation::open(self, simulate)?;
        ensure!(
            !(fixture && simulate && sim.live()),
            "MCP publishes a calendar plan only on an offline fixture, so nothing was queued or changed. With provider: gws a person publishes the plan they reviewed, as \"Publishing a plan\" in docs/live-run.md says"
        );
        let (_, dest) = sim.destination(requested)?;
        // The same bytes for the plan and the comparison, never two readings.
        let read = Ledger::read(self)?;
        let mut ledger = Ledger::parse(self, &read)?;
        let records = self.records()?;
        let claimed = |error| Claims::read(self).refusal(self, &sim, error);
        let mut plan = plan_sync(self, &sim, &mut ledger, &records, dest).map_err(claimed)?;
        if !simulate {
            return Ok(plan);
        }
        if sim.live() {
            // Settling a record can change the plan, so nothing may wait.
            if let Some(waiting) = records.iter().find(|r| r.data["status"] != "synced") {
                bail!(
                    "outbox record {} is not settled, so nothing was queued or changed. Run google drain --dry-run, which shows every record that waits and what it needs. One that only the desktop app (Maru) may settle stays, and no plan is published while it does. Once none waits, review a new calendar sync --dry-run",
                    waiting.id()
                );
            }
            ensure!(
                reviewed.is_some(),
                "with provider: gws only a plan that a person reviewed is published, so nothing was queued or changed. Run calendar sync --dry-run, review it, then pass its fingerprint with --plan"
            );
        }
        if let Some(reviewed) = reviewed {
            ensure!(
                reviewed == plan.fingerprint,
                "the plan is no longer the one you reviewed, so nothing was queued. Run calendar sync --dry-run again, review it and pass its new fingerprint with --plan"
            );
        }
        plan.dry_run = false;
        let now = Utc::now().to_rfc3339();
        let mut queue = Vec::new();
        let mut ledger_changed = plan.ledger_changed;
        for a in &plan.actions {
            if !a.published() {
                continue;
            }
            if a.action == "adopt" {
                ledger.bind(
                    a.event_id.as_deref().unwrap(),
                    &a.rel_path,
                    dest,
                    a.payload.as_ref().unwrap(),
                );
                ledger_changed = true;
                continue;
            }
            let mut record = a.draft(dest, &now);
            ledger
                .authorize(self, &sim, &record, None)
                .and_then(|()| ledger.validate_note(self, &sim, &record, None, Some(&plan.links)))
                .map_err(claimed)?;
            if sim.live() {
                // The person approved exactly this plan, so also its records.
                record[SEND_APPROVAL] = json!({
                    "intent": crate::simulation::intent(&record),
                    "approvedAt": now,
                    "plan": plan.fingerprint,
                });
            }
            queue.push(record);
        }
        // The scan and every draft were validated under the same workspace lock.
        // An editor does not take it. So look before the first change, and once more
        // right before the ledger is replaced.
        if ledger_changed {
            Ledger::check_read(self, &read)?;
        }
        for record in &records {
            if plan.superseded.contains(record.id()) {
                record.discard_unsent(self)?;
            }
        }
        if ledger_changed {
            ledger.publish(self, &read)?;
        }
        for record in queue {
            self.enqueue(&record)?;
        }
        Ok(plan)
    }
}

// Another program writes the ledger before each reading of a publication in turn.
// What it wrote is still there afterwards, and a refusal queues nothing. It can
// also move the file away for a moment and put it back, as editors do.
#[test]
fn a_publication_keeps_what_another_program_writes_to_the_ledger() {
    use crate::outbox::clock::ON_READ;
    use std::{cell::Cell, rc::Rc};
    const DEST: &str = "team@example.com";
    let timed =
        |link: &str| format!("---\ntitle: A\ncalendarStart: '2026-07-21T10:00:00Z'\n{link}---\n");
    let values = json!({"summary":"A","startIso":"2026-07-21T19:00:00+09:00",
        "endIso":"2026-07-21T20:00:00+09:00","timeZone":"Asia/Seoul"});
    let entry = |path: &str| json!({"calendarId":DEST,"relPath":path,"payload":values});
    let mut moved = json!({"schema":1,"events":{"evt":entry("tasks/active/old.md"),
        "two":entry("tasks/active/two.md"),"far":entry("tasks/active/far.md")}});
    moved["events"]["far"]["calendarId"] = json!("other@example.com");
    // With and without the real client: a move, an event that the ledger does not
    // have yet, and on the fixture a delete that the plan drops.
    for (live, ledger, dropped, change) in [
        (true, Some(&moved), false, "edit"),
        (false, Some(&moved), false, "edit"),
        (false, Some(&moved), true, "edit"),
        (true, None, false, "edit"),
        (false, None, false, "edit"),
        (true, Some(&moved), false, "aside"),
        (false, Some(&moved), false, "aside"),
        // Only the bytes differ, not what they say.
        (true, Some(&moved), false, "space"),
        (false, Some(&moved), false, "space"),
        (false, Some(&moved), true, "space"),
    ] {
        let (aside, space) = (change == "aside", change == "space");
        let (mut refused, mut published, mut kept) = (0, 0, 0);
        for at in 1.. {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for name in [".maru/today/outbox", "tasks/active", "calendar"] {
                fs::create_dir_all(root.join(name)).unwrap();
            }
            fs::write(root.join(".maru/atask.lock"), "").unwrap();
            let mut config = json!({"task_management":{"gws_binary":"fake-gws",
                "timezone":"Asia/Seoul","google":{"calendar":{"default_calendar":"team",
                    "calendars":{"team":{"id":DEST}}}}}});
            if live {
                config["task_management"]["provider"] = json!("gws");
                config["task_management"]["gws_binary"] = json!(std::env::current_exe().unwrap());
            } else {
                let state = json!({"schema":"atask.fake.v1","calls":[]});
                fs::write(root.join("atask-fixture.json"), state.to_string()).unwrap();
            }
            fs::write(root.join("workspace.config.yaml"), config.to_string()).unwrap();
            fs::write(root.join("tasks/active/new.md"), timed("")).unwrap();
            for (path, id) in [("a", "evt"), ("two", "two"), ("far", "far")] {
                let link = format!("calendarEventId: {id}\n");
                fs::write(root.join(format!("tasks/active/{path}.md")), timed(&link)).unwrap();
            }
            let file = root.join(LEDGER);
            if let Some(ledger) = ledger {
                fs::write(&file, ledger.to_string()).unwrap();
            }
            if dropped {
                let record = json!({"id":"d","op":"calendarDelete","googleTaskId":"two",
                    "taskPath":"tasks/active/two.md","calendarId":DEST,"status":"ready","attempts":0});
                fs::write(root.join(".maru/today/outbox/d.json"), record.to_string()).unwrap();
            }
            let ws = Workspace::open_fixture(root).unwrap();
            let plan = ws.calendar_sync(None, false, None).unwrap();
            assert_eq!(plan.superseded.contains("d"), dropped);
            let fired = Rc::new(Cell::new(false));
            let (fire, path, mut reads) = (fired.clone(), file.clone(), 0);
            let (away, back) = (root.join("away"), root.join("away"));
            ON_READ.set(Some(Box::new(move || {
                reads += 1;
                if aside {
                    if reads == at {
                        fs::rename(&path, &away).unwrap();
                        fire.set(true);
                    } else if away.exists() {
                        fs::rename(&away, &path).unwrap();
                    }
                } else if reads == at && space {
                    let raw = fs::read_to_string(&path).unwrap();
                    fs::write(&path, raw + "\n ").unwrap();
                    fire.set(true);
                } else if reads == at {
                    let mut now: Value = match fs::read(&path) {
                        Ok(raw) => serde_json::from_slice(&raw).unwrap(),
                        Err(_) => json!({"schema":1,"events":{}}),
                    };
                    now["mark"] = json!("kept");
                    fs::write(&path, now.to_string()).unwrap();
                    fire.set(true);
                }
            })));
            // The fixture also publishes a plan that nobody reviewed.
            let reviewed = live.then_some(plan.fingerprint.as_str());
            let result = ws.calendar_sync(None, true, reviewed);
            ON_READ.set(None);
            let what = format!("live {live}, dropped {dropped}, {change}, reading {at}");
            if back.exists() {
                assert!(!file.exists(), "{what}");
                fs::rename(&back, &file).unwrap();
            }
            let raw = fs::read_to_string(&file).unwrap();
            let now: Value = serde_json::from_str(&raw).unwrap();
            let edited = fired.get() && change == "edit";
            assert_eq!(now["mark"] == "kept", edited, "{what}");
            if ledger.is_some() {
                let far = &now["events"]["far"];
                assert_eq!(far, &moved["events"]["far"], "{what}");
            }
            let records = ws.records().unwrap();
            let queued = records.iter().filter(|r| r.id() != "d").count();
            let path = &now["events"]["evt"]["relPath"];
            match result {
                Ok(_) => {
                    assert_eq!((path, queued), (&json!("tasks/active/a.md"), 1), "{what}");
                    published += 1;
                }
                Err(error) => {
                    let error = error.to_string();
                    assert!(fired.get(), "{what}: {error}");
                    // The real client also refuses the plan of another ledger.
                    let late = error.starts_with("another program changed");
                    let other = live && !space && error.contains("no longer the one");
                    assert!(late || other, "{what}: {error}");
                    if space {
                        assert_eq!(raw, format!("{moved}\n "), "{what}");
                    }
                    assert!(path != "tasks/active/a.md" && queued == 0, "{what}");
                    refused += usize::from(late);
                    kept += usize::from(late && records.iter().any(|r| r.id() == "d"));
                }
            }
            if !fired.get() {
                break;
            }
        }
        let least = if aside { 0 } else { 5 };
        assert!(refused > least && published > 1, "{refused} {published}");
        // Only a change after the first look finds the dropped record gone.
        assert_eq!(kept, if dropped { refused - 2 } else { 0 });
    }
}

// Issue #94: a path in the ledger can be the short 8.3 name of the file that the
// scan finds under its long one. The volume makes that name.
#[cfg(windows)]
#[test]
fn a_claim_is_found_under_the_short_name_of_its_note() {
    const DEST: &str = "team@example.com";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let notes = root.join("tasks/active");
    for name in [".maru/today", ".maru/task-execution", "tasks/active"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    fs::write(root.join(".maru/atask.lock"), "").unwrap();
    fs::write(root.join(".maru/task-execution/t1.json"), "{}").unwrap();
    let config = json!({"task_management":{"provider":"gws",
        "gws_binary":std::env::current_exe().unwrap(),"timezone":"Asia/Seoul",
        "google":{"calendar":{"default_calendar":"team","calendars":{"team":{"id":DEST}}}}}});
    fs::write(root.join("workspace.config.yaml"), config.to_string()).unwrap();
    let note = "---\ntaskId: t1\ntitle: T\ncalendarStart: '2026-07-21T10:00:00Z'\ncalendarEventId: kept\n---\n";
    fs::write(notes.join("a-rather-long-name.md"), note).unwrap();
    let out = std::process::Command::new("cmd")
        .args([
            "/D", "/C", "for", "%I", "in", "(*.md)", "do", "@echo", "%~snxI",
        ])
        .current_dir(&notes)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let short = String::from_utf8(out.stdout).unwrap().trim().to_lowercase();
    if short == "a-rather-long-name.md" {
        eprintln!("this volume makes no short names");
        return;
    }
    let same = |name: &str| fs::canonicalize(notes.join(name)).unwrap();
    assert!(
        !short.is_empty() && same(&short) == same("a-rather-long-name.md"),
        "{short:?}"
    );
    let entry = json!({"calendarId":DEST,"relPath":format!("tasks/active/{short}"),
        "payload":{},"syncedAt":"2026-07-20T00:00:00Z"});
    let ledger = json!({"schema":1,"events":{"kept":entry,"other":entry}});
    fs::write(root.join(LEDGER), ledger.to_string()).unwrap();
    let ws = Workspace::open_fixture(root).unwrap();
    let plan = ws.calendar_sync(None, false, None).unwrap();
    let why = &plan.held["calendarDelete:other"];
    assert!(why.contains("desktop execution claim"), "{why}");
}

#[cfg(unix)]
#[test]
fn a_ledger_that_cannot_be_read_says_what_to_check() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(LEDGER);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(dir.path().join("atask-fixture.json"), "{}").unwrap();
    fs::write(&file, r#"{"schema":1,"events":{}}"#).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&file).is_ok() {
        return; // root reads every file
    }
    let ws = Workspace::open_fixture(dir.path()).unwrap();
    for error in [
        Ledger::load(&ws).err().unwrap(),
        Ledger::check_read(&ws, &None).unwrap_err(),
    ] {
        let error = format!("{error:#}");
        assert!(
            error.contains("Check calendar-sync.json permissions"),
            "{error}"
        );
    }
}

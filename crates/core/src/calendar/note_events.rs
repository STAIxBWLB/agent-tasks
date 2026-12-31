//! What a person decides about the events that the ledger and the link give to
//! one note. It changes only the note and the ledger and makes no call.
//!
//! Only a note in a simple state is settled. `NoteEvents::read` holds every other
//! one, so that nothing in the outbox and no other note can change what the next
//! plan does with a statement.
use super::*;

struct Event {
    id: String,
    /// Null for an event that only the note names.
    entry: Value,
    /// Where the event is, as `Simulation::calendar_id` gives it.
    calendar: String,
    linked: bool,
    /// Why the event cannot stay with this note, if a plan would delete or hold it.
    no_keep: Option<String>,
    /// Why no plan can show its delete, even after the ledger has released it.
    no_delete: Option<String>,
    /// No other event can stay, and one has to.
    only: bool,
}

impl Event {
    /// The rest of a refusal of `--keep` or `--delete`.
    fn left(&self) -> &str {
        match (&self.no_keep, &self.no_delete) {
            _ if self.only => "kept",
            (None, _) => "kept or forgotten",
            (_, None) => "deleted or forgotten",
            _ => "forgotten",
        }
    }
}

/// One reading of a note and its events, for the view and for the statement.
struct NoteEvents {
    path: String,
    doc: Option<Document>,
    ledger: Ledger,
    events: Vec<Event>,
    shown: Value,
    /// The fingerprint of all that a statement depends on.
    state: String,
    held: Vec<String>,
    /// Whether the next plan leaves one of the events with the note if it stays.
    can_stay: bool,
}

impl NoteEvents {
    fn read(ws: &Workspace, sim: &Simulation, note: &str) -> Result<Self> {
        let there = ws.fixture_note(note)?.try_exists()?;
        let ledger = Ledger::load(ws)?;
        let (_, dest) = sim.destination(None)?;
        let file = ws.identity(note);
        let ignore = Ignore::load(ws)?;
        let mut own = None;
        let mut links: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in all_note_paths(ws)? {
            let doc = read_note(ws, &path)?;
            if ws.identity(&path) == file {
                own = Some((path, doc));
            } else if let Some(id) = backref(&doc) {
                links.entry(id).or_default().push(path);
            }
        }
        ensure!(
            own.is_some() || !there,
            "{note:?} is not a note file, so nothing says which events it has"
        );
        let (path, doc) = match own {
            Some((path, doc)) => (path, Some(doc)),
            None => (note.to_owned(), None),
        };
        let link = doc.as_ref().and_then(backref);
        let named = doc.as_ref().and_then(calendar);
        // No statement changes the calendar of the note, so an event stays only
        // if both are on the default one.
        let here = sim.calendar_id(named.as_deref().unwrap_or(dest), false);
        let no_event = match &doc {
            None => Some(format!("there is no note at {path:?}")),
            Some(_) if here != sim.calendar_id(dest, true) => Some(format!(
                "the note names calendar {:?}, and only an event of the default calendar {dest:?} is kept",
                named.as_deref().unwrap_or(dest)
            )),
            Some(_) => None,
        };

        // The entries of a note that moved are at the path of its linked event.
        let mut files = vec![file];
        let old = link.as_ref().map(|id| &ledger.0["events"][id]["relPath"]);
        if let Some(old) = old.and_then(Value::as_str)
            && !ws.checked(old)?.try_exists()?
        {
            files.push(ws.identity(old));
        }
        let mut events = Vec::new();
        let mut held = Vec::new();
        let unlisted = link.iter().filter(|id| !ledger.owns(id));
        let entries = ledger.0["events"].as_object().unwrap().iter();
        for (id, entry) in entries.chain(unlisted.map(|id| (id, &Value::Null))) {
            let linked = link.as_ref() == Some(id);
            let rel_path = entry["relPath"].as_str();
            if !linked && !rel_path.is_some_and(|p| files.contains(&ws.identity(p))) {
                continue;
            }
            let on = entry["calendarId"].as_str();
            if let Some(others) = links.get(id) {
                held.push(format!(
                    "event {id:?} is also linked by {others:?}, and nothing here decides which note it belongs to. Leave the links and the ledger as they are"
                ));
            }
            // Without an entry only the note says where the event is.
            let at = on.unwrap_or(&here);
            if sim.names_another(at) {
                held.push(format!(
                    "event {id:?} is on calendar {at:?}, and workspace.config.yaml uses that name as the key of another calendar, so nothing here can tell the two apart. Leave the note and the ledger as they are"
                ));
            }
            // The ledger has one entry for an ID, and a statement names only IDs.
            // The same name can stand for another calendar in a note than in the ledger.
            if linked
                && let (Some(name), Some(on)) = (named.as_deref(), on)
                && !sim.same_calendar(Some(name), on)
            {
                held.push(format!(
                    "the note at {path:?} links event {id:?} on calendar {:?}, and the ledger has that ID on calendar {:?}. These are two events, and nothing here can tell them apart, so the note stays as it is. Leave its fields and the ledger as they are",
                    sim.calendar_id(name, false),
                    sim.calendar_id(on, true)
                ));
            }
            let elsewhere = (on.is_some() && !on_destination(entry, dest)).then(|| {
                format!(
                    "the ledger has it on calendar {}, and only an event of the default calendar {dest:?} is kept or deleted",
                    entry["calendarId"]
                )
            });
            let no_entry = "the ledger has no entry for it, so nothing shows that atask made it";
            events.push(Event {
                id: id.clone(),
                entry: entry.clone(),
                calendar: on.map_or_else(|| here.clone(), |on| sim.calendar_id(on, true)),
                linked,
                no_keep: no_event.clone().or_else(|| elsewhere.clone()),
                no_delete: elsewhere.or_else(|| on.is_none().then(|| no_entry.into())),
                only: false,
            });
        }
        if events.is_empty() {
            held.push(format!(
                "the ledger has no event for {path:?}, and the note links none. Check the path of the note"
            ));
        }
        if let Some(Err(claim)) = doc.as_ref().map(|doc| ws.ensure_unclaimed(doc)) {
            held.push(claim.to_string());
        }
        // Without its folder nothing shows that the note was removed.
        if doc.is_none()
            && let Err(error) = require_parent(ws, &path)
        {
            held.push(format!("{error:#}"));
        }
        if ignore.matches(&path) {
            held.push(format!(
                "an ignore rule covers {path:?}, so no plan reads which event it has. Check .maruignore and .anchorignore"
            ));
        }
        // A plan holds the event of an all-day note. Fields that cannot be read
        // stop the trial plan in `offer`, if they matter.
        let day = |doc: &Document| !cancelled(doc) && all_day(doc, &path).unwrap_or(false);
        if doc.as_ref().is_some_and(day) {
            held.push(format!(
                "the note at {path:?} has only a date, and every plan holds the event of an all-day note. Give it a time first, if it is meant to have one"
            ));
        }
        let ids: Vec<_> = events.iter().map(|e| e.id.as_str()).collect();
        held.extend(ws.unsettled_for(sim, &ledger, &ids, &files)?);
        let mut seen = Self {
            path,
            doc,
            ledger,
            events,
            shown: Value::Null,
            state: String::new(),
            held,
            can_stay: false,
        };
        seen.offer(ws, sim)?;
        let claims = Claims::read(ws);
        for reason in &mut seen.held {
            *reason = format!("{:#}", claims.refusal(anyhow::anyhow!("{reason}")));
        }

        let rows: Vec<_> = (seen.events.iter())
            .map(|e| {
                json!({
                    "eventId": e.id, "linked": e.linked, "keepable": e.no_keep.is_none(),
                    "deletable": e.no_delete.is_none(), "entry": e.entry
                })
            })
            .collect();
        seen.shown = json!({
            "note": seen.path, "exists": seen.doc.is_some(), "link": link, "calendarId": named,
            "destination": dest, "events": rows
        });
        // Any edit of the note can change what a plan does with these events, and
        // the settings what a name in it stands for.
        let calendars: Vec<_> = seen.events.iter().map(|e| &e.calendar).collect();
        let on = named.as_deref().map(|name| sim.calendar_id(name, false));
        let text = seen.doc.as_ref().map(Document::raw);
        seen.state = crate::revision(&serde_json::to_vec(&(&seen.shown, text, on, calendars))?);
        Ok(seen)
    }

    /// Find out what can be offered for each event: what some whole statement can
    /// say. If no statement passes, that holds the note.
    // ponytail: a plan for each pair of events at most, and each reads every
    // note. Share the scan if notes ever have more than a few events.
    fn offer(&mut self, ws: &Workspace, sim: &Simulation) -> Result<()> {
        let records = ws.records()?;
        let all: Vec<_> = self.events.iter().map(|e| e.id.clone()).collect();
        // The events that a statement does not name otherwise are forgotten.
        let rest = |keep: Option<&str>, delete: &[String]| -> Vec<String> {
            let said = |id: &&String| keep == Some(id.as_str()) || delete.contains(id);
            all.iter().filter(|id| !said(id)).cloned().collect()
        };
        for (i, id) in all.iter().enumerate() {
            if self.events[i].no_keep.is_none() {
                let id = Some(id.as_str());
                let kept = self.outcome(ws, sim, &records, id, &[], &rest(id, &[]));
                self.events[i].no_keep = kept.err().map(|error| format!("{error:#}"));
            }
        }
        let stay = self.events.iter().filter(|e| e.no_keep.is_none());
        let stay: Vec<_> = stay.map(|e| e.id.clone()).collect();
        self.can_stay = !stay.is_empty();

        let choice = |seen: &Self, keep: Option<&str>, delete: &[String]| {
            seen.statement(ws, sim, &records, keep, delete, &rest(keep, delete))
                .err()
                .map(|error| format!("{error:#}"))
        };
        let none = choice(self, None, &[]);
        let kept: Vec<_> = stay.iter().map(|id| choice(self, Some(id), &[])).collect();
        for (i, id) in all.iter().enumerate() {
            if self.events[i].no_delete.is_none() {
                let gone = std::slice::from_ref(id);
                let mut why = choice(self, None, gone);
                // Beside an event that stays, the delete can pass or be a part of
                // what was already stated.
                for other in stay.iter().filter(|other| *other != id) {
                    if why.is_some() {
                        why = choice(self, Some(other), gone);
                    }
                }
                self.events[i].no_delete = why;
            }
        }
        // If an event can stay, its reason is that nothing is left to state.
        let refused = kept.iter().chain([&none]).all(Option::is_some);
        if refused && self.held.is_empty() && self.events.iter().all(|e| e.no_delete.is_some()) {
            self.held
                .extend(kept.into_iter().chain([none]).flatten().next());
        }
        // Nothing but --keep passes for it, so its refusal says no more than that.
        if let [only] = &stay[..]
            && (self.outcome(ws, sim, &records, None, &[], &all)).is_ok_and(|(.., asks)| asks)
        {
            let mut events = self.events.iter_mut();
            let only = events.find(|e| e.id == *only).unwrap();
            only.no_delete = Some("no other can stay, and one event has to stay".into());
            only.only = true;
        }
        Ok(())
    }

    /// `apply`, refused unless the next plan does what the statement says. The
    /// last value says whether that plan asks for a new event for the note.
    fn outcome(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        records: &[Record],
        keep: Option<&str>,
        delete: &[String],
        forget: &[String],
    ) -> Result<(Option<NoteEdit>, Ledger, bool)> {
        let (edit, next) = self.apply(keep, delete, forget)?;
        let mut view = ws.replay(true);
        if let Some((path, raw, text)) = edit.clone() {
            view.write_note(path, &raw, text, "")?;
        }
        let (_, dest) = sim.destination(None)?;
        let plan = plan_sync(&view, sim, &mut next.clone(), records, dest)?;
        let path = &self.path;
        let lists = |id: &str| {
            let mut actions = plan.actions.iter();
            actions.any(|a| a.action == "delete" && a.event_id.as_deref() == Some(id))
        };
        let unheld = |key: String| {
            let why = plan.held.get(&key);
            why.map_or(Ok(()), |why| {
                Err(anyhow::anyhow!("the next plan would hold it: {why}"))
            })
        };
        if let Some(id) = keep {
            ensure!(
                !lists(id),
                "the note at {path:?} is cancelled or has no time, so the next plan would delete it"
            );
            unheld(format!("calendarEvent:{id}"))?;
        }
        for id in delete {
            unheld(format!("calendarDelete:{id}"))?;
            ensure!(lists(id), "the next plan would not list its delete");
        }
        ensure!(
            !plan.held.contains_key(&format!("calendarInsert:{path}")),
            "the next plan would still hold a new event for the note at {path:?}, because an event at its path does not leave it. calendar sync --dry-run shows why"
        );
        let asks = (plan.actions.iter()).any(|a| a.rel_path == *path && a.action == "insert");
        Ok((edit, next, asks))
    }

    /// `outcome` with the checks that need the whole statement. The view offers
    /// and a statement is taken by this alone, after `offer` has set `can_stay`.
    fn statement(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        records: &[Record],
        keep: Option<&str>,
        delete: &[String],
        forget: &[String],
    ) -> Result<(Option<NoteEdit>, Ledger)> {
        let (edit, next, asks) = self.outcome(ws, sim, records, keep, delete, forget)?;
        ensure!(
            keep.is_some() || !asks || !self.can_stay,
            "the note at {:?} has an event that can stay, and the next plan would ask for a new one, so one event has to stay. Name it with --keep",
            self.path
        );
        ensure!(
            edit.is_some() || next.0 != self.ledger.0,
            "the note and the ledger already say this, so no further statement is needed. Run calendar sync --dry-run to see what the next plan does"
        );
        Ok((edit, next))
    }

    /// The statement names every event once, and says for each only what atask
    /// can do.
    fn check(&self, keep: Option<&str>, delete: &[String], forget: &[String]) -> Result<()> {
        let mut named: Vec<_> = (keep.into_iter())
            .chain(delete.iter().map(String::as_str))
            .chain(forget.iter().map(String::as_str))
            .collect();
        named.sort_unstable();
        let mut events: Vec<_> = self.events.iter().map(|e| e.id.as_str()).collect();
        events.sort_unstable();
        ensure!(
            named == events,
            "the statement names {named:?}, and it has to name each event of the note exactly once: {events:?}"
        );
        for e in &self.events {
            if keep == Some(e.id.as_str())
                && let Some(why) = &e.no_keep
            {
                let (id, path) = (&e.id, &self.path);
                bail!(
                    "event {id:?} cannot stay with {path:?}: {why}. As it is, it can only be {}",
                    e.left()
                );
            }
            if delete.contains(&e.id)
                && let Some(why) = &e.no_delete
            {
                let id = &e.id;
                bail!(
                    "event {id:?} cannot be deleted from here: {why}. As it is, it can only be {}",
                    e.left()
                );
            }
        }
        Ok(())
    }

    /// The ledger with every event at the path that the note has now. Only the
    /// link leads to the entries of a note that moved, and a statement changes it.
    fn gathered(&self) -> Ledger {
        let mut ledger = self.ledger.clone();
        if self.doc.is_some() {
            for e in self.events.iter().filter(|e| !e.entry.is_null()) {
                ledger.0["events"][&e.id]["relPath"] = json!(self.path);
            }
        }
        ledger
    }

    /// The note and the ledger as the statement wants them.
    fn apply(
        &self,
        keep: Option<&str>,
        delete: &[String],
        forget: &[String],
    ) -> Result<(Option<NoteEdit>, Ledger)> {
        let mut next = self.gathered();
        let entries = next.0["events"].as_object_mut().unwrap();
        for id in forget {
            entries.remove(id);
        }
        for id in delete {
            let entry = &mut entries[id];
            if !marked(entry) {
                entry[RELEASED] = json!(Utc::now().to_rfc3339());
            }
        }
        if let Some(entry) = keep.and_then(|id| entries.get_mut(id)) {
            move_entry(entry, &self.path);
        }
        let Some(mut doc) = self.doc.clone() else {
            return Ok((None, next));
        };
        let raw = doc.raw().to_owned();
        if backref(&doc).as_deref() != keep {
            doc.patch("calendar_event_id", None)?;
            doc.patch("calendarEventId", keep)?;
        }
        ensure!(
            backref(&doc).as_deref() == keep,
            "the link of the note at {:?} cannot be changed",
            self.path
        );
        let text = doc.raw().to_owned();
        Ok(((raw != text).then(|| (self.path.clone(), raw, text)), next))
    }

    /// Write what `outcome` checked. A program without the lock of the workspace
    /// can still change a file between a comparison and the write after it.
    fn write(&self, ws: &Workspace, edit: Option<NoteEdit>, next: &Ledger) -> Result<()> {
        // A file can be replaced although its write reports an error, so no text
        // says that nothing was changed from the first write on.
        const PARTLY: &str = "the statement may have been carried out in part. Publish no plan before you have run calendar settle with --dry-run again and stated what is still missing";
        // As text, because `Value` ignores the order of the entries.
        let text = |ledger: &Ledger| ledger.0.to_string();
        let unchanged = |ledger: &Ledger| -> Result<()> {
            ensure!(
                text(&Ledger::load(ws)?) == text(ledger),
                "the ledger changed while the note was settled. Run calendar settle with --dry-run again"
            );
            Ok(())
        };
        let before = || {
            unchanged(&self.ledger)?;
            let file = ws.fixture_note(&self.path)?;
            let text = file
                .try_exists()?
                .then(|| fs::read_to_string(file))
                .transpose()?;
            ensure!(
                text.as_deref() == self.doc.as_ref().map(Document::raw),
                "the note changed while it was settled. Run calendar settle with --dry-run again"
            );
            Ok(())
        };
        before().context("nothing was changed")?;
        // The note comes before the decision in the ledger. Until that follows,
        // every event still has its entry at the path of the note, so no plan
        // inserts one beside the event that stays. If none stays, a plan can
        // already ask for the new event that the decision leads to.
        if let Some((path, raw, text)) = edit {
            let gathered = self.gathered();
            if gathered.0 != self.ledger.0 {
                gathered.save(ws).context(PARTLY)?;
            }
            (ws.replay(false))
                .write_note(path, &raw, text, "the note changed while it was settled")
                .context(PARTLY)?;
            unchanged(&gathered).context(PARTLY)?;
        }
        next.save(ws).context(PARTLY)
    }
}

impl Workspace {
    /// The events that the ledger and the link give to a note, with the
    /// fingerprint that a statement about them needs, or what holds it.
    pub fn note_events(&self, note: &str) -> Result<Value> {
        let sim = Simulation::open(self, false)?;
        let seen = NoteEvents::read(self, &sim, note)
            .map_err(|error| Claims::read(self).refusal(error))?;
        let mut view = seen.shown.clone();
        if seen.held.is_empty() {
            view["state"] = json!(seen.state);
        } else {
            view["held"] = json!(seen.held);
        }
        Ok(view)
    }

    /// Settle the events of a note as a person states it: which one stays, which
    /// ones the next plan deletes, and which ones stay at the provider without
    /// an entry. `state` is the fingerprint that `note_events` showed.
    pub fn settle_note_events(
        &self,
        note: &str,
        keep: Option<&str>,
        delete: &[String],
        forget: &[String],
        state: &str,
    ) -> Result<Value> {
        let refused = |error| {
            Claims::read(self)
                .refusal(error)
                .context("nothing was changed")
        };
        let sim = Simulation::open(self, true).map_err(refused)?;
        let seen = NoteEvents::read(self, &sim, note).map_err(refused)?;
        if let Some(reason) = seen.held.first() {
            return Err(refused(anyhow::anyhow!(
                "{}. Run calendar settle with --dry-run to see what holds the note, and again after each change, because one reason can hide the next",
                reason.trim_end_matches('.')
            )));
        }
        ensure!(
            seen.state == state,
            "nothing was changed: the note or its events are no longer as you reviewed them. Run calendar settle with --dry-run again and pass its new state"
        );
        let plan = || {
            seen.check(keep, delete, forget)?;
            let records = self.records()?;
            seen.statement(self, &sim, &records, keep, delete, forget)
        };
        let (edit, next) = plan().map_err(refused)?;
        seen.write(self, edit, &next)?;
        Ok(json!({
            "settled": seen.path, "kept": keep, "toDelete": delete, "forgotten": forget
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "tasks/a.md";

    /// What `read` saw, and the statement that a test writes after a change.
    fn reviewed(ws: &Workspace, text: Option<&str>) -> NoteEvents {
        NoteEvents {
            path: NOTE.into(),
            doc: text.map(|text| Document::parse(text).unwrap()),
            ledger: Ledger::load(ws).unwrap(),
            events: Vec::new(),
            shown: Value::Null,
            state: String::new(),
            held: Vec::new(),
            can_stay: false,
        }
    }

    // Another program does not have to take the lock of the workspace, so a file
    // can change between the check of a statement and its first write.
    #[test]
    fn a_change_after_the_check_is_not_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["tasks", ".maru/today"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("atask-fixture.json"), "{}").unwrap();
        let ws = Workspace::open_fixture(root).unwrap();
        let old = "---\ncalendarEventId: evt-a\n---\n";
        let new = "---\ncalendarEventId: evt-b\n---\n";
        let edit = || Some((NOTE.to_owned(), old.to_owned(), new.to_owned()));
        let entry = |title: &str| {
            json!({"schema": 1, "events": {"evt-a": {
                "calendarId": "team", "relPath": NOTE, "payload": {"summary": title}
            }}})
        };
        let next = Ledger(entry("next"));
        let (note, ledger) = (root.join(NOTE), root.join(LEDGER));
        let start = |text: Option<&str>| {
            fs::write(&ledger, entry("old").to_string()).unwrap();
            fs::write(&note, text.unwrap_or_default()).unwrap();
            if text.is_none() {
                fs::remove_file(&note).unwrap();
            }
            reviewed(&ws, text)
        };
        let refused = |seen: &NoteEvents, edit: Option<NoteEdit>, what: &str| {
            let read = || (fs::read(&note).ok(), fs::read(&ledger).unwrap());
            let before = read();
            let error = format!("{:#}", seen.write(&ws, edit, &next).unwrap_err());
            assert!(error.starts_with("nothing was changed: "), "{error}");
            assert!(error.contains(what), "{error}");
            assert_eq!(read(), before);
        };

        for edit in [edit(), None] {
            let seen = start(Some(old));
            fs::write(&note, format!("{old}more\n")).unwrap();
            refused(&seen, edit.clone(), "the note changed");
            let seen = start(Some(old));
            fs::remove_file(&note).unwrap();
            refused(&seen, edit.clone(), "the note changed");
            let seen = start(Some(old));
            fs::write(&ledger, entry("other").to_string()).unwrap();
            refused(&seen, edit.clone(), "the ledger changed");
            // Only the order of the entries is another one.
            let pair = |ids: [&str; 2]| {
                let events: serde_json::Map<_, _> = (ids.iter())
                    .map(|id| (id.to_string(), entry("old")["events"]["evt-a"].clone()))
                    .collect();
                json!({"schema": 1, "events": events}).to_string()
            };
            fs::write(&ledger, pair(["evt-a", "evt-b"])).unwrap();
            let seen = reviewed(&ws, Some(old));
            fs::write(&ledger, pair(["evt-b", "evt-a"])).unwrap();
            refused(&seen, edit, "the ledger changed");
        }
        let seen = start(None);
        fs::write(&note, old).unwrap();
        refused(&seen, None, "the note changed");

        start(Some(old)).write(&ws, edit(), &next).unwrap();
        assert_eq!(fs::read_to_string(&note).unwrap(), new);
        assert_eq!(Ledger::load(&ws).unwrap().0, next.0);
    }
}

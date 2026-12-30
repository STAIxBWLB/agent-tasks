//! What a person decides about the events that the ledger and the link give to
//! one note. It changes only the note and the ledger and makes no call.
use super::*;

struct Event {
    id: String,
    /// Null for an event that only the note names.
    entry: Value,
    /// Where the event is, as `Simulation::calendar_id` gives it.
    calendar: String,
    linked: bool,
    /// Other notes that link it. If this note does not, none of them is active,
    /// so a plan would delete the event for all they say.
    linked_by: Vec<String>,
    /// Whether the next plan shows its delete once the ledger releases it.
    deletable: bool,
    on_default: bool,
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
}

impl NoteEvents {
    fn read(ws: &Workspace, sim: &Simulation, note: &str) -> Result<Self> {
        let there = ws.fixture_note(note)?.try_exists()?;
        let ledger = Ledger::load(ws)?;
        let (_, dest) = sim.destination(None)?;
        let file = ws.identity(note);
        let mut own = None;
        let mut links = Vec::new();
        for path in all_note_paths(ws)? {
            let doc = read_note(ws, &path)?;
            if ws.identity(&path) == file {
                own = Some((path, doc));
            } else if let Some(id) = backref(&doc) {
                let active = check_inactive(&doc, &path, sim, &id, UNLINK).is_err();
                links.push((id, calendar(&doc), path, active));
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

        // The entries of a note that moved are at the path of its linked event.
        let mut files = vec![file];
        let old = link.as_ref().map(|id| &ledger.0["events"][id]["relPath"]);
        if let Some(old) = old.and_then(Value::as_str)
            && !ws.checked(old)?.try_exists()?
        {
            files.push(ws.identity(old));
        }
        // A note that names no calendar may mean the one of the entry.
        let same = |note: Option<&str>, calendar: &str| {
            note.is_none_or(|c| {
                sim.same_calendar(Some(c), calendar) || sim.matches_calendar(c, calendar)
            })
        };
        let others = |id: &str, on: &str| -> (Vec<String>, bool) {
            let others =
                (links.iter()).filter(|(event, c, ..)| event == id && same(c.as_deref(), on));
            let active = others.clone().any(|(.., active)| *active);
            (others.map(|(_, _, path, _)| path.clone()).collect(), active)
        };

        let mut events = Vec::new();
        let mut elsewhere = Vec::new();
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
            let (linked_by, active) = others(id, on.or(named.as_deref()).unwrap_or(dest));
            if !linked && active {
                elsewhere.push(json!({"eventId": id, "linkedBy": linked_by}));
                continue;
            }
            // A plan holds an event that two notes link, whatever they are.
            if linked && !linked_by.is_empty() {
                held.push(format!(
                    "event {id:?} is linked by {path:?} and {linked_by:?}, and nothing here decides which of them it belongs to. Leave the links and the ledger as they are"
                ));
            }
            // The ledger has one entry for an ID, and a statement names only IDs.
            if linked && on.is_some_and(|on| !same(named.as_deref(), on)) {
                held.push(format!(
                    "the note at {path:?} links event {id:?} on calendar {named:?}, and the ledger has that ID on calendar {on:?}. These are two events, and nothing here can tell them apart, so the note stays as it is. Leave its fields and the ledger as they are"
                ));
            }
            events.push(Event {
                id: id.clone(),
                entry: entry.clone(),
                calendar: match on {
                    Some(on) => sim.calendar_id(on, true),
                    None => sim.calendar_id(named.as_deref().unwrap_or(dest), false),
                },
                linked,
                linked_by,
                // The entry of a note that is there gets the path of the note.
                deletable: on_destination(entry, dest)
                    && (doc.is_some() || rel_path.is_some_and(|p| require_parent(ws, p).is_ok())),
                on_default: on_destination(entry, dest)
                    || entry.is_null() && same(named.as_deref(), dest),
            });
        }
        if events.is_empty() {
            held.push(format!(
                "the ledger has no event for {path:?} that is its own, and the note links none"
            ));
        }
        if let Some(Err(claim)) = doc.as_ref().map(|doc| ws.ensure_unclaimed(doc)) {
            held.push(claim.to_string());
        }
        // A plan shows the delete of an event at the note that links it.
        let linking = events.iter().flat_map(|e| &e.linked_by);
        files.extend(linking.map(|path| ws.identity(path)));
        let ids: Vec<_> = (events.iter())
            .map(|e| (e.id.as_str(), e.calendar.as_str()))
            .collect();
        held.extend(ws.unsettled_for(sim, &ids, &files)?);
        let claims = Claims::read(ws);
        for reason in &mut held {
            *reason = format!("{:#}", claims.refusal(anyhow::anyhow!("{reason}")));
        }

        let rows: Vec<_> = (events.iter())
            .map(|e| {
                json!({
                    "eventId": e.id, "linked": e.linked, "deletable": e.deletable,
                    "linkedBy": e.linked_by, "entry": e.entry
                })
            })
            .collect();
        let shown = json!({
            "note": path, "exists": doc.is_some(), "link": link, "calendarId": named,
            "destination": dest, "events": rows, "elsewhere": elsewhere
        });
        // Any edit of the note can change what a plan does with these events, and
        // the settings what a name in it stands for.
        let calendars: Vec<_> = events.iter().map(|e| &e.calendar).collect();
        let on = named.as_deref().map(|name| sim.calendar_id(name, false));
        let text = doc.as_ref().map(Document::raw);
        let state = crate::revision(&serde_json::to_vec(&(&shown, text, on, calendars))?);
        Ok(Self {
            path,
            doc,
            ledger,
            events,
            shown,
            state,
            held,
        })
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
        if keep.is_some() {
            ensure!(
                self.doc.is_some(),
                "there is no note at {:?}, so no event can stay with it",
                self.path
            );
            let kept = self.events.iter().find(|e| Some(e.id.as_str()) == keep);
            if let Some(e) = kept.filter(|e| !e.linked_by.is_empty()) {
                bail!(
                    "event {:?} is also linked by {:?}, so it cannot stay with {:?}: a plan holds an event that two notes link. It can only be forgotten here, or deleted if the view says that it is deletable",
                    e.id,
                    e.linked_by,
                    self.path
                );
            }
        } else {
            ensure!(
                self.doc.is_none()
                    || !(self.events.iter()).any(|e| e.on_default && e.linked_by.is_empty()),
                "the note at {:?} has an event on the default calendar, so one event has to stay. Name it with --keep",
                self.path
            );
        }
        for e in self.events.iter().filter(|e| delete.contains(&e.id)) {
            ensure!(
                e.deletable,
                "event {:?} cannot be deleted from here: {}",
                e.id,
                if e.entry.is_null() {
                    "the ledger has no entry for it, so nothing shows that atask made it. It can only be kept or forgotten".into()
                } else if e.entry["calendarId"] == self.shown["destination"] {
                    format!(
                        "the folder of {} is missing, so no plan can list its delete. Restore the folder, or create it empty if its notes were removed on purpose",
                        e.entry["relPath"]
                    )
                } else {
                    format!(
                        "the ledger has it on calendar {}, and only an event of the default calendar {} is deleted. It can only be kept or forgotten",
                        e.entry["calendarId"], self.shown["destination"]
                    )
                }
            );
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
        sim: &Simulation,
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
            if !entry[RELEASED].is_string() {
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
        if let Some(on) = keep.and_then(|id| next.0["events"][id]["calendarId"].as_str()) {
            if !sim.same_calendar(calendar(&doc).as_deref(), on) {
                doc.patch("calendar_id", None)?;
                doc.patch("calendarId", Some(on))?;
            }
            ensure!(
                sim.same_calendar(calendar(&doc).as_deref(), on),
                "the note at {:?} cannot name calendar {on:?} of the event, because workspace.config.yaml uses that name for another one",
                self.path
            );
        }
        ensure!(
            backref(&doc).as_deref() == keep,
            "the link of the note at {:?} cannot be changed",
            self.path
        );
        let text = doc.raw().to_owned();
        Ok(((raw != text).then(|| (self.path.clone(), raw, text)), next))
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
        let sim = Simulation::open(self, true)?;
        let refused = |error| {
            Claims::read(self)
                .refusal(error)
                .context("nothing was changed")
        };
        let seen = NoteEvents::read(self, &sim, note).map_err(refused)?;
        if let Some(reason) = seen.held.first() {
            return Err(refused(anyhow::anyhow!("{reason}")));
        }
        ensure!(
            seen.state == state,
            "nothing was changed: the note or its events are no longer as you reviewed them. Run calendar settle with --dry-run again and pass its new state"
        );
        let plan = || {
            seen.check(keep, delete, forget)?;
            let (edit, next) = seen.apply(&sim, keep, delete, forget)?;
            ensure!(
                edit.is_some() || next.0 != seen.ledger.0,
                "the note and the ledger already say this"
            );
            Ok((edit, next))
        };
        let (edit, next) = plan().map_err(refused)?;
        // A file can be replaced although its write reports an error, so no text
        // says that nothing was changed from here on.
        const PARTLY: &str = "the statement may have been carried out in part. Publish no plan before you have run calendar settle with --dry-run again and stated what is still missing";
        // The note comes before the decision in the ledger. Until that follows,
        // every event still has its entry at the path of the note, so no plan
        // inserts one beside the event that stays. If none stays, a plan can
        // already ask for the new event that the decision leads to.
        if let Some((path, raw, text)) = edit {
            let gathered = seen.gathered();
            if gathered.0 != seen.ledger.0 {
                gathered.save(self).context(PARTLY)?;
            }
            (self.replay(false))
                .write_note(path, &raw, text, "the note changed while it was settled")
                .context(PARTLY)?;
        }
        next.save(self).context(PARTLY)?;
        Ok(json!({
            "settled": seen.path, "kept": keep, "toDelete": delete, "forgotten": forget
        }))
    }
}

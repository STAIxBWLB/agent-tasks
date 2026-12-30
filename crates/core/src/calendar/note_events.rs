//! What a person decides about the events that the ledger and the link give to
//! one note. It changes only the note and the ledger and makes no call.
use super::*;

struct Event {
    id: String,
    /// Null for an event that only the note names.
    entry: Value,
    linked: bool,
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
                links.push((id, calendar(&doc), path));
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
        let others = |id: &str, on: &str| -> Vec<&str> {
            (links.iter())
                .filter(|(event, c, _)| event == id && same(c.as_deref(), on))
                .map(|(_, _, path)| path.as_str())
                .collect()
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
            let others = others(id, on.or(named.as_deref()).unwrap_or(dest));
            if !linked && !others.is_empty() {
                elsewhere.push(json!({"eventId": id, "linkedBy": others}));
                continue;
            }
            if !others.is_empty() {
                held.push(format!(
                    "event {id:?} is linked by {path:?} and {others:?}, and nothing here decides which of them it belongs to. Leave the links and the ledger as they are"
                ));
            }
            events.push(Event {
                id: id.clone(),
                entry: entry.clone(),
                linked,
                deletable: on_destination(entry, dest)
                    && !(linked && !same(named.as_deref(), dest)),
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
        let ids: Vec<_> = events.iter().map(|e| e.id.as_str()).collect();
        held.extend(ws.unsettled_for(sim, &ledger, &ids, &files)?);
        let claims = Claims::read(ws);
        for reason in &mut held {
            *reason = format!("{:#}", claims.refusal(anyhow::anyhow!("{reason}")));
        }

        let rows: Vec<_> = (events.iter())
            .map(|e| {
                json!({
                    "eventId": e.id, "linked": e.linked, "deletable": e.deletable,
                    "entry": e.entry
                })
            })
            .collect();
        let shown = json!({
            "note": path, "exists": doc.is_some(), "link": link, "calendarId": named,
            "destination": dest, "events": rows, "elsewhere": elsewhere
        });
        Ok(Self {
            path,
            doc,
            ledger,
            events,
            shown,
            held,
        })
    }

    fn state(&self) -> Result<String> {
        Ok(crate::revision(&serde_json::to_vec(&self.shown)?))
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
        } else {
            ensure!(
                self.doc.is_none() || !self.events.iter().any(|e| e.on_default),
                "the note at {:?} has an event on the default calendar, so one event has to stay. Name it with --keep",
                self.path
            );
        }
        for e in self.events.iter().filter(|e| delete.contains(&e.id)) {
            ensure!(
                e.deletable,
                "event {:?} cannot be deleted from here: {}. It can only stay or be forgotten",
                e.id,
                if e.entry.is_null() {
                    "the ledger has no entry for it, so nothing shows that atask made it".into()
                } else {
                    format!(
                        "the ledger has it on calendar {} and the note names {}, and only an event of the default calendar {} is deleted",
                        e.entry["calendarId"], self.shown["calendarId"], self.shown["destination"]
                    )
                }
            );
        }
        Ok(())
    }

    /// The note and the ledger as the statement wants them.
    fn apply(
        &self,
        sim: &Simulation,
        keep: Option<&str>,
        delete: &[String],
        forget: &[String],
    ) -> Result<(Option<NoteEdit>, Ledger)> {
        let mut next = self.ledger.clone();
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
            view["state"] = json!(seen.state()?);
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
            seen.state()? == state,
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
        let changed = edit.is_some();
        // The note comes first. Until the ledger follows, every event still has
        // its entry at the path of the note, so no plan inserts one.
        if let Some((path, raw, text)) = edit {
            self.replay(false).write_note(
                path,
                &raw,
                text,
                "the note changed while it was settled. Run calendar settle with --dry-run again",
            )?;
        }
        next.save(self).with_context(|| {
            if changed {
                "the note has its new link, but the ledger is unchanged. Publish no plan before you have run calendar settle with --dry-run again and repeated the statement"
            } else {
                "nothing was changed"
            }
        })?;
        Ok(json!({
            "settled": seen.path, "kept": keep, "toDelete": delete, "forgotten": forget
        }))
    }
}

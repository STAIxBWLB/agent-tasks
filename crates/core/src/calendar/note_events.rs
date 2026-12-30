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
    /// Other notes that link its ID, on any calendar. None of them owns it.
    linked_by: Vec<String>,
    /// Why the event cannot stay with this note, if a plan would delete or hold it.
    no_keep: Option<String>,
    /// Why no plan can show its delete, even after the ledger has released it.
    no_delete: Option<String>,
    on_default: bool,
}

impl Event {
    /// The rest of a refusal of `--keep` or `--delete`.
    fn left(&self) -> &str {
        match (&self.no_keep, &self.no_delete) {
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
    /// Whether the next plan would ask for a new event although one can stay.
    must_keep: bool,
}

impl NoteEvents {
    fn read(ws: &Workspace, sim: &Simulation, note: &str) -> Result<Self> {
        let there = ws.fixture_note(note)?.try_exists()?;
        let ledger = Ledger::load(ws)?;
        let (_, dest) = sim.destination(None)?;
        let file = ws.identity(note);
        let ignore = Ignore::load(ws)?;
        let mut own = None;
        let mut links = Vec::new();
        for path in all_note_paths(ws)? {
            let doc = read_note(ws, &path)?;
            if ws.identity(&path) == file {
                own = Some((path, doc));
            } else if let Some(id) = backref(&doc) {
                let active = check_inactive(&doc, &path, sim, &id, UNLINK).is_err();
                let ignored = ignore.matches(&path);
                links.push((id, calendar(&doc), path, active, ignored));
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
        let mut events = Vec::new();
        let mut elsewhere = Vec::new();
        let mut held = Vec::new();
        let mut linking = Vec::new();
        let unlisted = link.iter().filter(|id| !ledger.owns(id));
        let entries = ledger.0["events"].as_object().unwrap().iter();
        for (id, entry) in entries.chain(unlisted.map(|id| (id, &Value::Null))) {
            let linked = link.as_ref() == Some(id);
            let rel_path = entry["relPath"].as_str();
            if !linked && !rel_path.is_some_and(|p| files.contains(&ws.identity(p))) {
                continue;
            }
            let on = entry["calendarId"].as_str();
            let here = match on {
                Some(on) => sim.calendar_id(on, true),
                None => sim.calendar_id(named.as_deref().unwrap_or(dest), false),
            };
            let others: Vec<_> = links.iter().filter(|(event, ..)| event == id).collect();
            // A note that names no calendar may mean the one of the entry.
            let same = |c: &str| sim.calendar_id(c, false) == here;
            let at: Vec<_> = (others.iter().copied())
                .filter(|(_, c, ..)| c.as_deref().is_none_or(same))
                .collect();
            let paths = |links: &[&(_, _, String, _, _)]| -> Vec<_> {
                links.iter().map(|(_, _, path, ..)| path.clone()).collect()
            };
            let linked_by = paths(&others);
            // A plan moves no entry to an ignored note. Its link only holds the delete.
            if !linked && at.iter().any(|(.., active, ignored)| *active && !ignored) {
                elsewhere.push(json!({"eventId": id, "linkedBy": paths(&at)}));
                continue;
            }
            // A plan holds an event that two notes link, whatever they are.
            if linked && !at.is_empty() {
                held.push(format!(
                    "event {id:?} is linked by {path:?} and {:?}, and nothing here decides which of them it belongs to. Leave the links and the ledger as they are",
                    paths(&at)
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
            let at_dest = on_destination(entry, dest);
            let no_keep = if doc.is_none() {
                Some(format!("there is no note at {path:?}"))
            } else {
                (!linked_by.is_empty()).then(|| {
                    format!(
                        "it is also linked by {linked_by:?}, and a plan holds an event ID that two notes link"
                    )
                })
            };
            let no_delete = if entry.is_null() {
                Some("the ledger has no entry for it, so nothing shows that atask made it".into())
            } else {
                (!at_dest).then(|| {
                    format!(
                        "the ledger has it on calendar {}, and only an event of the default calendar {dest:?} is deleted",
                        entry["calendarId"]
                    )
                })
            };
            linking.extend(paths(&at));
            events.push(Event {
                id: id.clone(),
                entry: entry.clone(),
                on_default: at_dest || entry.is_null() && here == sim.calendar_id(dest, true),
                calendar: here,
                linked,
                linked_by,
                no_keep,
                no_delete,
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
        files.extend(linking.iter().map(|path| ws.identity(path)));
        let ids: Vec<_> = (events.iter())
            .map(|e| (e.id.as_str(), e.calendar.as_str()))
            .collect();
        held.extend(ws.unsettled_for(sim, &ids, &files)?);
        let mut seen = Self {
            path,
            doc,
            ledger,
            events,
            shown: Value::Null,
            state: String::new(),
            held,
            must_keep: false,
        };
        seen.offer(ws, sim, &elsewhere)?;
        let claims = Claims::read(ws);
        for reason in &mut seen.held {
            *reason = format!("{:#}", claims.refusal(anyhow::anyhow!("{reason}")));
        }

        let rows: Vec<_> = (seen.events.iter())
            .map(|e| {
                json!({
                    "eventId": e.id, "linked": e.linked, "keepable": e.no_keep.is_none(),
                    "deletable": e.no_delete.is_none(), "linkedBy": e.linked_by, "entry": e.entry
                })
            })
            .collect();
        seen.shown = json!({
            "note": seen.path, "exists": seen.doc.is_some(), "link": link, "calendarId": named,
            "destination": dest, "events": rows, "elsewhere": elsewhere
        });
        // Any edit of the note can change what a plan does with these events, and
        // the settings what a name in it stands for.
        let calendars: Vec<_> = seen.events.iter().map(|e| &e.calendar).collect();
        let on = named.as_deref().map(|name| sim.calendar_id(name, false));
        let text = seen.doc.as_ref().map(Document::raw);
        seen.state = crate::revision(&serde_json::to_vec(&(&seen.shown, text, on, calendars))?);
        Ok(seen)
    }

    /// Find out what can be offered for each event: only what the plan that
    /// follows carries out and does not hold.
    // ponytail: one plan for each choice, and each reads every note. Share the
    // scan if notes ever have more than a few events.
    fn offer(&mut self, ws: &Workspace, sim: &Simulation, elsewhere: &[Value]) -> Result<()> {
        let records = ws.records()?;
        let all: Vec<_> = self.events.iter().map(|e| e.id.clone()).collect();
        // Every other choice does more than to forget all events, so what stops
        // this one stops them all.
        let next = self.outcome(ws, sim, &records, None, &[], &all);
        let asks = match next {
            Ok((.., asks)) => asks,
            Err(error) => {
                if self.held.is_empty() {
                    let others = match elsewhere {
                        [] => String::new(),
                        list => format!(
                            ". The ledger also has events of other notes at this path: {}",
                            json!(list)
                        ),
                    };
                    self.held.push(format!("{error:#}{others}"));
                }
                false
            }
        };
        for i in 0..all.len() {
            let mut rest = all.clone();
            let id = rest.remove(i);
            if self.events[i].no_keep.is_none() {
                let kept = self.outcome(ws, sim, &records, Some(&id), &[], &rest);
                self.events[i].no_keep = kept.err().map(|error| format!("{error:#}"));
            }
            if self.events[i].no_delete.is_none() {
                let deleted = self.outcome(ws, sim, &records, None, &[id], &rest);
                self.events[i].no_delete = deleted.err().map(|error| format!("{error:#}"));
            }
        }
        self.must_keep = asks && (self.events.iter()).any(|e| e.on_default && e.no_keep.is_none());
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
        let (edit, next) = self.apply(sim, keep, delete, forget)?;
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
        let holds = |id: &str| {
            let keys = [
                format!("calendarEvent:{id}"),
                format!("calendarDelete:{id}"),
            ];
            keys.iter().any(|key| plan.held.contains_key(key))
        };
        if let Some(id) = keep {
            ensure!(
                !lists(id),
                "the note at {path:?} is cancelled or has no time, so the next plan would delete it"
            );
            ensure!(
                !holds(id),
                "the note at {path:?} is an all-day one or under an ignore rule, so every plan would hold the event"
            );
        }
        for id in delete {
            let by: Vec<_> = (self.events.iter().filter(|e| e.id == *id))
                .flat_map(|e| &e.linked_by)
                .collect();
            ensure!(
                !holds(id),
                "an ignore rule covers a note that links it, and every plan holds the delete because of that link: {by:?}"
            );
            // A change of another calendar's event with this ID goes first.
            let waits = |r: &Record| {
                r.calendar() && r.data["status"] != "synced" && r.data["googleTaskId"] == **id
            };
            ensure!(
                lists(id) || records.iter().any(waits),
                "the next plan would not list its delete"
            );
        }
        ensure!(
            !plan.held.contains_key(&format!("calendarInsert:{path}")),
            "the next plan would still hold a new event for the note at {path:?}, because an event at its path does not leave it. calendar sync --dry-run shows what holds that event"
        );
        let asks = (plan.actions.iter())
            .any(|a| a.rel_path == *path && matches!(a.action, "insert" | "pending"));
        Ok((edit, next, asks))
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
        ensure!(
            keep.is_some() || !self.must_keep,
            "the note at {:?} has an event on the default calendar that can stay, so one event has to stay. Name it with --keep",
            self.path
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
        if let Some(on) = keep.and_then(|id| next.0["events"][id]["calendarId"].as_str())
            && !sim.same_calendar(calendar(&doc).as_deref(), on)
        {
            let name = sim.note_name(on).with_context(|| {
                format!(
                    "no name in a note stands for calendar {on:?} of the event, because workspace.config.yaml uses that name for another one"
                )
            })?;
            doc.patch("calendar_id", None)?;
            doc.patch("calendarId", Some(name))?;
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
            let records = self.records()?;
            let (edit, next, _) = seen.outcome(self, &sim, &records, keep, delete, forget)?;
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

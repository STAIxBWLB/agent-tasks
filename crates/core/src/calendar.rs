//! Plan from a complete synthetic note scan. Only simulation enqueues work.
use crate::{
    Workspace,
    outbox::{Claims, GIVE_UP, Holds, Record, Replay, SEND_APPROVAL, Unsettled, settlement_failed},
    simulation::Simulation,
    storage::atomic,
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
};
use walkdir::WalkDir;

const LEDGER: &str = ".maru/today/calendar-sync.json";

fn require_parent(ws: &Workspace, path: &str) -> Result<()> {
    let file = ws.checked(path)?;
    ensure!(
        file.parent().is_some_and(|p| p.is_dir()),
        "incomplete calendar scan for {path:?}. Restore the missing folder or create it empty if its notes were intentionally removed"
    );
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Ledger(Value);

// Path, current text and new text.
pub(crate) type NoteEdit = (String, String, String);
impl Ledger {
    pub fn load(ws: &Workspace) -> Result<Self> {
        let path = ws.checked(LEDGER)?;
        let data: Value = if path.try_exists()? {
            serde_json::from_slice(
                &fs::read(path)
                    .context("cannot read calendar ledger. Check calendar-sync.json permissions")?,
            )
            .context("invalid calendar ledger. Restore schema 1")?
        } else {
            json!({"schema":1,"events":{}})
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
        Ok(Self(data))
    }
    fn save(&self, ws: &Workspace) -> Result<()> {
        if ws.preview {
            return Ok(());
        }
        let path = ws.checked(LEDGER)?;
        atomic(
            &path,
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

    /// Refuses a change to an event that the ledger does not have on the
    /// record's calendar. The same ID on another calendar is another event.
    pub fn check_tracked(&self, sim: &Simulation, r: &Value) -> Result<()> {
        let dest = Self::destination(sim, r)?;
        Self::check_target(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
        ensure!(
            id.is_empty() || self.0["events"][id]["calendarId"] == dest,
            "its saved event ID has no ledger entry on its calendar"
        );
        Ok(())
    }

    /// The event that the note of this insert links, or that the ledger already
    /// has for it. No other ID can settle the insert.
    pub fn known_event(
        &self,
        ws: &Workspace,
        sim: &Simulation,
        r: &Value,
    ) -> Result<Option<String>> {
        let path = r["taskPath"].as_str().unwrap();
        let dest = Self::destination(sim, r)?;
        let linked = backref(&read_replay_note(ws, path)?);
        Ok(linked.or_else(|| {
            self.other_event(ws, path, Some(dest), None)
                .map(str::to_owned)
        }))
    }

    // Another event the ledger already has for this note, on this calendar or,
    // without one, on any. A link names one event only, so before a link goes
    // every calendar counts.
    fn other_event(
        &self,
        ws: &Workspace,
        path: &str,
        on: Option<&str>,
        receipt: Option<&str>,
    ) -> Option<&str> {
        self.events_of(ws, path)
            .find(|(event, entry)| {
                on.is_none_or(|dest| entry["calendarId"] == dest) && Some(*event) != receipt
            })
            .map(|(event, _)| event)
    }

    // Two spellings can name one file, such as another case on a
    // case-insensitive volume. If in doubt, they do.
    fn events_of(&self, ws: &Workspace, path: &str) -> impl Iterator<Item = (&str, &Value)> {
        let entries = self.0["events"].as_object().unwrap().iter();
        entries
            .filter(move |(_, entry)| ws.may_be_one(entry["relPath"].as_str().unwrap(), path))
            .map(|(event, entry)| (event.as_str(), entry))
    }

    /// The same for the ledger on disk, before a preview asks for a change of
    /// the link: it has settled the waiting receipts only in memory.
    fn check_saved_link(ws: &Workspace, path: &str, id: &str) -> Result<()> {
        if !ws.preview {
            return Ok(());
        }
        let saved = match ws.on_disk.ledger.get() {
            Some(saved) => saved,
            None => {
                let saved = Self::load(ws)?;
                ws.on_disk.ledger.get_or_init(|| saved)
            }
        };
        if let Some(event) = saved.other_event(ws, path, None, Some(id)) {
            bail!(
                "the ledger still has event {event:?} for calendar note {path:?}, and only a receipt that is not settled yet takes it out. Leave the link of the note and the ledger as they are. Settle that receipt first, as google drain --dry-run shows, then run this preview again"
            );
        }
        Ok(())
    }

    // Any event of the path may be the right one, so no text says which link the
    // note should have. It does not tell what the note links either: a view shows
    // the note as a waiting receipt will leave it, not as it is on disk.
    fn check_only_event(
        &self,
        ws: &Workspace,
        path: &str,
        on: Option<&str>,
        receipt: Option<&str>,
    ) -> Result<()> {
        if self.other_event(ws, path, on, receipt).is_none() {
            return Ok(());
        }
        let events: Vec<_> = (self.events_of(ws, path))
            .map(|(event, entry)| format!("{event:?} on calendar {}", entry["calendarId"]))
            .collect();
        let own = receipt.map_or(String::new(), |id| {
            format!(". This record is for event {id:?}")
        });
        bail!(
            "calendar note {path:?} already has a ledger event: {}{own}. Leave the link of the note and the ledger as they are, keep any record of this note held and publish no calendar plan that deletes one of these events, until the person has decided which event belongs to the note",
            events.join(" and ")
        );
    }

    // A plan or a view is made while receipts wait. An event that one of them
    // takes out is still in the ledger on disk, and shares its note until then.
    fn check_saved_events(&self, ws: &Workspace, id: &str, links: &[&str]) -> Result<()> {
        let own = self.0["events"][id]["relPath"].as_str();
        (own.into_iter().chain(links.iter().copied()))
            .try_for_each(|path| Self::check_saved_link(ws, path, id))
    }

    // A note that moved takes its event along. The other events of the old path
    // would stay there alone, and the next plan would delete them.
    fn check_move(&self, ws: &Workspace, id: &str, to: &str) -> Result<()> {
        let Some(from) = self.0["events"][id]["relPath"].as_str() else {
            return Ok(());
        };
        if ws.identity(from) == ws.identity(to) {
            return Ok(());
        }
        self.check_only_event(ws, from, None, Some(id))
            .map_err(|error| {
                anyhow::anyhow!("the note of event {id:?} is at {to:?} now. {error:#}")
            })
    }

    // While the ledger gives a note to two events, a live call deletes neither,
    // whatever the notes link to.
    fn check_deletes(&self, ws: &Workspace, id: &str, links: &[&str]) -> Result<()> {
        let own = self.0["events"][id]["relPath"].as_str();
        (own.into_iter().chain(links.iter().copied()))
            .try_for_each(|path| self.check_only_event(ws, path, None, Some(id)))
    }

    fn destination<'a>(sim: &'a Simulation, r: &Value) -> Result<&'a str> {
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

    /// A call goes to the calendar as the record names it, and Google knows no
    /// key of the settings: it takes `primary` for another calendar. So with the
    /// real client only the ID will do, for a call and for confirming one.
    pub fn check_target(sim: &Simulation, r: &Value) -> Result<()> {
        let dest = Self::destination(sim, r)?;
        ensure!(
            !sim.live() || r["calendarId"] == dest,
            "record {} names its calendar {}, which is a key in workspace.config.yaml and not the ID of the calendar. Google may take it for another calendar, so atask neither sends nor confirms this record. {GIVE_UP}",
            r["id"].as_str().unwrap_or_default(),
            r["calendarId"]
        );
        Ok(())
    }

    // Resolve without writing. Only drain can adopt a pending event.
    pub fn confirmed_owner(&self, ws: &Workspace, sim: &Simulation, r: &Value) -> Result<String> {
        let dest = Self::destination(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
        let owner = live_owner(ws, sim, id, dest, false)?;
        self.check_only_event(ws, &owner, Some(dest), Some(id))?;
        ws.ensure_unclaimed(&read_replay_note(ws, &owner)?)?;
        Ok(owner)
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
        let dest = Self::destination(sim, r)?;
        let id = r["googleTaskId"].as_str().unwrap();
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
                return self.check_only_event(ws, path, Some(dest), receipt);
            }
        }
        let entry = &self.0["events"][id];
        if entry.is_null() && r["op"] == "calendarDelete" && receipt.is_some() {
            return Ok(());
        }
        ensure!(
            !id.is_empty() && entry["calendarId"] == dest,
            "calendar event is not ledger-owned at the default destination. {}",
            if sim.live() {
                format!(
                    "atask does not send record {}. {GIVE_UP}",
                    r["id"].as_str().unwrap_or_default()
                )
            } else {
                "Inspect calendar sync --dry-run".into()
            }
        );
        if sim.live() && receipt.is_none() && r["op"] == "calendarDelete" {
            self.check_deletes(ws, id, &[])?;
            self.check_saved_events(ws, id, &[])?;
        }
        ensure!(
            entry["relPath"] == r["taskPath"],
            "calendar ledger path changed. Reconcile the note before replay"
        );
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
            // Sending clears the link of an inactive note, and the texts ask to
            // take it out of a live one. Neither may happen here.
            let sending = receipt.is_none();
            let keeps = |path: &str| match sending && sim.live() {
                true => self.check_only_event(ws, path, None, Some(id)),
                false => Ok(()),
            };
            return delete_targets(ws, sim, id, sending, links, keeps);
        }
        let (_, dest) = sim.destination(None)?;
        if let Some(id) = receipt {
            let target = if ws.fixture_note(path)?.try_exists().with_context(|| {
                format!("cannot inspect {path:?}. Restore read access, then run google drain --dry-run again")
            })? {
                path.to_owned()
            } else {
                live_owner(ws, sim, id, dest, true)
                    .with_context(|| format!("calendar upsert {} has no note at {path:?}. Restore the original note or reconcile its move, then run google drain --dry-run again", r["id"]))?
            };
            let entry = &self.0["events"][id];
            ensure!(
                entry.is_null()
                    || (entry["calendarId"] == dest
                        && (entry["relPath"] == path || entry["relPath"] == target)),
                "receipt event {id} has a conflicting ledger owner. Reconcile its destination and note path before replay"
            );
            self.check_only_event(ws, &target, Some(dest), Some(id))?;
            if target != path {
                if sim.live() {
                    self.check_move(ws, id, &target)?;
                }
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
                "prepared event has no live timed note at {path:?}. Reconcile the note before replay"
            );
        }
        if !expected.is_empty() {
            // Checked before any send, while a duplicate link is still harmless.
            // Creating a link needs every note readable. An update of an
            // existing link does not.
            let complete = linked.is_none() || receipt.is_some() || r["status"] == "prepared";
            let next = if receipt.is_none() && sim.live() {
                MOVED_LIVE
            } else {
                "Reconcile the moved or duplicate note with the queued path before replay"
            };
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
            anyhow::bail!(all_day_hold(original, path, sim.live(), true, false, None));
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
        .with_context(|| format!("check calendar fields in {path:?}"))?;
    Ok(text(doc, "calendarStart")
        .or_else(|| text(doc, "calendar_start"))
        .is_some_and(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").is_ok()))
}

// Live, a queued change that its notes no longer fit waits for a person, who
// repairs the notes and approves the call or gives the change up.
macro_rules! then_send {
    ($repair:literal) => {
        concat!(
            $repair,
            ", then follow \"Sending one record\" in docs/live-run.md to have the queued change sent. To give it up instead, follow \"Ending a record\" there"
        )
    };
}
const MOVED_LIVE: &str = then_send!("Reconcile the moved or duplicate note with the queued path");

// `queued`: a change of the event waits for a call. `unlink`: one is its delete,
// which needs the link gone. `wait`: the step of a record that comes first.
fn all_day_hold(
    id: &str,
    path: &str,
    live: bool,
    queued: bool,
    unlink: bool,
    wait: Option<&str>,
) -> String {
    let what = if id.is_empty() {
        "an event is queued".to_owned()
    } else {
        format!("event {id} is synced")
    };
    let next = match (live, queued) {
        _ if wait.is_some() => wait.unwrap_or_default(),
        (true, true) if unlink => then_send!(
            "Restore a time in calendarStart, or for the queued delete take the calendar link out of the note"
        ),
        (true, true) => then_send!("Restore a time in calendarStart"),
        (true, false) => {
            "Restore a time in calendarStart. To delete the event instead, set status: cancelled and keep the note at this path. Then publish that delete from a reviewed plan as docs/live-run.md describes"
        }
        (false, _) if id.is_empty() => "Restore a time in calendarStart",
        (false, _) => {
            "Restore a time in calendarStart. To delete the event instead, set status: cancelled and keep the note at this path until google drain has sent any queued update, then run calendar sync --simulate and google drain"
        }
    };
    format!("{what}, but {path:?} is now an all-day note, which is not supported. {next}")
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
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CalendarPlan {
    pub destination: String,
    pub dry_run: bool,
    pub actions: Vec<CalendarAction>,
    pub counts: Value,
    pub superseded: BTreeSet<String>,
    pub held: BTreeMap<String, String>,
    /// Hash of what publishing this plan queues and adopts. Not of `superseded`:
    /// a live publication is refused while a record waits, so it drops none.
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
                "incomplete calendar scan at {:?}. Replace the symbolic link with a regular fixture file",
                entry.path().strip_prefix(&ws.root)?
            );
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("md"))
            {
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
            format!("incomplete calendar scan. Check permissions and encoding of {path:?}")
        })?,
    };
    let doc = Document::parse(&raw)
        .with_context(|| format!("Repair the frontmatter in {path:?}, then {next_step}"))?;
    validate_links(&doc).with_context(|| format!("check calendar fields in {path:?}"))?;
    Ok(doc)
}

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
                    .with_context(|| format!("check calendar fields in {path:?}"))?
                    .is_none()),
        "event {id} has a live note at {path:?}. {next}"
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
    sending: bool,
    links: Option<&Links>,
    keeps: impl Fn(&str) -> Result<()>,
) -> Result<Vec<String>> {
    let (_, dest) = sim.destination(None)?;
    let next = match (sending, sim.live()) {
        (true, true) => {
            then_send!(
                "If the event should still be deleted, take its calendar link out of that note"
            )
        }
        (false, true) => {
            "If the event is gone, remove that link (calendarEventId or calendar_event_id) from the note first"
        }
        _ => UNLINK,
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
        keeps(&path)?;
        if let Err(error) = check_inactive(&doc, &path, sim, id, next) {
            if sending && sim.live() {
                Ledger::check_saved_link(ws, &path, id)?;
            }
            return Err(error);
        }
        ws.ensure_unclaimed(&doc)?;
        targets.push(path);
    }
    Ok(targets)
}

// Both a linked retry and a moved receipt need a unique, live backref.
// Ignored files participate in this check too.
// Settling a receipt changes only local files, so an all-day note may own it.
fn live_owner(
    ws: &Workspace,
    sim: &Simulation,
    id: &str,
    dest: &str,
    settling: bool,
) -> Result<String> {
    let mut owner = None;
    for path in all_note_paths(ws)? {
        let doc = read_replay_note(ws, &path)?;
        if backref(&doc).as_deref() != Some(id) {
            continue;
        }
        ensure!(
            owner.is_none(),
            "duplicate backref for {id} at {path:?}. Reconcile both event links before replay"
        );
        ensure!(
            calendar(&doc).is_none_or(|c| sim.matches_calendar(&c, dest)),
            "event {id} at {path:?} targets another calendar. Check the destination before replay"
        );
        // A receipt still settles on it, because that sends no time.
        ensure!(
            settling || cancelled(&doc) || !all_day(&doc, &path)?,
            "event {id} is linked at {path:?}, which is now an all-day note. Restore a time in calendarStart before replay"
        );
        ensure!(
            !cancelled(&doc)
                && ((settling && all_day(&doc, &path)?) || payload(&doc, &path, sim)?.is_some()),
            "event {id} at {path:?} is inactive. Reconcile the timed note before replay"
        );
        owner = Some(path);
    }
    owner.with_context(|| {
        format!(
            "no live backref for {id}{}",
            // For a receipt, and with gws, the caller names the way out itself. The
            // note may have moved to a path of another event.
            if settling || sim.live() {
                ""
            } else {
                ". Restore the original event link before replay, but only on a note without an event link"
            }
        )
    })
}

// Every note that names an event, live or not.
pub(crate) type Links = BTreeMap<String, Vec<String>>;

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
        bail!("event {id} is linked at {current:?}, and its queued path is {path:?}. {next}")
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
                failed.insert(id.to_owned(), format!("{error:#}"));
                if sim.live() {
                    unsettled.extend(Unsettled::new(&view, sim, record));
                }
            }
        }
    }
    let left = records.iter().filter(|r| !settled.contains(r.id()));
    let mut holds = Holds::inspect(&view, sim, &after, left);
    holds.share_waits(&unsettled, &view, sim, &after, records);
    holds.reasons.extend(failed);
    for record in pending.iter().filter(|r| !sim.has_receipt(r.id())) {
        let held = holds.reason(record);
        if let Some(reason) = Unsettled::blocks(&unsettled, &view, sim, &after, record, held) {
            holds.reasons.insert(record.id().into(), reason);
        }
    }
    // New work still waits for every unfinished insert, settled or not.
    let insert_waits = Holds::inspect(ws, sim, ledger, records)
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
        if let Some(reason) = holds.reason(record).map(str::to_owned) {
            holds.reasons.insert(record.id().into(), reason);
        } else if record.data["status"] == "prepared" {
            if let Err(error) = view.preflight(sim, &after, record) {
                holds
                    .reasons
                    .insert(record.id().into(), format!("{error:#}"));
            }
        } else if let Err(error) = record.check_replay(&view, sim, &after, false) {
            holds
                .reasons
                .entry(record.id().into())
                .or_insert_with(|| format!("{error:#}"));
        } else {
            replays.push(*record);
        }
    }
    let queued_for: Vec<_> = (pending.iter())
        .map(|r| r.data["taskPath"].as_str().map(|path| ws.identity(path)))
        .collect();
    let busy = |path: &str, id: Option<&str>, superseded: &BTreeSet<String>| {
        let note = Some(ws.identity(path));
        id.is_some_and(|id| receipt_ids.contains(id))
            || pending.iter().zip(&queued_for).any(|(r, queued_for)| {
                !superseded.contains(r.id())
                    && (*queued_for == note || id.is_some_and(|id| r.data["googleTaskId"] == id))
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
                unreadable.get_or_insert_with(|| format!("{error:#}"));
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
    // A step that a hold offers is checked against the notes on disk. Without
    // every link, that check reads them again.
    view.links = unreadable.is_none().then(|| links.clone());
    // Choosing an owner among several notes would be a guess, and an all-day
    // note cannot update its event.
    let must_hold =
        |id: &str, all_day: bool, tracked: bool| links[id].len() > 1 || (all_day && tracked);
    let hold_reason = |id: &str, path: &str| {
        let paths = &links[id];
        // The same ID on another calendar is another event. A record that names
        // no calendar may be for this one.
        let names = |r: &Record| {
            r.data["googleTaskId"] == id
                && (r.data["calendarId"].as_str())
                    .is_none_or(|c| sim.same_calendar(Some(destination), c))
        };
        // One for a linking note counts whatever its calendar is, and however
        // it spells the path.
        let linking: Vec<_> = paths.iter().map(|path| view.identity(path)).collect();
        let concerns = |r: &Record| {
            names(r)
                || (r.data["taskPath"].as_str())
                    .is_some_and(|path| linking.contains(&view.identity(path)))
        };
        // A receipt needs no call, so its record does not count as waiting.
        let queued = (pending.iter()).any(|r| !sim.has_receipt(r.id()) && concerns(r));
        // A delete that is confirmed, or only needs to be, wants the link gone.
        // Only its own hold knows the step. Without a calendar it is held for that.
        let deletes = || {
            (pending.iter()).filter(|r| {
                r.data["op"] == "calendarDelete" && r.data["calendarId"].is_string() && names(r)
            })
        };
        let unlink = deletes().next().is_some();
        // atask never sends one whose event the ledger does not have.
        let unsent = |r: &Record| {
            sim.live() && !sim.has_receipt(r.id()) && after.check_tracked(sim, &r.data).is_err()
        };
        let delete = deletes().find(|r| {
            r.awaits_confirmation(sim)
                || sim.live() && (r.nothing_to_delete() || sim.has_receipt(r.id()) || unsent(r))
        });
        // No step for the event may edit or send around one of a web action.
        let web = (pending.iter()).find(|r| r.web_action() && concerns(r));
        let held =
            (pending.iter()).find(|r| r.data["calendarId"].is_string() && concerns(r) && unsent(r));
        let change = |r: &Record| {
            if names(r) {
                "A change of it"
            } else {
                "A change for a note that links it"
            }
        };
        let wait = match (web, delete) {
            (Some(r), _) => Some(format!(
                "{} waits as record {} of a web action. Leave the link and the time as they are, and see the reason held for that record",
                change(r),
                r.id()
            )),
            (None, delete) => delete.map(|r| {
                format!(
                    "Its delete waits as record {}. The reason held for that record says what to do with the link",
                    r.id()
                )
            }),
        };
        let wait = match held {
            Some(r) if wait.is_none() => Some(format!(
                "{} waits as record {}, which atask does not send. Leave the link and the time as they are, and see the reason held for that record",
                change(r),
                r.id()
            )),
            _ => wait,
        };
        // The steps below change the link or lead to a delete of the event.
        if sim.live() && wait.is_none() {
            let checked = paths.iter().try_for_each(|path| {
                if after.other_event(&view, path, None, Some(id)).is_some() {
                    after.check_only_event(&view, path, None, None)?;
                }
                Ledger::check_saved_link(&view, path, id)
            });
            if let Err(error) = checked {
                return format!("{error:#}");
            }
        }
        if paths.len() == 1 {
            return all_day_hold(id, path, sim.live(), queued, unlink, wait.as_deref());
        }
        let next = match &wait {
            Some(wait) => wait,
            None if paths.iter().any(|p| elsewhere.contains(p)) => {
                "The notes may name different calendars, so the ID may not mean the same event on each. Leave their links as they are until the person has decided which event belongs to each note"
            }
            None if queued && sim.live() => MOVED_LIVE,
            None => "Keep its calendarEventId on one note, then run calendar sync --dry-run again",
        };
        format!(
            "event {id} is linked by {}. {next}",
            paths
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(" and ")
        )
    };
    for (path, ignored, doc) in notes {
        let id = backref(&doc);
        let calendar = calendar(&doc);
        let other = calendar
            .as_ref()
            .is_some_and(|s| !sim.matches_calendar(s, destination));
        if ignored {
            if !other
                && let Some(id) = id
                && let Err(error) = check_inactive(&doc, &path, sim, &id, UNLINK)
            {
                let error = match sim.live() {
                    true => (after.check_only_event(&view, &path, None, Some(&id)))
                        .and_then(|()| Ledger::check_saved_link(&view, &path, &id)),
                    false => Ok(()),
                }
                .err()
                .unwrap_or(error);
                if ledger.0["events"][&id]["calendarId"] == destination
                    && must_hold(&id, all_day(&doc, &path).unwrap_or(false), true)
                {
                    holds
                        .reasons
                        .entry(format!("calendarEvent:{id}"))
                        .or_insert_with(|| hold_reason(&id, &path));
                    live.insert(id);
                } else {
                    ignored_links.insert(id, format!("{error:#}"));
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
                .with_context(|| format!("check calendar fields in {path:?}"))?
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
            if sim.live()
                && let Err(error) = after.check_move(&view, id, &path).and_then(|()| {
                    let saved = ledger.0["events"][id]["relPath"].as_str();
                    match saved.is_some_and(|from| view.identity(from) != view.identity(&path)) {
                        true => ledger.check_saved_events(&view, id, &[]),
                        false => Ok(()),
                    }
                })
            {
                (holds.reasons).insert(format!("calendarEvent:{id}"), format!("{error:#}"));
                continue;
            }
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
            .authorize(&view, sim, r, None)
            .and_then(|()| Ledger::check_target(sim, r))
            .and_then(|()| after.validate_note(&view, sim, r, None, links));
        if let Err(error) = record.check_send(&view, sim, checked) {
            holds
                .reasons
                .entry(record.id().into())
                .or_insert_with(|| format!("{error:#}"));
        }
    }
    // Nothing settles a note with two events yet, so a live plan gives no note a
    // second one: the new event does not get the note, and the old one is not
    // deleted. Holding one can leave another without a free path, so look again.
    let mut shared = BTreeMap::new();
    while sim.live() {
        let mut planned = after.clone();
        let mut taken = Vec::new();
        let listed = (actions.iter())
            .filter(|a| matches!(a.action, "adopt" | "patch"))
            .map(|a| (a.event_id.as_ref().unwrap(), &a.rel_path));
        for (id, path) in listed.chain(moved.iter().map(|(id, path)| (id, path))) {
            let entry = &mut planned.0["events"][id];
            let from = entry["relPath"].as_str();
            if from.is_none_or(|from| view.identity(from) != view.identity(path)) {
                taken.push((id.clone(), path.clone()));
            }
            *entry = json!({"relPath": path, "calendarId": destination});
        }
        let second = taken.into_iter().find_map(|(id, path)| {
            let other = planned.other_event(&view, &path, Some(destination), Some(&id))?;
            let other = other.to_owned();
            Some((id, path, other))
        });
        let Some((id, path, other)) = second else {
            break;
        };
        let reason = format!(
            "calendar note {path:?} belongs to event {other:?} in the ledger and links event {id:?} now. Neither event is changed, and the note keeps the first one in the ledger. Leave the link of the note and the ledger as they are until the person has decided which event belongs to the note, then follow \"A note that links another event\" in docs/live-run.md"
        );
        actions.retain(|a| a.event_id.as_ref() != Some(&id));
        let listed = moved.len();
        moved.retain(|(event, _)| *event != id);
        unchanged -= listed - moved.len();
        (holds.reasons).insert(format!("calendarEvent:{id}"), reason.clone());
        shared.insert(other, reason);
    }
    let entries: BTreeMap<_, _> = ledger.0["events"].as_object().unwrap().iter().collect();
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
        if let Some(reason) = ignored_links.get(id).or(unreadable.as_ref()) {
            holds
                .reasons
                .insert(format!("calendarDelete:{id}"), reason.clone());
            continue;
        }
        // Publishing it would queue a delete that the drain holds for this.
        let linking: Vec<_> = (links.get(id).into_iter().flatten())
            .filter(|path| !elsewhere.contains(*path))
            .map(String::as_str)
            .collect();
        let checked = match (sim.live(), shared.remove(id)) {
            (true, Some(reason)) => Err(anyhow::anyhow!(reason)),
            (true, None) => (after.check_deletes(&view, id, &linking))
                .and_then(|()| ledger.check_saved_events(&view, id, &linking)),
            (false, _) => Ok(()),
        };
        if let Err(error) = checked {
            holds
                .reasons
                .insert(format!("calendarDelete:{id}"), format!("{error:#}"));
            continue;
        }
        require_parent(ws, e["relPath"].as_str().unwrap())?;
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
    for (id, path) in &moved {
        ledger.0["events"][id]["relPath"] = json!(path);
    }
    actions.retain(|a| {
        if a.action == "insert"
            && let Err(error) = ledger.check_only_event(ws, &a.rel_path, Some(destination), None)
        {
            holds
                .reasons
                .insert(format!("calendarInsert:{}", a.rel_path), error.to_string());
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
    let count = |kind: &str| actions.iter().filter(|a| a.action == kind).count();
    let counts = json!({
        "scanned": scanned, "unchanged": unchanged, "pending": count("pending"),
        "inserts": count("insert"), "patches": count("patch"), "deletes": count("delete"),
        "adopted": count("adopt"), "skippedForeign": count("skipForeign"),
        "skippedAllDay": count("skipAllDay")
    });
    let published: Vec<_> = actions.iter().filter(|a| a.published()).collect();
    let fingerprint = crate::revision(&serde_json::to_vec(&(destination, published))?);
    Ok(CalendarPlan {
        fingerprint,
        destination: destination.into(),
        dry_run: true,
        actions,
        counts,
        superseded,
        held: holds.reasons,
        ledger_changed: !moved.is_empty(),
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
            "a preview does not check a plan. Leave plan out to preview, or pass it with simulate to publish what you reviewed"
        );
        let sim = Simulation::open(self, simulate)?;
        ensure!(
            !(fixture && simulate && sim.live()),
            "MCP publishes a calendar plan only on an offline fixture, so nothing was queued. With provider: gws a person publishes the plan they reviewed, as docs/live-run.md describes"
        );
        let (_, dest) = sim.destination(requested)?;
        let mut ledger = Ledger::load(self)?;
        let records = self.records()?;
        let claimed = |error| Claims::read(self).refusal(error);
        let mut plan = plan_sync(self, &sim, &mut ledger, &records, dest).map_err(claimed)?;
        if !simulate {
            return Ok(plan);
        }
        if sim.live() {
            // Settling a record can change the plan, so nothing may wait.
            if let Some(waiting) = records.iter().find(|r| r.data["status"] != "synced") {
                bail!(
                    "outbox record {} is still waiting, so nothing was queued. Run google drain --dry-run to see every waiting record. Leave a record with a webActionId as it is. Once every record is listed as none, review a new calendar sync --dry-run",
                    waiting.id()
                );
            }
            ensure!(
                reviewed.is_some(),
                "publishing to the real calendar needs the plan you reviewed. Run calendar sync --dry-run, review it, then pass its fingerprint with --plan"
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
            let op = if a.action == "delete" {
                "calendarDelete"
            } else {
                "calendarUpsert"
            };
            let mut record = json!({
                "id": uuid::Uuid::new_v4().to_string(), "op": op, "taskPath": a.rel_path,
                "calendarId": dest, "googleTaskId": a.event_id.as_deref().unwrap_or(""),
                "status": "ready", "attempts": 0, "createdAt": now, "updatedAt": now
            });
            if let Some(payload) = &a.payload {
                record["calendar"] = payload.clone();
            }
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
        for record in &records {
            if plan.superseded.contains(record.id()) {
                record.discard_unsent(self)?;
            }
        }
        if ledger_changed {
            ledger.save(self)?;
        }
        for record in queue {
            self.enqueue(&record)?;
        }
        Ok(plan)
    }
}

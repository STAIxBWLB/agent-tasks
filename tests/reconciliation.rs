//! All commands run against isolated, synthetic workspaces.
use atask_core::Workspace;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
const CONFIG: &str = include_str!("fixtures/calendar/workspace.config.yaml");
const INITIAL: &str = include_str!("fixtures/calendar/no-ledger.json");
const TRACKED: &str = include_str!("fixtures/calendar/with-ledger.json");
const FOREIGN: &str = include_str!("fixtures/calendar/foreign-ledger.json");
const DENIED: &str = include_str!("fixtures/calendar/read-only.json");
const STATE: &str = "atask-fixture.json";
const LEDGER: &str = ".maru/today/calendar-sync.json";
const GWS_RECEIPTS: &str = ".maru/today/gws-receipts.json";
const OUTBOX: &str = ".maru/today/outbox";
const FIXED_DAY: &str = "--day=2026-07-21";
const PREVIEW: &[&str] = &["calendar", "sync", "--dry-run"];
const PUBLISH: &[&str] = &["calendar", "sync", "--simulate"];
const DRAIN: &[&str] = &["google", "drain"];
const VIEW: &[&str] = &["google", "drain", "--dry-run"];
const SETTLE_ONLY: &[&str] = &["google", "drain", "--settle-only"];
const STATUS: &[&str] = &["google", "status"];
const BRIDGE: &[&str] = &["calendar", "bridge", "--dry-run"];
const DEFAULT: &str = "team@calendar.example.invalid";
fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}
fn put(root: &Path, path: &str, raw: &str) {
    let p = root.join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, raw).unwrap();
}
fn save(root: &Path, path: &str, value: &Value) {
    put(root, path, &value.to_string())
}
fn get(root: &Path, path: &str) -> Value {
    parse(&fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}")))
}
fn config(root: &Path, raw: &str) {
    put(
        root,
        "workspace.config.yaml",
        &raw.replacen(
            "task_management:",
            "task_management:\n  gws_binary: fake-gws",
            1,
        ),
    );
}
fn fixture(case: &Value) -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    config(root, CONFIG);
    put(root, ".maru/atask.lock", "");
    save(root, STATE, &json!({"schema":"atask.fake.v1","calls":[]}));
    for (p, note) in case["notes"].as_object().unwrap() {
        put(root, p, note.as_str().unwrap())
    }
    if !case["ledger"].is_null() {
        save(root, LEDGER, &case["ledger"])
    }
    tmp
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for e in fs::read_dir(root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            files.extend(snapshot(&p));
            files.insert(p, vec![]);
        } else {
            files.insert(p.clone(), fs::read(p).unwrap());
        }
    }
    files
}
// Lifts the block on live sends in a build with debug assertions (issue #52).
// A release build does not have it, so tests that need it are ignored there.
const LIVE_SEND: &str = "ATASK_TEST_LIVE_SEND";
// The part of the block's text that no other hold has.
const APPROVE: &str = " google approve --intent ";
// What stands there while something else has to be repaired first.
const SHOW_NEXT: &str = "Then run google drain --dry-run again, which shows the next step.";
// Said with every hold of a calendar change without a receipt.
#[cfg(unix)]
const UNSENT: &str = "this kind of calendar change";
// Said of a calendar change that was only prepared.
#[cfg(unix)]
const ONLY_PREPARED: &str = "atask does not send this kind of calendar change, one that was only prepared, with provider: gws, and no approval or option lifts that";
// Said of a delete, which only the publication of its plan approves.
#[cfg(unix)]
const PLANNED_DELETE: &str = "atask sends this kind of calendar change, the delete of an event, only as part of a reviewed plan, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. google approve does not take it";
// Said of an insert, which only the publication of its plan approves.
#[cfg(unix)]
const PLANNED: &str = "atask sends this kind of calendar change, a new event, only as part of a reviewed plan, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. google approve does not take it";
// Said of an update of a saved event, which has one of two approvals.
#[cfg(unix)]
const SAVED_EVENT: &str = "atask sends this kind of calendar change, an update, only with an approval. If the ledger has an entry for its event, only the reviewed plan that queued it gives one, once and in the hour after its publication, as \"Publishing a plan\" in docs/live-run.md says. If the ledger has none, only google approve does, as \"Sending one record\" there says. google approve checks that first, and says why if it does not take the record";
/// The one reason of a calendar change without a receipt, with provider: gws.
/// It offers the confirmation and the approval, and leaves to the commands
/// whether they take the record.
#[cfg(unix)]
fn calendar_hold(root: &Path, id: &str, unknown: bool) -> String {
    let record = get(root, &record_path(id));
    let gone = record["op"] == "calendarDelete"
        && record["status"] != "prepared"
        && (record["lastError"].as_str())
            .is_some_and(|e| e.starts_with("provider_rejected_not_found: Google"));
    let sends = match (record["op"].as_str(), record["googleTaskId"].as_str()) {
        _ if record["status"] == "prepared" => ONLY_PREPARED,
        (Some("calendarDelete"), _) => PLANNED_DELETE,
        (_, Some("")) => PLANNED,
        _ => SAVED_EVENT,
    };
    let give_up = "To give this change up instead, follow \"Ending a record\" in docs/live-run.md";
    let (call, check, item) = match (unknown, gone) {
        (true, _) => (
            "Its gws call may or may not have been applied",
            "First follow steps 1 to 3 of \"Recovering an uncertain live call\" in docs/live-run.md. If the change was applied",
            "the ID of the event it changed",
        ),
        (false, true) => (
            "The provider did not find the event it deletes",
            "Check the calendarId and the googleTaskId in google status, and that the gws login can open that calendar. If all of that is right and only the event is gone",
            "that googleTaskId",
        ),
        (false, false) => return format!("record {id} is held. {sends}. {give_up}"),
    };
    let name = name_of(root, id);
    let place = root.canonicalize().unwrap().display().to_string();
    let command = format!(
        "atask --workspace '{}' google confirm --intent {} --remote-id=\"$REMOTE_ID\" -- {id}",
        place.replace('\'', r"'\''"),
        name.split_once('=').unwrap().1
    );
    format!(
        "record {id} is held. {call}. {sends}. {check}, set REMOTE_ID to {item} and run `{command}`, then google drain --dry-run --settle-only and google drain --settle-only with the name it shows for {id}. google confirm checks the record, the notes and the ledger first, and says why if it does not take the record. {give_up}"
    )
}
const NO_APPROVAL: &str = "As it is now, it cannot be approved, because ";
#[cfg(unix)]
const BLOCKED: &str = "atask makes none with provider: gws without a current approval";
fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atask"));
    // Each test owns the temporary root and drops it after the child exits.
    // The stub client may be called, so that the sending code stays tested.
    cmd.env("HOME", root)
        .env("USERPROFILE", root)
        .env(LIVE_SEND, "1")
        .arg("--workspace")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A live drain needs names. Take all of them from the view.
    if args == DRAIN && live_client(root).is_some() {
        cmd.arg("--").args(names(root));
    }
    // A live publication needs the reviewed plan. Take it from the preview.
    if args == PUBLISH && live_client(root).is_some() {
        let preview = cli(root, PREVIEW).output().unwrap();
        if let Ok(plan) = serde_json::from_slice::<Value>(&preview.stdout) {
            cmd.args(["--plan", plan["fingerprint"].as_str().unwrap()]);
        }
    }
    cmd
}
fn live_client(root: &Path) -> Option<PathBuf> {
    let config = fs::read_to_string(root.join("workspace.config.yaml")).ok()?;
    let bin = config
        .lines()
        .find_map(|l| l.trim().strip_prefix("gws_binary: "))?;
    config
        .contains("provider: gws")
        .then(|| PathBuf::from(bin.trim()))
}
// Issues #46 and #52: with gws, the only way to a send is `google approve` with
// the present intent, as "Sending one record" in docs/live-run.md describes. A
// step that would make a record due may stand only beside that command, and no
// text prints an option that states what a person has to find out.
fn no_live_send(root: &Path, text: &str) {
    const STEPS: &[&str] = &[
        "clear lastError",
        "clear any error",
        "google retry",
        "google drain",
        "after binding",
        "fixture",
        "matching receipt and run",
        "confirmed or released",
        "Q1 describes",
        "drain its",
        // Linking the note lets a drain send, and the app sends what is queued.
        "original event link",
        "in the Maru desktop app",
    ];
    // A step can also stand before a view, because the record it makes due is
    // then held until it has its approval.
    let shown = text.contains(SHOW_NEXT);
    // Only these two drains send nothing. `google drain -- NAME` does send.
    let text = &["--dry-run", "--settle-only"]
        .iter()
        .fold(text.to_owned(), |t, option| {
            t.replace(&format!("google drain {option}"), "")
        })
        .replace("google retry releases no record", "");
    if live_client(root).is_some() {
        let approval = text.contains(APPROVE);
        for step in STEPS {
            let command = step.starts_with("google ");
            assert!(
                !text.contains(step) || !command && (approval || shown),
                "leads to a live send: {text}"
            );
        }
        assert!(!text.contains("--not-applied"), "{text}");
        assert!(!text.contains("--new-item"), "{text}");
    }
}
// The same for every reason and hold in a report.
fn no_live_sends(root: &Path, report: &Value) {
    let rows = report["records"].as_array().into_iter().flatten();
    let holds = report["held"].as_object().into_iter().flatten();
    // google status is a list of records with the error each one saved.
    let saved = report.as_array().into_iter().flatten();
    let texts = rows.map(|r| &r["reason"]).chain(holds.map(|(_, v)| v));
    let texts = texts.chain(saved.map(|r| &r["lastError"]));
    for text in texts.filter_map(Value::as_str) {
        no_live_send(root, text);
    }
}
const DRAIN_FIRST: &str =
    "run the same google drain without --dry-run. Then run google drain --dry-run without names";
const NEXT: &str = "run google drain --dry-run, which shows the next step";
#[cfg(unix)]
const NO_RETRY: &str = "google retry releases no record with provider: gws";
// The end of every text for a live record whose way out would send it.
#[cfg(unix)]
fn needs_approval(id: &str) -> String {
    format!(
        "To have record {id} sent, first follow \"Sending one record\" in docs/live-run.md. Its approval is `"
    )
}
// The name of every record, or none when the view fails as the drain will.
fn names(root: &Path) -> Vec<String> {
    let out = cli(root, VIEW).output().unwrap();
    let Ok(view) = serde_json::from_slice::<Value>(&out.stdout) else {
        return vec![];
    };
    let rows = view["records"].as_array().unwrap().iter();
    rows.map(|r| r["name"].as_str().unwrap().to_owned())
        .collect()
}
fn call_count(root: &Path) -> usize {
    match live_client(root) {
        Some(bin) => fs::read_to_string(bin.with_file_name("log")).map_or(0, |s| s.lines().count()),
        None => get(root, STATE)["calls"].as_array().map_or(0, Vec::len),
    }
}
// Runs atask as people do. A build without debug assertions keeps the switch of
// these tests, because it must do nothing there.
fn shipped_cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = cli(root, args);
    if cfg!(debug_assertions) {
        cmd.env_remove(LIVE_SEND);
    }
    cmd
}
fn shipped(root: &Path, args: &[&str]) -> Value {
    let out = shipped_cli(root, args).output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {error}");
    let report = serde_json::from_slice(&out.stdout).unwrap();
    no_live_sends(root, &report);
    report
}
#[cfg(unix)]
fn shipped_refused(root: &Path, args: &[&str], why: &str) {
    let before = snapshot(root);
    let out = shipped_cli(root, args).output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && error.contains(why),
        "{args:?}: {error}"
    );
    no_live_send(root, &error);
    assert_eq!(before, snapshot(root));
}
// The same drain on a copy, as people run it when nobody approved a record.
// `view` is what it would do if it could send: what that view sends is held
// here, and nothing else differs.
fn shipped_drain(root: &Path, drain: &[&str], named: &[&str], view: &Value) {
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("copy");
    let copied = Command::new("cp").arg("-a").args([root, &copy]).status();
    assert!(copied.unwrap().success());
    // The copy uses the same stub client, so an approval would call it.
    for id in names(root) {
        let path = record_path(id.split_once('=').unwrap().0);
        let mut record = get(&copy, &path);
        let approval = record.as_object_mut().unwrap().remove("sendApproval");
        if approval.is_some() {
            save(&copy, &path, &record);
        }
    }
    let before = snapshot(&copy);
    let calls = call_count(root);
    let all = names(root);
    let named = if named.is_empty() {
        all.iter().map(String::as_str).collect()
    } else {
        named.to_vec()
    };
    let held = shipped(&copy, &[drain, &["--dry-run", "--"], &named].concat());
    let report = shipped(&copy, &[drain, &["--"], &named].concat());
    let rows = |v: &Value| v["records"].as_array().unwrap().clone();
    assert_eq!(rows(&held).len(), rows(view).len());
    for (row, sent) in rows(&held).iter().zip(rows(view)) {
        let reason = &row["reason"];
        if sent["outcome"] == "send" {
            assert_eq!(row["outcome"], "hold", "{row}");
            // An earlier receipt that the view settles first is still there.
            let reason = reason.as_str().unwrap();
            // A calendar change has one reason, which leaves it to the command.
            let calendar = reason.contains("atask sends this change only while");
            assert!(
                calendar || reason.contains(APPROVE) || reason.contains(NO_APPROVAL),
                "{row}"
            );
        } else {
            assert_eq!(row["outcome"], sent["outcome"], "{row} {sent}");
        }
        // Only the drain saves an earlier settlement, and `google approve` goes
        // by what is saved. The rest of the two texts is the same.
        let said = report["held"][row["id"].as_str().unwrap()].as_str();
        let cause = reason.as_str().and_then(|r| r.split_once(NO_APPROVAL));
        match (said, cause) {
            (Some(said), Some((cause, _))) if report["synced"] != json!([]) => {
                assert!(said.starts_with(cause), "{row} {said}");
            }
            _ => assert_eq!(said, reason.as_str(), "{row}"),
        }
    }
    for id in report["held"].as_object().unwrap().keys() {
        let path = copy.join(record_path(id));
        let same = fs::read(&path).unwrap() == before[&path];
        assert!(same, "{id} was held but changed");
    }
    assert_eq!(report["failed"], json!([]));
    assert_eq!(call_count(root), calls, "a drain without the switch called");
}
// Whether a held reason has no step but a new view, or names a claim instead.
fn points_to_view(held: &Value, id: &Value, called: bool) -> bool {
    let (held, id) = (held.as_str().unwrap(), id.as_str().unwrap());
    let pointer = format!(
        "This drain made a provider call, which can change what comes next. Run google drain --dry-run, which shows the next step of record {id}"
    );
    let known = held.strip_suffix(&pointer);
    known.map_or(held.contains("execution claim"), |known| {
        known.is_empty() != called && !known.trim_end_matches(". ").contains(". ")
    })
}
// Runs a drain, first with --dry-run, and compares the two for every record.
fn viewed_drain(root: &Path, named: &[&str]) -> Value {
    viewed(root, DRAIN, named)
}
fn viewed(root: &Path, drain: &[&str], named: &[&str]) -> Value {
    let args = |head: &[&str]| {
        let mut all: Vec<String> = head.iter().map(|s| (*s).to_owned()).collect();
        all.push("--".into());
        all.extend(named.iter().map(|s| (*s).to_owned()));
        all
    };
    let (before, calls) = (snapshot(root), call_count(root));
    let owned = args(&[drain, &["--dry-run"]].concat());
    let view = run(root, &owned.iter().map(String::as_str).collect::<Vec<_>>());
    if live_client(root).is_some() {
        shipped_drain(root, drain, named, &view);
    }
    assert_eq!(snapshot(root), before, "the view wrote");
    assert_eq!(call_count(root), calls, "the view called the provider");
    let report = if named.is_empty() {
        run(root, drain)
    } else {
        let owned = args(drain);
        run(root, &owned.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let made = call_count(root) - calls;
    let queued = |f: &&PathBuf| {
        f.parent() == Some(&root.join(OUTBOX)) && f.extension().is_some_and(|e| e == "json")
    };
    let chosen =
        |id: &str| named.is_empty() || named.iter().any(|n| n.starts_with(&format!("{id}=")));
    let (mut expected, mut listed) = (BTreeSet::new(), BTreeSet::new());
    for file in before.keys().filter(queued) {
        let id = file.file_stem().unwrap().to_str().unwrap();
        if chosen(id) {
            expected.insert(id);
        } else {
            assert_eq!(fs::read(file).unwrap(), before[file], "{id} is not named");
        }
    }
    let queued = |id: &Value| -> Value {
        let path = record_path(id.as_str().unwrap());
        serde_json::from_slice(&before[&root.join(path)]).unwrap()
    };
    let tried = |id: &Value| {
        let after = get(root, &record_path(id.as_str().unwrap()));
        after["attempts"].as_u64() > queued(id)["attempts"].as_u64()
    };
    let has = |list: &str, id: &Value| report[list].as_array().unwrap().contains(id);
    let rows = view["records"].as_array().unwrap();
    // The view takes every call as successful. A call that failed can change
    // what happens to a later record for the same note or item. If it was an
    // insert, its effect can be unknown, or the view expected a result the note
    // cannot take. Either changes what happens to a later insert of its kind. A
    // task delete does not edit the note, so its path links it to nothing.
    let changes = |failed: &Value, later: &Value| {
        let (a, b) = (queued(&failed["id"]), queued(&later["id"]));
        let kind = |r: &Value| r["op"].as_str().unwrap().starts_with("calendar");
        // A task ID names one task only within its list.
        let list = |r: &Value| {
            let list = r["googleTaskListId"].as_str().unwrap_or("").trim();
            (!["", "@default"].contains(&list)).then(|| list.to_owned())
        };
        // Another spelling of a path can name the same file.
        let note = |r: &Value| {
            let path = root.join(r["taskPath"].as_str().unwrap());
            fs::canonicalize(&path).unwrap_or(path)
        };
        let one_list = kind(&a) || list(&a).zip(list(&b)).is_none_or(|(a, b)| a == b);
        let insert =
            |r: &Value| r["googleTaskId"] == "" && r["op"].as_str().unwrap().ends_with("psert");
        let unknown = report["held"][failed["id"].as_str().unwrap()].is_string();
        kind(&a) == kind(&b)
            && ((unknown || failed["reason"].is_string()) && insert(&a) && insert(&b)
                || a["op"] != "delete" && note(&a) == note(&b)
                || one_list && a["googleTaskId"] != "" && a["googleTaskId"] == b["googleTaskId"])
    };
    let failed = |r: &Value| r["outcome"] == "send" && !has("synced", &r["id"]) && tried(&r["id"]);
    let changed = |at: usize| {
        let row = &rows[at];
        !failed(row)
            && ["send", "hold"].iter().any(|o| row["outcome"] == *o)
            && rows[..at].iter().any(|r| failed(r) && changes(r, row))
    };
    // A record that a failed call changed can be sent or held, whatever the
    // view said. Every other call is exactly as listed.
    let either = (0..rows.len()).filter(|at| changed(*at)).count();
    let certain = (0..rows.len())
        .filter(|at| rows[*at]["outcome"] == "send" && !changed(*at))
        .count();
    assert!(
        (certain..=certain + either).contains(&made),
        "{view} {report}"
    );
    let live = live_client(root).is_some();
    let state = (!live).then(|| get(root, STATE));
    // Both work in the listed order: receipts, then the rest, each by ID.
    let receipts = before
        .get(&root.join(if live { GWS_RECEIPTS } else { STATE }))
        .map_or(Value::Null, |raw| {
            serde_json::from_slice::<Value>(raw).unwrap()["receipts"].clone()
        });
    let stored = |id: &Value| &receipts[id.as_str().unwrap()];
    let order = |r: &Value| {
        let id = r["id"].as_str().unwrap().to_owned();
        (
            queued(&r["id"])["status"] == "synced",
            stored(&r["id"]).is_null(),
            id,
        )
    };
    assert!(rows.is_sorted_by_key(order), "{view}");
    for list in ["synced", "failed", "discarded"] {
        let listed = rows.iter().map(|r| &r["id"]).filter(|id| has(list, id));
        assert!(
            listed.eq(report[list].as_array().unwrap()),
            "{list} {view} {report}"
        );
    }
    for (at, row) in rows.iter().enumerate() {
        let id = &row["id"];
        assert!(listed.insert(id.as_str().unwrap()), "{id} is listed twice");
        let own = failed(row);
        let receipt = stored(id);
        let unlinked = queued(id)["googleTaskId"] == "";
        let intent = row["name"].as_str().unwrap().split_once('=').unwrap().1;
        assert!(
            row["receipt"] == false
                || !receipt.is_null() && (!unlinked || receipt["intent"] == intent),
            "{row} {receipt}"
        );
        if changed(at) {
            let listed = ["synced", "failed", "discarded"].map(|l| has(l, id));
            let held = report["held"][id.as_str().unwrap()].is_string();
            let times = listed.iter().filter(|l| **l).count() + usize::from(held);
            assert_eq!(times, 1, "{row} {report}");
            continue;
        }
        // The live stub logs no record ID, so there only the count is checked.
        if let Some(state) = &state {
            let called = state["calls"].as_array().map_or(0, |c| {
                c[calls..].iter().filter(|c| c["record"] == *id).count()
            });
            assert_eq!(called, usize::from(row["outcome"] == "send"), "{row}");
        }
        if own {
            let held = report["held"][id.as_str().unwrap()].is_string();
            assert!(
                has("failed", id) != held && !has("discarded", id),
                "{row} {report}"
            );
            continue;
        }
        let outcome = match row["outcome"].as_str().unwrap() {
            // Held after its call, because the note cannot take the result.
            "send" if row["reason"].is_string() => (false, false, true),
            "send" | "settle" => (true, false, false),
            "discard" => (false, true, false),
            "hold" => (false, false, true),
            "none" => (false, false, false),
            other => panic!("{other}"),
        };
        let held = &report["held"][id.as_str().unwrap()];
        assert_eq!(
            (has("synced", id), has("discarded", id), held.is_string()),
            outcome,
            "{row} {report}"
        );
        // After a call a live drain only points to a new view.
        if live && made > 0 && held.is_string() {
            let called = row["outcome"] == "send";
            assert!(points_to_view(held, id, called), "{row} {report}");
            continue;
        }
        // Only the drain has a receipt after the call. The view names the same
        // cause, also where that record holds a later one.
        let foreseen = held.as_str().map(|h| {
            // The printed drain is complete: its name is the one that works now.
            let mut h = h.to_owned();
            while let Some((_, rest)) = h.split_once("--settle-only -- ") {
                let name = rest.split([' ', ',']).next().unwrap();
                let id = name.split_once('=').unwrap().0;
                assert_eq!(name, name_of(root, id), "{row} {report}");
                h = h.replace(&format!("--settle-only -- {name}"), "--settle-only");
            }
            h.replace(
                "receipt saved but local settlement failed: ",
                "a drain would make this call but could not settle its result: ",
            )
            .replace(
                "Repair the cause and run google drain --settle-only to finish without another call",
                "Repair that before you name this record",
            )
            .replace(
                " has a receipt for the same note or item and is not settled. ",
                " would get a receipt for the same note or item, and a drain could not settle it. ",
            )
            .replace(
                "Repair it first if it is held, settle it with google drain --settle-only, then run google drain --dry-run again for this record",
                "Repair the cause shown for that record, then run google drain --dry-run again",
            )
        });
        assert!(
            row["reason"].as_str() == foreseen.as_deref()
                || row["outcome"] == "hold" && row["reason"] == *held,
            "{row} {report}"
        );
        assert!(!has("failed", id), "{row} {report}");
        assert!(
            row["outcome"] != "settle" || row["receipt"] == true,
            "{row}"
        );
    }
    assert_eq!(listed, expected);
    report
}
// What the calendar preview says with gws for a calendar record without a
// receipt that a drain would hold (issue #52, decision 17).
fn pointer(id: &str) -> String {
    format!(
        "record {id} is not settled. Run google drain --dry-run and go by what it shows for that record"
    )
}
// The hold that the calendar preview shows for a record, given the one of a drain.
fn planned(root: &Path, id: &str, held: &Value) -> Value {
    let Some(why) = held.as_str() else {
        return Value::Null;
    };
    let op = get(root, &record_path(id))["op"].clone();
    if !op.as_str().unwrap().starts_with("calendar") {
        return Value::Null;
    }
    let receipts = live_client(root).map(|_| root.join(GWS_RECEIPTS).exists());
    let receipt = receipts == Some(true) && !get(root, GWS_RECEIPTS)["receipts"][id].is_null();
    if receipts.is_none() || receipt || why.contains("execution claim") {
        return held.clone();
    }
    json!(pointer(id))
}
#[cfg(unix)]
fn all_planned(root: &Path, held: &Value) -> Value {
    let held = held.as_object().unwrap().iter();
    let planned = held.map(|(id, why)| (id.clone(), planned(root, id, why)));
    Value::Object(planned.filter(|(_, why)| !why.is_null()).collect())
}
// Every drain is also a check that the preview just before it listed the same
// holds, or points to the drain for them. Use run where a call in that drain
// causes the hold, and viewed_drain where a note no scan can read stops the
// calendar preview.
fn ok(root: &Path, args: &[&str]) -> Value {
    if args != DRAIN {
        return run(root, args);
    }
    let preview = cli(root, PREVIEW).output().unwrap();
    let queued = snapshot(&root.join(OUTBOX));
    let report = viewed_drain(root, &[]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let plan: Value = serde_json::from_slice(&preview.stdout).unwrap();
    for raw in queued.values() {
        let Ok(r) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        // The next sync drops a superseded delete, so the preview plans past it.
        if r["op"].as_str().unwrap().starts_with("calendar")
            && r["status"] != "synced"
            && !plan["superseded"].as_array().unwrap().contains(&r["id"])
        {
            let id = r["id"].as_str().unwrap();
            assert_eq!(
                plan["held"][id],
                planned(root, id, &report["held"][id]),
                "{r}"
            );
        }
    }
    report
}

fn run(root: &Path, args: &[&str]) -> Value {
    let out = cli(root, args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = serde_json::from_slice(&out.stdout).unwrap();
    no_live_sends(root, &report);
    report
}
fn held(root: &Path, id: &str, why: &str) -> Value {
    held_by(root, id, why, |root| ok(root, DRAIN))
}

// A note that cannot be read stops the calendar preview, but not the drain.
fn held_unscanned(root: &Path, id: &str, why: &str) -> Value {
    refusal(root, PREVIEW);
    held_by(root, id, why, |root| viewed_drain(root, &[]))
}

fn held_by(root: &Path, id: &str, why: &str, drain: fn(&Path) -> Value) -> Value {
    let record = record_path(id);
    let before = fs::read(root.join(&record)).unwrap();
    let report = drain(root);
    assert!(
        report["held"][id].as_str().is_some_and(|s| s.contains(why)),
        "{report}"
    );
    assert_eq!(before, fs::read(root.join(record)).unwrap());
    report
}

fn refused(root: &Path, args: &[&str], why: &str) {
    let before = snapshot(root);
    let out = cli(root, args).output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && error.contains(why),
        "{args:?}: {error}"
    );
    no_live_send(root, &error);
    assert_eq!(before, snapshot(root));
}
#[test]
fn frozen_sync_previews_are_read_only() {
    for case in [INITIAL, TRACKED, FOREIGN].map(parse) {
        let tmp = fixture(&case);
        let root = tmp.path();
        let before = snapshot(root);
        let plan = ok(root, PREVIEW);
        assert_eq!(plan["dryRun"], true);
        for k in ["destination", "counts"] {
            assert_eq!(plan[k], case["expected"][k], "{k}");
        }
        assert_eq!(rows(&plan), case["expected"]["actions"]);
        assert_eq!(snapshot(root), before);
        assert_eq!(ok(root, STATUS), json!([]));
        assert_eq!(snapshot(root), before);
    }
}
#[test]
fn destination_and_adapter_refusals_do_not_write() {
    let case = parse(DENIED);
    let tmp = fixture(&case);
    let root = tmp.path();
    refused(root, &["calendar", "sync"], "--dry-run");
    refused(root, &["calendar", "bridge"], "--dry-run");
    for run in case["runs"].as_array().unwrap() {
        config(root, run["configOverride"].as_str().unwrap_or(CONFIG));
        let mut args = if run["dryRun"] == true {
            PREVIEW
        } else {
            PUBLISH
        }
        .to_vec();
        if let Some(dest) = run["destination"].as_str() {
            args.extend(["--destination", dest]);
        }
        refused(root, &args, run["expectedErrorPrefix"].as_str().unwrap());
    }
    config(
        root,
        &CONFIG.replace("shared@calendar.example.invalid", DEFAULT),
    );
    refused(root, PUBLISH, "calendar_destination_read_only");
    put(root, "workspace.config.yaml", CONFIG);
    refused(root, DRAIN, "fake-gws");
    refused(root, VIEW, "fake-gws");
    fs::remove_file(root.join(STATE)).unwrap();
    refused(root, PREVIEW, "fixture");
}

fn hash(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}
fn mirror(source: &str, identity: &str, start: &str) -> Value {
    let occurrence = hash(identity);
    let owner = "calendar-bridge-v1";
    let id = format!("cb{}", hash(&format!("{owner}:{source}:{occurrence}")));
    json!({"id":id,"start":start,"end":"2026-07-22T15:00:00Z","extendedProperties":{"private":{
        "bridgeSource":source,"bridgeOwner":owner,"bridgeOccurrence":occurrence}}})
}
#[test]
fn bridge_checks_every_page_marker_id_and_horizon() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let start = "2026-07-22T12:00:00Z";
    let stale = mirror("src", "stale", start);
    let changed = mirror("src", "change", start);
    let mut foreign = mirror("src", "foreign", start);
    foreign["extendedProperties"]["private"]["bridgeOwner"] = json!("another");
    let mut forged = mirror("src", "forged", start);
    forged["id"] = json!("unrelated");
    let mut state = get(root, STATE);
    state["bridge"] = json!({
        "complete":true, "start":"2026-07-22T00:00:00Z","end":"2026-07-23T00:00:00Z",
        "sources":{"src":[{"items":[{"id":"new","start":start,"end":"2026-07-22T14:00:00Z"}],"nextPageToken":"more"},
            {"pageToken":"more","items":[{"id":"change","start":start,"end":"2026-07-22T16:00:00Z"}]}]},
        "destination":[{"items":[stale,foreign,forged,mirror("src","edge","2026-07-21T23:00:00Z"),mirror("unknown","old",start)],"nextPageToken":"two"},
            {"pageToken":"two","items":[changed]}]
    });
    save(root, STATE, &state);
    let before = snapshot(root);
    let plan = ok(root, BRIDGE);
    let actions = plan["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 3);
    for (op, event) in [
        ("patch", changed),
        ("insert", mirror("src", "new", start)),
        ("delete", stale),
    ] {
        assert!(actions.contains(&json!({"action":op,"eventId":event["id"]})));
    }
    assert_eq!(before, snapshot(root));
    let mut partial = state.clone();
    partial["bridge"]["complete"] = json!(false);
    save(root, STATE, &partial);
    refused(root, BRIDGE, "incomplete");
    for section in ["/bridge/sources/src", "/bridge/destination"] {
        let mut partial = state.clone();
        partial
            .pointer_mut(section)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .pop();
        save(root, STATE, &partial);
        refused(root, BRIDGE, "incomplete");
    }
    state["bridge"]["destination"][1]["items"][0]["extendedProperties"]["private"]["bridgeOwner"] =
        json!("foreign");
    save(root, STATE, &state);
    refused(root, BRIDGE, "collision");
}

fn race(root: &Path, args: &[&str]) {
    let lock = Workspace::open(root).unwrap().lock().unwrap();
    let mut children = [
        cli(root, args).spawn().unwrap(),
        cli(root, args).spawn().unwrap(),
    ];
    std::thread::sleep(Duration::from_millis(150));
    for c in &mut children {
        assert!(c.try_wait().unwrap().is_none())
    }
    drop(lock);
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
fn record_path(id: &str) -> String {
    format!("{OUTBOX}/{id}.json")
}

#[test]
fn concurrent_publish_and_drain_restart_retry_and_replay() {
    let tmp = fixture(&parse(TRACKED));
    let root = tmp.path();
    let mut state = get(root, STATE);
    state["events"] =
        json!({"evt-a":{},"evt-b":{},"evt-c":{},"evt-d":{},"evt-e":{},"unowned":{"keep":true}});
    save(root, STATE, &state);
    race(root, PUBLISH);
    let pending = ok(root, STATUS);
    assert_eq!(pending.as_array().unwrap().len(), 5);
    let insert = pending
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["googleTaskId"] == "")
        .unwrap();
    let key = insert["id"].as_str().unwrap();
    let path = record_path(key);
    let original = get(root, &path);
    // Only a live publication needs an approval.
    assert!(original["sendApproval"].is_null(), "{original}");
    state["failOnce"] = json!([key]);
    save(root, STATE, &state);
    race(root, DRAIN);
    let partial = get(root, STATE);
    assert_eq!(partial["calls"].as_array().unwrap().len(), 5);
    assert_eq!(partial["receipts"].as_object().unwrap().len(), 4);
    assert_eq!(get(root, &path)["status"], "retryNeeded");
    assert_eq!(ok(root, PUBLISH)["counts"]["pending"], 1);
    assert_eq!(ok(root, STATUS).as_array().unwrap().len(), 5);
    ok(root, &["google", "retry", key]);
    assert_eq!(ok(root, DRAIN)["synced"], json!([key]));
    let saved = get(root, STATE);
    let synced = get(root, &path);
    let id = synced["googleTaskId"].as_str().unwrap();
    assert_ne!(id, "");
    assert_eq!(synced["attempts"], 2);
    assert_eq!(saved["calls"].as_array().unwrap().len(), 6);
    assert!(
        saved["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["shim"] == "fake-gws")
    );
    assert_eq!(saved["events"].as_object().unwrap().len(), 4);
    assert_eq!(saved["events"]["unowned"], json!({"keep":true}));
    assert_eq!(saved["events"][id]["summary"], "New block");
    assert_eq!(
        saved["events"]["evt-b"]["startIso"],
        "2026-07-21T12:30:00+09:00"
    );
    let ledger = get(root, LEDGER);
    assert_eq!(ledger["schema"], 1);
    assert_eq!(ledger["events"].as_object().unwrap().len(), 3);
    assert_eq!(ledger["events"][id]["relPath"], "tasks/active/new.md");
    // Reconstruct the crash window after provider commit and before local settlement.
    let mut interrupted = original;
    interrupted["status"] = json!("syncing");
    save(root, &path, &interrupted);
    fs::remove_file(root.join(LEDGER)).unwrap();
    let mut lost = ledger.clone();
    lost["events"].as_object_mut().unwrap().remove(id);
    save(root, LEDGER, &lost);
    put(
        root,
        "tasks/active/new.md",
        parse(TRACKED)["notes"]["tasks/active/new.md"]
            .as_str()
            .unwrap(),
    );
    ok(root, DRAIN);
    assert_eq!(get(root, &path)["googleTaskId"], id);
    assert_eq!(
        get(root, LEDGER)["events"][id]["relPath"],
        "tasks/active/new.md"
    );
    let before = snapshot(root);
    let replay = ok(root, PUBLISH);
    assert_eq!(replay["counts"]["inserts"], 0);
    assert_eq!(replay["counts"]["patches"], 0);
    assert_eq!(replay["counts"]["deletes"], 0);
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(snapshot(root), before);
    assert_eq!(get(root, STATE), saved);
}

#[test]
fn adopt_without_call_and_never_drain_foreign_or_unowned() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    put(root, TWO, TIMED);
    ok(root, PUBLISH);
    assert_eq!(
        get(root, LEDGER)["events"]["evt-imp"]["calendarId"],
        DEFAULT
    );
    assert_eq!(get(root, STATE)["calls"], json!([]));
    let mut queued = json!({"id":"queued","op":"calendarDelete","status":"ready","taskPath":"tasks/active/deleted.md",
        "googleTaskId":"evt-x","calendarId":"other@calendar.example.invalid"});
    save(root, &record_path("queued"), &queued);
    let report = held(root, "queued", "calendar_destination_not_default");
    assert!(
        !report["held"]["queued"]
            .as_str()
            .unwrap()
            .contains("--destination")
    );
    assert_eq!(report["synced"].as_array().unwrap().len(), 2);
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
    assert_eq!(ok(root, PUBLISH)["counts"]["inserts"], 0);
    queued["calendarId"] = json!("shared");
    save(root, &record_path("queued"), &queued);
    held(root, "queued", "calendar_destination_read_only");
    queued["calendarId"] = json!(DEFAULT);
    save(root, &record_path("queued"), &queued);
    held(root, "queued", "not ledger-owned");
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
    assert_eq!(get(root, STATE)["events"].as_object().unwrap().len(), 2);
    assert_eq!(get(root, LEDGER)["events"].as_object().unwrap().len(), 3);
    let tmp = fixture(&parse(FOREIGN));
    let before = snapshot(tmp.path());
    ok(tmp.path(), PUBLISH);
    assert_eq!(snapshot(tmp.path()), before);
}

#[test]
fn t1_records_round_trip_through_the_fake_shim() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let note = include_str!("fixtures/active.md");
    let path = "tasks/active/task.md";
    put(root, path, note);
    let done = ok(
        root,
        &[
            "complete",
            path,
            "--expected-revision",
            &hash(note),
            FIXED_DAY,
        ],
    );
    let status = ok(root, STATUS);
    let file = record_path(status[0]["id"].as_str().unwrap());
    let mut record = get(root, &file);
    record["extension"] = json!({"preserve":true});
    save(root, &file, &record);
    ok(root, DRAIN);
    assert_eq!(get(root, &file)["extension"], record["extension"]);
    assert_eq!(get(root, STATE)["tasks"]["g-1"]["status"], "completed");
    ok(
        root,
        &[
            "reopen",
            done["path"].as_str().unwrap(),
            "--expected-revision",
            done["revision"].as_str().unwrap(),
            FIXED_DAY,
        ],
    );
    ok(root, DRAIN);
    ok(root, DRAIN);
    let state = get(root, STATE);
    assert_eq!(state["tasks"]["g-1"]["status"], "needsAction");
    assert_eq!(state["calls"].as_array().unwrap().len(), 2);
}

#[test]
fn missing_folder_blocks_sweep_but_empty_folder_allows_it() {
    let tmp = fixture(&parse(TRACKED));
    let root = tmp.path();
    let dir = root.join("calendar");
    fs::rename(&dir, root.join("not-checked-out")).unwrap();
    refused(root, PREVIEW, "incomplete calendar scan");
    refused(root, PUBLISH, "create it empty");
    fs::create_dir(&dir).unwrap();
    let before = snapshot(root);
    let actions = ok(root, PREVIEW);
    assert!(
        actions["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "delete" && a["eventId"] == "evt-d")
    );
    assert_eq!(snapshot(root), before);

    fs::rename(root.join("tasks"), root.join("absent-tasks")).unwrap();
    refused(root, PREVIEW, "incomplete calendar scan");
}

fn insert_record(calendar: bool, id: &str, path: &str) -> Value {
    if calendar {
        json!({"id":id,"op":"calendarUpsert","taskPath":path,"googleTaskId":"",
            "calendarId":DEFAULT,"status":"ready","attempts":0,
            "calendar":{"summary":"Initial","startIso":"2026-07-21T19:00:00+09:00",
                "endIso":"2026-07-21T20:00:00+09:00","timeZone":"Asia/Seoul"}})
    } else {
        let mut record = task_upsert("");
        record["payload"]["notes"] = json!("");
        record["id"] = json!(id);
        record["taskPath"] = json!(path);
        record["attempts"] = json!(0);
        record
    }
}

#[test]
fn two_never_sent_inserts_at_one_path_are_held() {
    for calendar in [true, false] {
        let tmp = pair();
        let root = tmp.path();
        for key in ["first", "second"] {
            save(root, &record_path(key), &insert_record(calendar, key, ONE));
        }
        let before = snapshot(root);
        for _ in 0..2 {
            let report = held(root, "first", "first and second");
            assert!(report["held"]["second"].is_string());
            assert_eq!(snapshot(root), before);
        }
        fs::remove_file(root.join(record_path("second"))).unwrap();
        assert_eq!(ok(root, DRAIN)["synced"], json!(["first"]));
        assert_eq!(ok(root, DRAIN)["synced"], json!([]));
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn invalid_links_and_times_cannot_be_mistaken_for_missing_fields() {
    let tmp = fixture(&parse(TRACKED));
    let root = tmp.path();
    for field in [
        "calendarEventId: [evt-a]",
        "calendarStart: {}",
        "calendarId: [shared]",
        "calendarId: team\ncalendar_id: shared",
    ] {
        put(root, "tasks/active/a.md", &format!("---\n{field}\n---\n"));
        refused(root, PREVIEW, "calendar fields");
        refused(root, PUBLISH, "calendar fields");
    }
}

#[test]
fn uncertain_outcomes_and_mismatched_receipts_cannot_be_replayed() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let path = record_path("first");
    put(
        root,
        "tasks/active/focus.md",
        "---\nstatus: done\ngoogleTaskId: existing\n---\n",
    );
    let mut record = json!({
        "id":"first", "op":"complete", "status":"authBlocked", "googleTaskId":"existing",
        "taskPath":"tasks/active/focus.md", "lastError":"provider_outcome_unknown: interruption"
    });
    save(root, &path, &record);
    refused(root, &["google", "retry", "first"], "uncertain");
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(get(root, STATE)["calls"], json!([]));
    record["lastError"] = json!("simulated auth failure");
    save(root, &path, &record);
    ok(root, &["google", "retry", "first"]);
    ok(root, DRAIN);
    let mut state = get(root, STATE);
    assert_eq!(state["calls"].as_array().unwrap().len(), 1);
    state["receipts"]["first"]["result"] = json!("different");
    save(root, STATE, &state);
    record["status"] = json!("syncing");
    save(root, &path, &record);
    held(root, "first", "invalid receipt ID");
}

fn task_upsert(id: &str) -> Value {
    json!({
        "id":"patch", "op":"upsert", "status":"ready", "taskPath":"tasks/active/focus.md",
        "googleTaskId":id, "googleTaskListId":"resolved", "payload":{"title":"Updated"}
    })
}

#[test]
fn existing_task_upsert_validates_and_settles_before_and_after_restart() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let note = "tasks/active/focus.md";
    let file = record_path("patch");
    let mut record = task_upsert("old");
    save(root, &file, &record);
    let relinked = "---\ngoogleTaskId: newer\n---\n";
    put(root, note, relinked);
    held(root, "patch", "googleTaskId");
    assert_eq!(get(root, STATE)["calls"], json!([]));

    let linked = "---\ngoogleTaskId: old # keep\n---\nBody\n";
    put(root, note, linked);
    ok(root, DRAIN);
    let bound = fs::read_to_string(root.join(note)).unwrap();
    assert!(bound.contains("googleTaskId: old # keep"));
    assert!(bound.contains("googleTaskListId: resolved"));
    assert!(bound.ends_with("Body\n"));
    assert_eq!(get(root, &file)["status"], "synced");

    record["status"] = json!("syncing");
    save(root, &file, &record);
    put(root, note, relinked);
    held(root, "patch", "googleTaskId");
    put(root, note, "---\ntitle: Focus\n---\n");
    ok(root, DRAIN);
    let restored = fs::read_to_string(root.join(note)).unwrap();
    assert!(restored.contains("googleTaskId: old"));
    assert!(restored.contains("googleTaskListId: resolved"));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

#[test]
fn task_upserts_fill_only_missing_links_even_on_receipt_replay() {
    for id in ["", "old"] {
        let tmp = fixture(&parse(INITIAL));
        let root = tmp.path();
        let note = "tasks/active/focus.md";
        let file = record_path("patch");
        let mut record = task_upsert(id);
        save(root, &file, &record);
        put(root, note, "---\ngoogleTaskListId: current # keep\n---\n");
        ok(root, DRAIN);
        let result = get(root, &file);
        let remote = result["googleTaskId"].as_str().unwrap();
        assert!(!remote.is_empty());
        let raw = fs::read_to_string(root.join(note)).unwrap();
        assert!(raw.contains("googleTaskListId: current # keep"));
        assert!(raw.contains(remote));
        record["status"] = json!("syncing");
        save(root, &file, &record);
        let newer = format!("---\ngoogleTaskId: {remote} # keep\ngoogleTaskListId: newer\n---\n");
        put(root, note, &newer);
        ok(root, DRAIN);
        assert_eq!(fs::read_to_string(root.join(note)).unwrap(), newer);
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn foreign_and_cancelled_notes_do_not_require_usable_times() {
    let case = parse(TRACKED);
    for time in [
        "calendarStart: broken",
        "calendarStart: '2026-07-21T12:00:00Z'\ntimezone: Bad/Zone",
        "calendarStart: '2026-07-21T12:00:00Z'\ncalendarEnd: '2026-07-21T10:00:00Z'",
        "calendarStart: [invalid]",
        "calendarStart: '2026-07-21'",
    ] {
        let tmp = fixture(&case);
        let root = tmp.path();
        let foreign =
            format!("---\ncalendarId: shared\ncalendarEventId: evt-shared\n{time}\n---\n");
        put(root, "calendar/shared.md", &foreign);
        put(
            root,
            "tasks/active/e.md",
            &format!("---\nstatus: cancelled\ncalendarEventId: evt-e\n{time}\n---\n"),
        );
        let before = snapshot(root);
        let plan = ok(root, PREVIEW);
        assert_eq!(rows(&plan), case["expected"]["actions"]);
        assert_eq!(plan["counts"], case["expected"]["counts"]);
        assert_eq!(snapshot(root), before);
        ok(root, PUBLISH);
        ok(root, DRAIN);
        assert!(get(root, LEDGER)["events"].get("evt-e").is_none());
        assert_eq!(
            fs::read_to_string(root.join("calendar/shared.md")).unwrap(),
            foreign
        );
    }
}

#[test]
fn unchanged_move_rebinds_only_the_ledger_path_during_publication() {
    let case = parse(TRACKED);
    let old = "tasks/active/a.md";
    let new = "calendar/moved.md";
    let entry = &case["ledger"]["events"]["evt-a"];
    let tmp = fixture(&json!({
        "notes":{(new):case["notes"][old]},
        "ledger":{"schema":1,"events":{"evt-a":entry}}
    }));
    let root = tmp.path();
    let before = snapshot(root);
    assert_eq!(ok(root, PREVIEW)["actions"], json!([]));
    assert_eq!(snapshot(root), before);
    assert_eq!(ok(root, PUBLISH)["actions"], json!([]));
    let mut expected = entry.clone();
    expected["relPath"] = json!(new);
    assert_eq!(get(root, LEDGER)["events"]["evt-a"], expected);
    assert_eq!(ok(root, STATUS), json!([]));
    assert_eq!(get(root, STATE)["calls"], json!([]));
    fs::remove_file(root.join(new)).unwrap();
    assert_eq!(
        ok(root, PREVIEW)["actions"],
        json!([{"relPath":new,"eventId":"evt-a","action":"delete"}])
    );
}

const ONE: &str = "tasks/active/one.md";
const TWO: &str = "tasks/active/two.md";
const MOVED: &str = "tasks/backlog/one.md";
const TIMED: &str = "---\ntitle: Initial\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n";
#[cfg(unix)]
const TASK: &str = "---\ntitle: Initial\nstatus: active\n---\n";

fn pair() -> TempDir {
    fixture(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}))
}

fn pending_for(root: &Path, note: &str) -> Value {
    ok(root, STATUS)
        .as_array()
        .unwrap()
        .iter()
        .map(|r| get(root, &record_path(r["id"].as_str().unwrap())))
        .find(|r| r["taskPath"] == note && r["status"] != "synced")
        .unwrap()
}

/// Queues the delete that an earlier version or the desktop app left for a
/// tracked event, so without the approval of a plan.
#[cfg(unix)]
fn leave_delete(root: &Path, event: &str) -> String {
    let entry = &get(root, LEDGER)["events"][event];
    let id = format!("delete-{}", &hash(event)[..8]);
    let record = json!({
        "id": id,
        "op": "calendarDelete",
        "status": "ready",
        "taskPath": entry["relPath"],
        "googleTaskId": event,
        "calendarId": entry["calendarId"],
        "attempts": 0,
        "createdAt": "2026-07-22T00:00:00Z",
        "updatedAt": "2026-07-22T00:00:00Z",
    });
    save(root, &record_path(&id), &record);
    id
}

fn converged(root: &Path, calls: usize, events: usize) {
    let before = snapshot(root);
    let plan = ok(root, PUBLISH);
    for key in ["inserts", "deletes", "patches", "pending"] {
        assert_eq!(plan["counts"][key], 0, "{plan}");
    }
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(before, snapshot(root));
    let state = get(root, STATE);
    assert_eq!(state["calls"].as_array().unwrap().len(), calls);
    assert_eq!(state["events"].as_object().unwrap().len(), events);
    assert_eq!(
        get(root, LEDGER)["events"].as_object().unwrap().len(),
        events
    );
}

// Leave the fake provider committed but restore pre-binding local state.
fn interrupt_one(root: &Path, record: &Value) {
    let second = pending_for(root, TWO);
    let other = record_path(second["id"].as_str().unwrap());
    fs::remove_file(root.join(&other)).unwrap();
    ok(root, DRAIN);
    save(root, &other, &second);
    save(root, &record_path(record["id"].as_str().unwrap()), record);
    put(root, ONE, TIMED);
    fs::remove_file(root.join(LEDGER)).unwrap();
}

#[test]
fn edited_snapshots_settle_before_the_next_patch_or_cancel() {
    for interrupted in [false, true] {
        for cancel in [false, true] {
            let tmp = pair();
            let root = tmp.path();
            ok(root, PUBLISH);
            let record = pending_for(root, ONE);
            if interrupted {
                interrupt_one(root, &record);
            }
            let edit = if cancel {
                "status: cancelled"
            } else {
                "title: Edited"
            };
            put(root, ONE, &TIMED.replace("title: Initial", edit));
            assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 2);
            let state = get(root, STATE);
            assert_eq!(state["calls"].as_array().unwrap().len(), 2);
            let id = state["receipts"][record["id"].as_str().unwrap()]["result"]
                .as_str()
                .unwrap();
            assert_eq!(
                get(root, LEDGER)["events"][id]["payload"],
                record["calendar"]
            );
            let plan = ok(root, PUBLISH);
            assert_eq!(plan["actions"][0]["eventId"], id);
            assert_eq!(
                plan["actions"][0]["action"],
                if cancel { "delete" } else { "patch" }
            );
            ok(root, DRAIN);
            converged(root, 3, if cancel { 1 } else { 2 });
        }
    }
}

fn move_one(root: &Path) {
    let revision = ok(root, &["show", ONE])["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    ok(
        root,
        &["move", ONE, "backlog", "--expected-revision", &revision],
    );
}

#[test]
fn missing_upserts_are_held_with_or_without_the_parent_directory() {
    for patch in [false, true] {
        for missing_parent in [false, true] {
            let tmp = pair();
            let root = tmp.path();
            let old = "tasks/active/nested/one.md";
            fs::remove_file(root.join(ONE)).unwrap();
            put(root, old, TIMED);
            if patch {
                let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
                entry["relPath"] = json!(old);
                save(root, LEDGER, &json!({"schema":1,"events":{"evt-a":entry}}));
                put(
                    root,
                    old,
                    &TIMED.replace("title:", "calendarEventId: evt-a\ntitle:"),
                );
            }
            ok(root, PUBLISH);
            let record = pending_for(root, old);
            let id = record["id"].as_str().unwrap();
            fs::rename(root.join(old), root.join(ONE)).unwrap();
            if missing_parent {
                fs::remove_dir(root.join("tasks/active/nested")).unwrap();
            }
            let before = snapshot(root);
            for cmd in [PREVIEW, PUBLISH] {
                let plan = ok(root, cmd);
                let reason = plan["held"][id].as_str().unwrap();
                assert!(
                    reason.contains(old)
                        && reason.contains("google drain")
                        && reason.contains("Move the note again only when"),
                    "{reason}"
                );
                assert_eq!(plan["superseded"], json!([]));
                assert_eq!(plan["counts"]["inserts"], 0);
                assert_eq!(before, snapshot(root));
            }
            let report = held(root, id, old);
            assert_eq!(
                report["synced"].as_array().unwrap().len(),
                usize::from(patch)
            );
            assert_eq!(
                get(root, STATE)["calls"].as_array().unwrap().len(),
                usize::from(patch)
            );
            if !patch {
                assert_eq!(report["held"].as_object().unwrap().len(), 2);
            }
            fs::create_dir_all(root.join("tasks/active/nested")).unwrap();
            fs::rename(root.join(ONE), root.join(old)).unwrap();
            ok(root, DRAIN);
            converged(root, 2, 2);
        }
    }
}

#[test]
fn missing_possibly_sent_insert_fences_new_inserts_but_allows_patches() {
    for kind in ["receipt", "sent", "uncertain"] {
        let tmp = pair();
        let root = tmp.path();
        ok(root, PUBLISH);
        let mut record = pending_for(root, ONE);
        let id = record["id"].as_str().unwrap().to_owned();
        if kind == "receipt" {
            interrupt_one(root, &record);
        } else {
            if kind == "sent" {
                record["attempts"] = json!(1);
            } else {
                record["lastError"] = json!("provider_outcome_unknown: interrupted");
            }
            save(root, &record_path(&id), &record);
        }
        move_one(root);
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!("tasks/active/patch.md");
        save(root, LEDGER, &json!({"schema":1,"events":{"evt-a":entry}}));
        put(
            root,
            "tasks/active/patch.md",
            &TIMED.replace("title:", "calendarEventId: evt-a\ntitle:"),
        );
        let before = snapshot(root);
        let preview = ok(root, PREVIEW);
        assert_eq!(snapshot(root), before);
        let plan = ok(root, PUBLISH);
        assert_eq!(preview["held"], plan["held"]);
        assert!(plan["held"][&id].as_str().unwrap().contains(ONE));
        assert_eq!(plan["counts"]["inserts"], 0);
        assert_eq!(plan["counts"]["patches"], 1);
        let report = held(root, &id, "google drain");
        assert_eq!(report["synced"].as_array().unwrap().len(), 1);
        assert_eq!(report["held"].as_object().unwrap().len(), 2);
        assert_eq!(
            get(root, STATE)["calls"].as_array().unwrap().len(),
            1 + usize::from(kind == "receipt")
        );
        fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
        if kind == "uncertain" {
            // Synthetic operator verified no effect and cleared the uncertainty.
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &record_path(&id), &record);
        }
        ok(root, DRAIN);
        move_one(root);
        ok(root, PUBLISH);
        converged(root, 3, 3);
    }
}

#[test]
fn invalid_ends_default_to_one_hour_but_bad_start_stops_the_scan() {
    let tmp = pair();
    let root = tmp.path();
    put(root, ONE, &TIMED.replace("2026-07-21T10:00:00Z", "bad"));
    refused(root, PUBLISH, "invalid local time");
    for end in [
        "bad",
        "2026-07-21T10:00:00Z",
        "2026-07-21T09:00:00Z",
        "[invalid]",
    ] {
        let tmp = pair();
        let root = tmp.path();
        put(
            root,
            ONE,
            &TIMED.replace("title:", &format!("calendarEnd: {end}\ntitle:")),
        );
        ok(root, PUBLISH);
        assert_eq!(
            pending_for(root, ONE)["calendar"]["endIso"],
            "2026-07-21T20:00:00+09:00"
        );
        ok(root, DRAIN);
        converged(root, 2, 2);
    }
}

#[test]
fn ignore_rules_filter_before_parsing_and_prefer_maruignore() {
    let tmp = pair();
    let root = tmp.path();
    put(root, ".anchorignore", "one.md\n");
    assert_eq!(ok(root, PREVIEW)["counts"]["inserts"], 1);
    put(
        root,
        ".maruignore",
        " # skip\n /tasks/active/t?o.md/ \nsecret\ncalendar\\*/skip*.md\n*.draft.md\n",
    );
    for note in [
        "tasks/secret/bad.md",
        "calendar/nested/a/skip1.md",
        "tasks/active/b.draft.md",
        "calendar/.keep/bad.md",
    ] {
        put(root, note, "---\ncalendarStart: invalid\n---\n");
    }
    let plan = ok(root, PUBLISH);
    assert_eq!(rows(&plan), json!([{"relPath":ONE,"action":"insert"}]));
    ok(root, DRAIN);
    converged(root, 1, 1);
}

#[test]
fn writable_alias_is_valid_only_for_a_note() {
    let tmp = pair();
    let root = tmp.path();
    config(
        root,
        &CONFIG.replace("other@calendar.example.invalid", DEFAULT),
    );
    put(
        root,
        ONE,
        &TIMED.replace("title:", "calendarId: other\ntitle:"),
    );
    refused(
        root,
        &["calendar", "sync", "--simulate", "--destination", "other"],
        "calendar_destination_not_default",
    );
    assert_eq!(ok(root, PUBLISH)["counts"]["inserts"], 2);
    assert_eq!(pending_for(root, ONE)["calendarId"], DEFAULT);
    ok(root, DRAIN);
    converged(root, 2, 2);
}

#[test]
fn relinking_or_switching_calendars_holds_only_the_affected_snapshot() {
    for field in ["calendarEventId: another", "calendarId: other"] {
        let tmp = pair();
        let root = tmp.path();
        ok(root, PUBLISH);
        let record = pending_for(root, ONE);
        put(
            root,
            ONE,
            &TIMED.replace("title:", &format!("{field}\ntitle:")),
        );
        let result = held(root, record["id"].as_str().unwrap(), "Reconcile");
        assert_eq!(result["synced"].as_array().unwrap().len(), 1);
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
        put(root, ONE, TIMED);
        ok(root, DRAIN);
        converged(root, 2, 2);
    }
}

// The settings after a change that made the ID of the default calendar the key of
// another calendar, which is the default now.
fn renamed(config: &str) -> String {
    let renamed = config
        .replace(
            "default_calendar: team",
            &format!("default_calendar: {DEFAULT}"),
        )
        .replace(
            "        other:",
            &format!("        {DEFAULT}: {{ id: other@calendar.example.invalid }}\n        spare:"),
        );
    assert_eq!(renamed.matches(DEFAULT).count(), 3, "{renamed}");
    renamed
}

// The event is on the calendar that had the saved ID when the call was made.
#[test]
fn a_receipt_never_settles_on_a_calendar_that_took_the_name_of_its_own() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    // The call succeeds, and then the note cannot be written.
    put(
        root,
        ONE,
        &TIMED.replace("title:", "calendarEventId: &blank ''\ntitle:"),
    );
    save(root, &record_path("a"), &insert_record(true, "a", ONE));
    assert_eq!(viewed_drain(root, &[])["synced"], json!([]));
    assert_eq!(call_count(root), 1);
    put(root, ONE, TIMED);
    config(root, &renamed(CONFIG));
    held(root, "a", "names its calendar by the key");
    assert!(!root.join(LEDGER).exists());
    config(root, CONFIG);
    assert_eq!(viewed_drain(root, &[])["synced"], json!(["a"]));
    converged(root, 1, 1);
}

// Issue #59: nothing but the record says where an insert belongs, and the key may
// stand for another calendar by now. The other records do not wait for it.
#[test]
fn an_insert_that_names_its_calendar_by_a_key_is_held_before_its_call() {
    let tmp = pair();
    let root = tmp.path();
    let mut record = insert_record(true, "a", ONE);
    record["calendarId"] = json!("team");
    save(root, &record_path("a"), &record);
    let mut patch = insert_record(true, "b", TWO);
    patch["googleTaskId"] = json!("evt-b");
    save(root, &record_path("b"), &patch);
    put(root, TWO, &linked(TIMED, "evt-b"));
    let entry =
        json!({"calendarId":DEFAULT,"relPath":TWO,"payload":{},"syncedAt":"2026-07-20T00:00:00Z"});
    save(root, LEDGER, &json!({"schema":1,"events":{"evt-b":entry}}));
    let report = held(root, "a", "names its calendar by the key");
    assert_eq!(report["synced"], json!(["b"]), "{report}");
    assert_eq!(call_count(root), 1);
}

// A retry would only be held again by the drain that follows it.
#[test]
fn no_retry_is_offered_for_an_insert_that_names_its_calendar_by_a_key() {
    for error in [
        "simulated failure. Run google retry with this id",
        "an unrecognized value",
    ] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        let mut record = insert_record(true, "a", ONE);
        record["status"] = json!("retryNeeded");
        record["attempts"] = json!(1);
        record["lastError"] = json!(error);
        save(root, &record_path("a"), &record);
        let retry = &["google", "retry", "a"];
        let view = ok(root, VIEW);
        let why = view["records"][0]["reason"].as_str().unwrap();
        // An unrecognized error is checked and cleared before any retry.
        let known = error.starts_with("simulated failure");
        let next = if known { "google retry a" } else { NEXT };
        assert!(why.contains(next), "{why}");
        let shown = || {
            ok(root, STATUS)[0]["lastError"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(shown(), error);
        config(root, &renamed(CONFIG));
        assert!(!shown().contains("google retry"), "{}", shown());
        let cause = error.split(". ").next().unwrap();
        assert!(shown().starts_with(cause), "{}", shown());
        if cause != error {
            let why = "names its calendar by the key";
            assert!(shown().contains(why), "{}", shown());
            // The settings can also lack what the command needs at all.
            put(root, "workspace.config.yaml", CONFIG);
            let why = "offline writes require task_management.gws_binary: fake-gws";
            assert!(shown().contains(why), "{}", shown());
            refused(root, retry, why);
            // Both name the setting first, also if the ledger cannot be read.
            put(root, LEDGER, "{");
            assert!(shown().contains(why), "{}", shown());
            refused(root, retry, why);
            fs::remove_file(root.join(LEDGER)).unwrap();
            config(root, &renamed(CONFIG));
        }
        let report = held(root, "a", "names its calendar by the key");
        let why = report["held"]["a"].as_str().unwrap();
        assert!(!why.contains("google retry"), "{why}");
        refused(root, retry, "names its calendar by the key");
        assert_eq!(get(root, &record_path("a")), record);
        assert_eq!(call_count(root), 0);
    }
}

// Issue #94: the retry of an update is refused as long as its calendar is not the
// default one, so the view names that first.
#[test]
fn no_retry_is_offered_for_an_update_on_another_calendar_than_the_default() {
    for error in [
        "simulated failure. Run google retry with this id",
        "an unrecognized value",
    ] {
        let tmp = fixture(&json!({"notes":{(ONE):linked(TIMED, "evt-a")}}));
        let root = tmp.path();
        let mut record = insert_record(true, "a", ONE);
        record["googleTaskId"] = json!("evt-a");
        record["status"] = json!("retryNeeded");
        record["attempts"] = json!(1);
        record["lastError"] = json!(error);
        save(root, &record_path("a"), &record);
        let entry = json!({"calendarId":DEFAULT,"relPath":ONE,"payload":{},
            "syncedAt":"2026-07-20T00:00:00Z"});
        save(root, LEDGER, &json!({"schema":1,"events":{"evt-a":entry}}));
        let reason = || {
            let view = ok(root, VIEW);
            view["records"][0]["reason"].as_str().unwrap().to_owned()
        };
        if error == "an unrecognized value" {
            // Its step is to check that nothing was applied and to clear it.
            held(root, "a", NEXT);
            assert!(!reason().contains("google retry"), "{}", reason());
            refused(root, &["google", "retry", "a"], "lastError");
            record["lastError"] = json!(null);
            save(root, &record_path("a"), &record);
        }
        assert!(reason().contains("google retry a"), "{}", reason());
        let other = CONFIG.replace("default_calendar: team", "default_calendar: other");
        assert_ne!(other, CONFIG);
        config(root, &other);
        let why = "calendar_destination_";
        assert!(reason().contains(why), "{}", reason());
        assert!(!reason().contains("google retry"), "{}", reason());
        held(root, "a", why);
        let retry = &["google", "retry", "a"];
        refused(root, retry, why);
        config(root, CONFIG);
        assert!(reason().contains("google retry a"), "{}", reason());
        assert_eq!(get(root, &record_path("a")), record);
        assert_eq!(call_count(root), 0);
        ok(root, retry);
        assert_eq!(viewed_drain(root, &[])["synced"], json!(["a"]));
        assert_eq!(call_count(root), 1);
    }
}

// Issue #94: what a drain does with the record once its note is back depends on
// more than the note, so the text leads to the view and not to a drain.
#[test]
fn a_moved_note_leads_to_the_view_of_its_record() {
    const LOOKS: &str = "run google drain --dry-run, which shows what a drain then does";
    const FAILED: &str = "simulated failure. Run google retry with this id";
    for (status, error, saved, next) in [
        ("ready", None, "", None),
        ("retryNeeded", Some(FAILED), "", Some("google retry a")),
        ("retryNeeded", Some("an unrecognized value"), "", Some(NEXT)),
        // Nothing shows whether the event of this one is that of the note.
        ("ready", None, "evt-a", Some("receipt")),
    ] {
        let tmp = fixture(&json!({"notes":{(MOVED):TIMED}}));
        let root = tmp.path();
        let mut record = insert_record(true, "a", ONE);
        record["status"] = json!(status);
        record["googleTaskId"] = json!(saved);
        if let Some(error) = error {
            record["attempts"] = json!(1);
            record["lastError"] = json!(error);
        }
        save(root, &record_path("a"), &record);
        held(root, "a", LOOKS);
        let plan = ok(root, PREVIEW)["held"]["a"].to_string();
        assert!(plan.contains(LOOKS), "{plan}");
        if error == Some(FAILED) {
            let shown = ok(root, STATUS)[0]["lastError"].to_string();
            assert!(shown.contains(LOOKS), "{shown}");
        }

        fs::create_dir_all(root.join(ONE).parent().unwrap()).unwrap();
        fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
        if let Some(next) = next {
            held(root, "a", next);
        }
        if !saved.is_empty() {
            continue;
        }
        if error.is_some() {
            record["lastError"] = json!(null);
            save(root, &record_path("a"), &record);
            held(root, "a", "google retry a");
            ok(root, &["google", "retry", "a"]);
        }
        assert_eq!(viewed_drain(root, &[])["synced"], json!(["a"]));
        fs::rename(root.join(ONE), root.join(MOVED)).unwrap();
        assert_eq!(viewed_drain(root, &[])["held"], json!({}));
    }
}

// Issue #94: `calendar sync --dry-run` also runs without the adapter, and no
// command that a hold can name does.
#[test]
fn a_plan_without_the_adapter_names_the_setting_before_any_command() {
    for at in [ONE, MOVED] {
        let tmp = fixture(&json!({"notes":{(at):TIMED}}));
        let root = tmp.path();
        let mut record = insert_record(true, "a", ONE);
        record["status"] = json!("retryNeeded");
        record["attempts"] = json!(1);
        save(root, &record_path("a"), &record);
        let why = || {
            let plan = ok(root, PREVIEW);
            plan["held"]["a"].as_str().unwrap().to_owned()
        };
        let with = why();
        assert!(with.contains("google "), "{with}");
        assert!(!with.contains("fake-gws"), "{with}");
        put(root, "workspace.config.yaml", CONFIG);
        for command in [VIEW, &["google", "retry", "a"]] {
            refused(root, command, "gws_binary: fake-gws");
        }
        let without = why();
        let setting = without.find("gws_binary: fake-gws").unwrap();
        assert!(setting < without.find("google ").unwrap(), "{without}");
        assert!(without.ends_with(&with), "{without}");
    }
}

// Issue #59: the event of the record is on the calendar that had the saved ID.
#[test]
fn a_link_retry_is_never_sent_to_a_calendar_that_took_the_name_of_its_own() {
    let tmp = fixture(&json!({"notes":{(ONE):linked(TIMED, "evt-a")}}));
    let root = tmp.path();
    let mut record = insert_record(true, "a", ONE);
    record["googleTaskId"] = json!("evt-a");
    record["status"] = json!("retryNeeded");
    record["attempts"] = json!(1);
    save(root, &record_path("a"), &record);
    config(root, &renamed(CONFIG));
    held(root, "a", "names its calendar by the key");
    assert_eq!(call_count(root), 0);
    assert!(!root.join(LEDGER).exists());
    config(root, CONFIG);
    assert_eq!(viewed_drain(root, &[])["synced"], json!(["a"]));
    converged(root, 1, 1);
}

// From the status, which needs no ledger and no note.
fn name_of(root: &Path, id: &str) -> String {
    let status = ok(root, STATUS);
    let mut rows = status.as_array().unwrap().iter();
    let row = rows.find(|r| r["id"] == id).unwrap();
    format!("{id}={}", row["intent"].as_str().unwrap())
}

#[test]
fn a_drain_refuses_a_name_that_does_not_match_its_record() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}));
    let root = tmp.path();
    for (id, path) in [("a", ONE), ("b", TWO)] {
        save(root, &record_path(id), &insert_record(true, id, path));
    }
    let (a, b) = (name_of(root, "a"), name_of(root, "b"));
    let mut changed = get(root, &record_path("b"));
    changed["calendar"]["summary"] = json!("Changed after the view");
    save(root, &record_path("b"), &changed);
    // The matching record is not sent either.
    for (bad, why) in [
        (b.as_str(), "record b changed since its name was shown"),
        ("c=0", "no outbox record \"c\""),
        ("a", "is not a record name"),
        (a.as_str(), "record a is named twice"),
    ] {
        for head in [DRAIN, VIEW] {
            let args = [head, &["--", &a, bad]].concat();
            refused(root, &args, why);
            refused(
                root,
                &args,
                "google drain --dry-run again, with --settle-only",
            );
        }
    }
    assert_eq!(viewed_drain(root, &[&a])["synced"], json!(["a"]));
    assert_eq!(get(root, &record_path("b")), changed);
    let b = name_of(root, "b");
    assert_eq!(viewed_drain(root, &[&b])["synced"], json!(["b"]));
    // The insert got its event ID, so its old name no longer sends anything,
    // and its new one has nothing left to do.
    refused(
        root,
        &[DRAIN, &["--", &b]].concat(),
        "record b changed since its name was shown",
    );
    let b = name_of(root, "b");
    assert_eq!(viewed_drain(root, &[&b])["synced"], json!([]));
}

// The outcome of a name can change after the view, because it also depends on
// the note, the retry time and the receipt. Settle-only still makes no call.
#[test]
fn a_settle_only_drain_never_calls_for_a_name_that_became_sendable() {
    let outcome = |root: &Path, args: &[&str]| run(root, args)["records"][0]["outcome"].clone();
    let refuses = |root: &Path, name: &str| {
        let before = snapshot(root);
        assert_eq!(outcome(root, &[VIEW, &[name]].concat()), "send");
        let id = name.split_once('=').unwrap().0;
        for named in [&[name][..], &[]] {
            let report = viewed(root, SETTLE_ONLY, named);
            let why = report["held"][id].as_str().unwrap();
            assert!(why.contains("was not sent or changed"), "{report}");
            assert!(why.contains(
                "run google drain --dry-run with the same names, if any, and without --settle-only"
            ));
        }
        assert_eq!(snapshot(root), before);
        assert_eq!(viewed_drain(root, &[name])["synced"], json!([id]));
        assert_eq!(call_count(root), 1);
    };
    // A preparation whose note edit lands after the view.
    let note = |status: &str| {
        format!("---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n")
    };
    let complete = || {
        let mut record = task_delete("a", "x");
        record["op"] = json!("complete");
        record["status"] = json!("prepared");
        record
    };
    let tmp = fixture(&json!({"notes":{(ONE):note("active")}}));
    let root = tmp.path();
    save(root, &record_path("a"), &complete());
    let name = name_of(root, "a");
    assert_eq!(outcome(root, VIEW), "discard");
    put(root, ONE, &note("done"));
    refuses(root, &name);

    // Settle-only still discards one that did not land.
    let tmp = fixture(&json!({"notes":{(ONE):note("active")}}));
    let root = tmp.path();
    save(root, &record_path("a"), &complete());
    let report = viewed(root, SETTLE_ONLY, &[&name_of(root, "a")]);
    assert_eq!(report["discarded"], json!(["a"]));

    // A retry that becomes due, which would also bind the ledger.
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let mut record = persisted_insert(root, "retryNeeded");
    let id = record["id"].as_str().unwrap().to_owned();
    let linked = TIMED.replace("title:", "calendarEventId: desktop-event\ntitle:");
    put(root, ONE, &linked);
    record["nextRetryAt"] = json!("2999-01-01T00:00:00Z");
    save(root, &record_path(&id), &record);
    let name = name_of(root, &id);
    assert_eq!(outcome(root, VIEW), "hold");
    record["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
    save(root, &record_path(&id), &record);
    refuses(root, &name);

    // A receipt settles. Without it the same name would send again.
    let synced = |lost: bool| {
        let queued = || {
            let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
            save(
                tmp.path(),
                &record_path("a"),
                &insert_record(true, "a", ONE),
            );
            tmp
        };
        let first = queued();
        ok(first.path(), DRAIN);
        let tmp = queued();
        let root = tmp.path();
        let empty = get(root, STATE);
        save(root, STATE, &get(first.path(), STATE));
        let name = name_of(root, "a");
        assert_eq!(outcome(root, VIEW), "settle");
        if lost {
            save(root, STATE, &empty);
            refuses(root, &name);
        } else {
            let report = viewed(root, SETTLE_ONLY, &[&name]);
            assert_eq!(report["synced"], json!(["a"]));
            assert_eq!(call_count(root), 1);
        }
    };
    synced(true);
    synced(false);
}

// A failed delete blocks neither an insert for another note nor the delete of
// a task with the same ID on another list.
#[test]
fn a_failed_delete_leaves_later_independent_records_alone() {
    let mut delete = task_delete("b", "shared");
    delete["taskPath"] = json!(TWO);
    delete["googleTaskListId"] = json!("other");
    // Two notes that were deleted one after the other can have had one path.
    let reused = task_delete("b", "another");
    for later in [insert_record(false, "b", TWO), delete, reused] {
        let tmp = pair();
        let root = tmp.path();
        save(root, &record_path("a"), &task_delete("a", "shared"));
        save(root, &record_path("b"), &later);
        let mut state = get(root, STATE);
        state["failOnce"] = json!(["a"]);
        save(root, STATE, &state);
        let report = viewed_drain(root, &[]);
        assert_eq!(report["failed"], json!(["a"]));
        assert_eq!(report["synced"], json!(["b"]));
    }
}

// A preparation that contradicts itself has to be checked by a person. Waiting
// for the receipt of another record does not hide that.
#[test]
fn a_contradictory_preparation_behind_a_receipt_names_both() {
    for landed in [true, false] {
        let note = |status: &str| {
            format!(
                "---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n"
            )
        };
        let tmp = fixture(&json!({"notes":{(ONE):note("active")}}));
        let root = tmp.path();
        let mut first = task_delete("a", "x");
        first["op"] = json!("reopen");
        save(root, &record_path("a"), &first);
        ok(root, DRAIN);
        first["status"] = json!("syncing");
        save(root, &record_path("a"), &first);
        let mut second = task_delete("b", "x");
        second["op"] = json!("complete");
        second["status"] = json!("prepared");
        let status = if landed { "done" } else { "active" };
        put(root, ONE, &note(status));
        let name = |record: &Value| {
            save(root, &record_path("b"), record);
            name_of(root, "b")
        };
        // Without a contradiction it waits, or is dropped if it never landed.
        let row = |name: &str| run(root, &[VIEW, &[name]].concat())["records"][0].clone();
        let plain = row(&name(&second));
        assert_eq!(plain["outcome"], if landed { "hold" } else { "discard" });
        second["attempts"] = json!(1);
        let report = viewed_drain(root, &[&name(&second)]);
        let why = report["held"]["b"].as_str().unwrap();
        assert!(why.contains("attempts is nonzero"), "{landed}: {why}");
        assert!(why.contains("record a has a receipt"), "{landed}: {why}");
        assert_eq!(call_count(root), 1);
    }
}

// The full view holds b because sending a changes the link. Alone, b is sent,
// and the view given the same name says so.
#[test]
fn the_view_with_names_shows_what_that_drain_does() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    for (key, id) in [("a", "accepted"), ("b", "stale")] {
        let mut record = task_upsert(id);
        record["id"] = json!(key);
        save(root, &record_path(key), &record);
    }
    let b = name_of(root, "b");
    let outcome = |args: &[&str]| run(root, args)["records"].as_array().unwrap().clone();
    let full = outcome(VIEW);
    assert_eq!(
        full.iter().map(|r| &r["outcome"]).collect::<Vec<_>>(),
        ["send", "hold"]
    );
    let alone = outcome(&[VIEW, &[b.as_str()]].concat());
    assert_eq!(alone.len(), 1);
    assert_eq!(alone[0]["outcome"], "send");
    let report = viewed_drain(root, &[&b]);
    assert_eq!(report["synced"], json!(["b"]));
    assert_eq!(get(root, &record_path("a"))["status"], "ready");
}

// The first call fails before it binds the note, so the second one, which the
// view held because of that link, is sent.
#[test]
fn a_failed_call_can_free_a_record_the_view_held() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    for (key, id) in [("a", "accepted"), ("b", "stale")] {
        let mut record = task_upsert(id);
        record["id"] = json!(key);
        save(root, &record_path(key), &record);
    }
    let mut state = get(root, STATE);
    state["failOnce"] = json!(["a"]);
    save(root, STATE, &state);
    let report = viewed_drain(root, &[]);
    assert_eq!(report["failed"], json!(["a"]));
    assert_eq!(report["synced"], json!(["b"]));
}

// A view makes no call, so a result that cannot be settled leaves no receipt
// that --settle-only could finish.
#[test]
fn the_view_does_not_take_an_assumed_result_for_a_receipt() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    for key in ["a", "b"] {
        let mut record = task_upsert("old");
        record["id"] = json!(key);
        save(root, &record_path(key), &record);
    }
    let note = "---\ngoogleTaskId: &blank ''\n---\n";
    put(root, "tasks/active/focus.md", note);
    let names = ["a", "b"].map(|id| name_of(root, id));
    let named = [names[0].as_str(), names[1].as_str()];
    let view = run(root, &[VIEW, &["--"], &named].concat());
    let rows = &view["records"];
    assert_eq!(rows[0]["outcome"], "send");
    assert_eq!(rows[1]["outcome"], "hold");
    let why = rows[1]["reason"].as_str().unwrap();
    assert!(why.contains("record a would get a receipt"), "{why}");
    assert!(!why.contains("--settle-only"), "{why}");
    let report = viewed_drain(root, &named);
    let why = report["held"]["b"].as_str().unwrap();
    assert!(why.contains("record a has a receipt"), "{why}");
}

// The view expects the first insert to be held by its note after the call and
// holds the second one. If the call is refused instead, the second one is sent.
#[test]
fn a_refused_insert_can_free_an_insert_the_view_held() {
    for calendar in [true, false] {
        let tmp = pair();
        let root = tmp.path();
        let field = if calendar {
            "calendarEventId"
        } else {
            "googleTaskId"
        };
        let note = TIMED.replace("title:", &format!("{field}: &blank ''\ntitle:"));
        put(root, ONE, &note);
        for (id, path) in [("a", ONE), ("b", TWO)] {
            save(root, &record_path(id), &insert_record(calendar, id, path));
        }
        let mut state = get(root, STATE);
        state["failOnce"] = json!(["a"]);
        save(root, STATE, &state);
        let view = run(root, VIEW);
        assert_eq!(view["records"][1]["outcome"], "hold", "{view}");
        let report = viewed_drain(root, &[]);
        assert_eq!(report["failed"], json!(["a"]), "{report}");
        assert_eq!(report["synced"], json!(["b"]), "{report}");
    }
}

// Two paths can name one note where the volume ignores case. The view follows
// the note, as the drain does.
#[test]
fn the_view_follows_a_note_named_in_another_case() {
    for calendar in [false, true] {
        let tmp = fixture(&parse(INITIAL));
        let root = tmp.path();
        let note = |id: &str| task_upsert(id)["taskPath"].as_str().unwrap().to_owned();
        let other = note("a").replace("focus", "Focus");
        assert_ne!(other, note("a"));
        if !root.join(&other).exists() {
            return;
        }
        for (key, id, path) in [("a", "accepted", note("a")), ("b", "stale", other)] {
            let mut record = if calendar {
                insert_record(true, key, &path)
            } else {
                task_upsert(id)
            };
            record["id"] = json!(key);
            record["taskPath"] = json!(path);
            save(root, &record_path(key), &record);
        }
        let before = snapshot(root);
        let report = viewed_drain(root, &[]);
        assert!(report["held"]["b"].is_string(), "{report}");
        assert_eq!(
            report["synced"].as_array().unwrap().len(),
            usize::from(!calendar)
        );
        if !calendar {
            // The first call fails, so nothing binds the note before the second.
            for (path, raw) in before.iter().filter(|(p, _)| p.is_file()) {
                fs::write(path, raw).unwrap();
            }
            let mut state = get(root, STATE);
            state["failOnce"] = json!(["a"]);
            save(root, STATE, &state);
            let report = viewed_drain(root, &[]);
            assert_eq!(report["synced"], json!(["b"]), "{report}");
        }
    }
}

// Dropping an insert that was never sent makes no call, so it does not wait for
// an unresolved insert of its kind. An insert that is sent does.
#[test]
fn an_unresolved_insert_does_not_hold_a_discard() {
    // The saved calendar ID can have become a key of the settings since.
    for (calendar, key) in [(false, false), (true, false), (true, true)] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        let mut lost = insert_record(calendar, "a", ONE);
        lost["status"] = json!("syncing");
        lost["lastError"] = json!("odd");
        save(root, &record_path("a"), &lost);
        let mut prepared = insert_record(calendar, "m", TWO);
        prepared["status"] = json!("prepared");
        save(root, &record_path("m"), &prepared);
        put(root, TWO, TIMED);
        if key {
            config(root, &renamed(CONFIG));
        }
        let report = viewed_drain(root, &[]);
        assert!(report["held"]["m"].is_string(), "{report}");
        if key {
            // Its own reason, with no other insert before it.
            fs::remove_file(root.join(record_path("a"))).unwrap();
            held(root, "m", "names its calendar by the key");
            save(root, &record_path("a"), &lost);
        }
        fs::remove_file(root.join(TWO)).unwrap();
        let plan = ok(root, PREVIEW);
        assert_eq!(plan["held"]["m"], Value::Null, "{plan}");
        let report = viewed_drain(root, &[]);
        assert_eq!(report["discarded"], json!(["m"]), "{report}");
        assert!(report["held"]["a"].is_string(), "{report}");
        assert_eq!(call_count(root), 0);
    }
}

// A receipt left out of the drain settles later. A newer call for the same
// item would then be followed by the older link.
#[test]
fn a_named_send_waits_for_an_unnamed_receipt_of_the_same_item() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    ok(root, DRAIN);
    let ledger = get(root, LEDGER);
    let event = ledger["events"].as_object().unwrap().keys().next().unwrap();
    let mut patch = insert_record(true, "first", ONE);
    patch["googleTaskId"] = json!(event);
    save(root, &record_path("first"), &patch);
    ok(root, DRAIN);
    // The receipt is saved and the settlement is not.
    let mut unsettled = get(root, &record_path("first"));
    unsettled["status"] = json!("syncing");
    save(root, &record_path("first"), &unsettled);
    patch["id"] = json!("second");
    patch["calendar"]["summary"] = json!("Newer");
    save(root, &record_path("second"), &patch);

    let second = name_of(root, "second");
    let report = viewed_drain(root, &[&second]);
    assert!(
        report["held"]["second"]
            .as_str()
            .is_some_and(|s| s.contains("record first has a receipt")
                && s.contains(&format!(
                    "google drain --settle-only -- {}",
                    name_of(root, "first")
                ))),
        "{report}"
    );
    let first = name_of(root, "first");
    let report = viewed_drain(root, &[&second, &first]);
    assert_eq!(report["synced"], json!(["first", "second"]));

    // With both receipts saved, the older one still settles first.
    let reopen = |id: &str| {
        let mut record = get(root, &record_path(id));
        record["status"] = json!("syncing");
        save(root, &record_path(id), &record);
        record
    };
    let queued = reopen("first");
    reopen("second");
    let waits = |report: &Value, cause: &str| {
        let why = report["held"]["second"].as_str().unwrap();
        assert!(why.contains(cause), "{report}");
        assert_eq!(report["synced"], json!([]));
    };
    let report = viewed_drain(root, &[&name_of(root, "second")]);
    waits(&report, "record first has a receipt");
    // Naming it is not enough while its own settlement is held.
    let mut changed = queued.clone();
    changed["calendar"]["summary"] = json!("Changed after the call");
    save(root, &record_path("first"), &changed);
    let both = || ["first", "second"].map(|id| name_of(root, id));
    let [first, second] = both();
    let report = viewed_drain(root, &[&first, &second]);
    assert!(report["held"]["first"].is_string(), "{report}");
    waits(&report, "record first no longer matches its receipt");
    save(root, &record_path("first"), &queued);
    // A receipt that settles after it does not hold it back.
    let [first, second] = both();
    let report = viewed_drain(root, &[&first]);
    assert_eq!(report["synced"], json!(["first"]));
    let report = viewed_drain(root, &[&second]);
    assert_eq!(report["synced"], json!(["second"]));
}

#[test]
fn an_unnamed_receipt_holds_the_same_task_id_only_in_its_own_list() {
    for (list, waits) in [("other", false), ("list", true), ("@default", true)] {
        let tmp = pair();
        let root = tmp.path();
        save(root, &record_path("a"), &task_delete("a", "shared"));
        assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
        let mut unsettled = get(root, &record_path("a"));
        unsettled["status"] = json!("syncing");
        save(root, &record_path("a"), &unsettled);
        let mut second = task_delete("b", "shared");
        second["taskPath"] = json!(TWO);
        second["googleTaskListId"] = json!(list);
        save(root, &record_path("b"), &second);

        let report = viewed_drain(root, &[&name_of(root, "b")]);
        assert_eq!(report["held"]["b"].is_string(), waits, "{list} {report}");
        assert_eq!(report["synced"] == json!(["b"]), !waits, "{list} {report}");
    }
}

// An insert is queued without an ID, so only its receipt names the item.
#[test]
fn an_unnamed_receipt_holds_an_insert_of_the_same_item_at_another_path() {
    let tmp = pair();
    let root = tmp.path();
    save(root, &record_path("z"), &insert_record(false, "z", ONE));
    assert_eq!(ok(root, DRAIN)["synced"], json!(["z"]));
    let item = get(root, &record_path("z"))["googleTaskId"].clone();
    let mut insert = insert_record(false, "z", ONE);
    insert["status"] = json!("syncing");
    save(root, &record_path("z"), &insert);
    // The receipt of a deletion of that item, from before the note moved.
    let mut delete = task_delete("a", item.as_str().unwrap());
    delete["taskPath"] = json!(TWO);
    delete["googleTaskListId"] = insert["googleTaskListId"].clone();
    save(root, &record_path("a"), &delete);
    let mut state = get(root, STATE);
    let name = name_of(root, "a");
    let intent = name.split_once('=').unwrap().1;
    state["receipts"]["a"] = json!({"intent":intent,"result":item});
    save(root, STATE, &state);

    let report = viewed_drain(root, &[&name_of(root, "z")]);
    let why = report["held"]["z"].as_str().unwrap();
    assert!(why.contains("record a has a receipt"), "{report}");
}

// What waits for a preparation that no command settles or ends is sent to the
// hold of that record, which alone says what to do about it.
fn sent_to_its_hold(why: &str, id: &str) {
    assert!(why.contains("No command settles or ends"), "{why}");
    assert!(why.contains(&format!("go by what it shows for record {id}")));
    for step in ["Restore", "ettle it", "--settle-only"] {
        assert!(!why.contains(step), "{step}: {why}");
    }
    // An insert also quotes that hold, which can say to leave the record.
    let own = why.split(". Also: ").next().unwrap();
    assert!(!own.to_lowercase().contains("leave"), "{why}");
}

#[test]
fn a_change_behind_a_prepared_receipt_of_the_fixture_is_sent_to_its_hold() {
    let tmp = pair();
    let root = tmp.path();
    save(root, &record_path("a"), &insert_record(false, "a", ONE));
    assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
    let item = get(root, &record_path("a"))["googleTaskId"].clone();
    let mut first = insert_record(false, "a", ONE);
    first["status"] = json!("prepared");
    let mut second = task_upsert(item.as_str().unwrap());
    second["id"] = json!("b");
    second["taskPath"] = json!(ONE);
    second["googleTaskListId"] = first["googleTaskListId"].clone();
    save(root, &record_path("b"), &second);
    let mut other = task_delete("c", "unrelated");
    other["taskPath"] = json!(TWO);
    save(root, &record_path("c"), &other);
    for edited in [false, true] {
        if edited {
            first["payload"]["title"] = json!("Edited since");
        }
        save(root, &record_path("a"), &first);
        let own = viewed_drain(root, &[&name_of(root, "a")])["held"]["a"].clone();
        assert_prepared_hold(own.as_str().unwrap(), "a receipt exists");
        // Only a changed record holds what is for another item.
        for id in if edited { &["b", "c"][..] } else { &["b"] } {
            let report = viewed_drain(root, &[&name_of(root, id)]);
            let why = report["held"][id].as_str().unwrap();
            assert_eq!(why.contains("no longer matches"), edited, "{why}");
            sent_to_its_hold(why, "a");
        }
        let all = ok(root, VIEW);
        let mut rows = all["records"].as_array().unwrap().iter();
        let row = rows.find(|row| row["id"] == "a").unwrap();
        assert_eq!(row["reason"], own);
    }
}

#[test]
fn a_link_changed_earlier_in_the_batch_holds_only_the_conflict() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    for (key, id) in [("a", "accepted"), ("b", "stale"), ("c", "independent")] {
        let mut record = task_upsert(id);
        record["id"] = json!(key);
        if key == "c" {
            record["taskPath"] = json!(TWO);
            put(root, TWO, TIMED);
        }
        save(root, &record_path(key), &record);
    }
    let report = held(root, "b", "googleTaskId");
    assert_eq!(report["synced"], json!(["a", "c"]));
    let state = get(root, STATE);
    assert_eq!(state["calls"].as_array().unwrap().len(), 2);
    assert!(state["tasks"].get("stale").is_none());
    assert_eq!(held(root, "b", "googleTaskId")["synced"], json!([]));
    assert_eq!(get(root, STATE), state);
}

#[test]
fn broken_batch_files_stop_before_the_first_effect() {
    let tmp = pair();
    let root = tmp.path();
    ok(root, PUBLISH);
    put(root, &record_path("zz"), "{");
    refused(root, DRAIN, "malformed outbox");
    fs::remove_file(root.join(record_path("zz"))).unwrap();
    put(root, LEDGER, "{");
    refused(root, DRAIN, "invalid calendar ledger");
    fs::remove_file(root.join(LEDGER)).unwrap();
    ok(root, DRAIN);
    converged(root, 2, 2);
}

#[test]
fn merged_ownership_and_times_never_become_insert_or_delete_candidates() {
    let tmp = fixture(&parse(TRACKED));
    let root = tmp.path();
    let path = "tasks/active/a.md";
    let merge = "---\nbase: &base\n  calendarEventId: evt-a\n  calendarStart: '2026-07-21T10:00:00Z'\n<<: *base\n---\n";
    for note in [
        merge,
        "---\n<<: {calendarId: other}\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n",
    ] {
        put(root, path, note);
        refused(root, PREVIEW, "YAML merge");
        refused(root, PUBLISH, "YAML merge");
    }
    let deletion = json!({
        "id":"obsolete","status":"ready","op":"calendarDelete",
        "calendarId":DEFAULT,"googleTaskId":"evt-a","taskPath":path
    });
    save(root, &record_path("obsolete"), &deletion);
    put(root, path, merge);
    let before = snapshot(root);
    held_unscanned(root, "obsolete", "YAML merge");
    assert_eq!(before, snapshot(root));
}

#[test]
fn every_prepared_operation_is_held_even_after_a_move_or_a_local_delete() {
    for op in [
        "complete",
        "reopen",
        "delete",
        "upsert",
        "calendarUpsert",
        "calendarDelete",
    ] {
        let tmp = fixture(&parse(TRACKED));
        let root = tmp.path();
        let path = if op == "calendarDelete" {
            "calendar/d.md"
        } else {
            ONE
        };
        if !op.starts_with("calendar") {
            put(
                root,
                ONE,
                "---\ngoogleTaskId: g\ngoogleTaskListId: l\nstatus: done\n---\n",
            );
            if op == "delete" {
                move_one(root);
            }
        }
        let record = json!({"id":"unconfirmed","status":"prepared","op":op,"taskPath":path,
            "googleTaskId":if op.starts_with("calendar") {"evt-d"} else {"g"},
            "googleTaskListId":"l","calendarId":DEFAULT});
        save(root, &record_path("unconfirmed"), &record);
        let before = snapshot(root);
        if op.starts_with("calendar") {
            assert!(
                ok(root, PREVIEW)["held"]["unconfirmed"]
                    .as_str()
                    .unwrap()
                    .contains("prepared")
            );
        }
        held(root, "unconfirmed", "prepared");
        refused(
            root,
            &["google", "retry", "unconfirmed"],
            "run google drain --dry-run, which shows its next step",
        );
        assert_eq!(snapshot(root), before);
        if op == "delete" {
            fs::remove_file(root.join(MOVED)).unwrap();
            held(root, "unconfirmed", "prepared");
        }
        assert_eq!(get(root, STATE)["calls"], json!([]));
    }
}

#[test]
fn reopening_before_drain_holds_stale_completions_without_a_call() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let note = include_str!("fixtures/active.md");
    put(root, ONE, note);
    let done = ok(
        root,
        &[
            "complete",
            ONE,
            "--expected-revision",
            &hash(note),
            FIXED_DAY,
        ],
    );
    let mut record = pending_for(root, ONE);
    let id = record["id"].as_str().unwrap().to_owned();
    ok(
        root,
        &[
            "reopen",
            done["path"].as_str().unwrap(),
            "--expected-revision",
            done["revision"].as_str().unwrap(),
            FIXED_DAY,
        ],
    );
    held(root, &id, "stale task transition");
    record["status"] = json!("syncing");
    save(root, &record_path(&id), &record);
    move_one(root);
    held(root, &id, "google retry");
    ok(root, &["google", "retry", &id]);
    held(root, &id, "stale task transition");
    assert_eq!(get(root, STATE)["calls"], json!([]));
}

#[test]
fn malformed_upsert_names_the_repair_target() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    put(root, "tasks/active/focus.md", "---\nstatus: [\n---\n");
    save(root, &record_path("patch"), &task_upsert("old"));
    put(
        root,
        TWO,
        "---\nstatus: done\ngoogleTaskId: separate\n---\n",
    );
    save(
        root,
        &record_path("transition"),
        &json!({
            "id":"transition", "op":"complete", "status":"ready",
            "taskPath":ONE, "googleTaskId":"separate"
        }),
    );
    let report = held_unscanned(root, "patch", "repair YAML frontmatter");
    assert_eq!(report["synced"], json!(["transition"]));
    assert!(
        report["held"]["patch"]
            .as_str()
            .unwrap()
            .contains("tasks/active/focus.md")
    );
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

// Maru commits the returned ID to the outbox before either local binding.
fn persisted_insert(root: &Path, status: &str) -> Value {
    ok(root, PUBLISH);
    let mut record = pending_for(root, ONE);
    record["status"] = json!(status);
    record["googleTaskId"] = json!("desktop-event");
    if status == "authBlocked" {
        record["lastError"] =
            json!("provider_outcome_unknown: verify the external result before retry");
    }
    if status == "retryNeeded" {
        record["attempts"] = json!(1);
        record["lastError"] = json!("write_back_failed: interrupted binding");
    }
    save(root, &record_path(record["id"].as_str().unwrap()), &record);
    let mut state = get(root, STATE);
    state["events"] = json!({"desktop-event":record["calendar"]});
    save(root, STATE, &state);
    record
}

#[test]
fn only_a_confirmed_retry_can_patch_a_saved_event_without_a_receipt() {
    for status in ["ready", "syncing", "retryNeeded", "authBlocked"] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        let record = persisted_insert(root, status);
        let id = record["id"].as_str().unwrap();
        for linked in [false, true] {
            if linked {
                put(
                    root,
                    ONE,
                    &TIMED.replace("title:", "calendarEventId: desktop-event\ntitle:"),
                );
                if status == "retryNeeded" {
                    let plan = preview_then_publish(root);
                    assert_eq!(plan["counts"]["pending"], 1);
                    let report = ok(root, DRAIN);
                    assert_eq!(report["synced"], json!([id]), "{report}");
                    assert_eq!(get(root, LEDGER)["events"]["desktop-event"]["relPath"], ONE);
                    assert_eq!(get(root, STATE)["calls"][0]["id"], "desktop-event");
                    converged(root, 1, 1);
                    continue;
                }
            }
            let before = snapshot(root);
            held(root, id, "receipt");
            refused(root, &["google", "retry", id], "receipt");
            assert_eq!(snapshot(root), before);
            assert_eq!(get(root, STATE)["calls"], json!([]));
        }
    }
}

#[test]
fn clearing_only_the_event_id_keeps_a_writeback_retry_held() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    let mut record = pending_for(root, ONE);
    let id = record["id"].as_str().unwrap().to_owned();
    let file = record_path(&id);
    record["status"] = json!("retryNeeded");
    record["attempts"] = json!(1);
    record["googleTaskId"] = json!("unowned");
    record["lastError"] = json!("write_back_failed: interrupted binding");
    record["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
    save(root, &file, &record);
    let verify = "verify the provider has no event created for this note";
    held(root, &id, verify);
    refused(root, &["google", "retry", &id], verify);

    record["googleTaskId"] = json!("");
    save(root, &file, &record);
    let before = snapshot(root);
    held(root, &id, "uncertain");
    refused(root, &["google", "retry", &id], "uncertain");
    assert_eq!(snapshot(root), before);
    assert_eq!(get(root, STATE)["calls"], json!([]));

    // The fixture has never created an event. Model the verified manual repair.
    record.as_object_mut().unwrap().remove("lastError");
    save(root, &file, &record);
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    assert_eq!(
        get(root, &file)["googleTaskId"],
        format!("fake-{}", hash(&id))
    );
    converged(root, 1, 1);
}

// Issue #16: after clearing the ID, a record with no retry time or a future
// one is not due. Following the Q1 hold as written must still send it once.
#[test]
fn following_q1_guidance_sends_a_not_due_insert_once() {
    for error in [None, Some("write_back_failed: interrupted binding")] {
        for retry_at in [None, Some("2999-01-01T00:00:00Z")] {
            let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
            let root = tmp.path();
            ok(root, PUBLISH);
            let mut record = pending_for(root, ONE);
            let id = record["id"].as_str().unwrap().to_owned();
            let file = record_path(&id);
            record["status"] = json!("retryNeeded");
            record["attempts"] = json!(1);
            record["googleTaskId"] = json!("unowned");
            if let Some(error) = error {
                record["lastError"] = json!(error);
            }
            if let Some(at) = retry_at {
                record["nextRetryAt"] = json!(at);
            }
            save(root, &file, &record);
            // What comes after the repair depends on the repaired record.
            let report = held(root, &id, &format!("After either change {NEXT}"));
            let said = report["held"][&id].as_str().unwrap();
            assert!(!said.contains("google retry"), "{said}");

            // The fixture has never created an event. Model the verified
            // repair, then run exactly the steps the hold names.
            record["googleTaskId"] = json!("");
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &file, &record);
            // On another calendar that view names the calendar and no retry.
            let other = CONFIG.replace("default_calendar: team", "default_calendar: other");
            config(root, &other);
            let why = "calendar_destination_not_default";
            let report = held(root, &id, why);
            let said = report["held"][&id].as_str().unwrap();
            assert!(!said.contains("google retry"), "{said}");
            refused(root, &["google", "retry", &id], why);
            config(root, CONFIG);
            held(
                root,
                &id,
                &format!("run google retry {id} and google drain"),
            );
            ok(root, &["google", "retry", &id]);
            let report = ok(root, DRAIN);
            assert_eq!(report["synced"], json!([id]), "{error:?} {retry_at:?}");
            assert_eq!(report["held"], json!({}), "{error:?} {retry_at:?}");
            assert_eq!(
                get(root, &file)["googleTaskId"],
                format!("fake-{}", hash(&id))
            );
            converged(root, 1, 1);
        }
    }
}

#[test]
fn persisted_id_with_a_verified_empty_id_receipt_settles_once() {
    for returned in [None, Some("calendar-returned-id")] {
        replay_saved_insert("events", "calendarEventId", returned);
    }
}

#[test]
fn persisted_task_id_with_a_verified_empty_id_receipt_settles_once() {
    for returned in [None, Some("task-returned-id")] {
        replay_saved_insert("tasks", "googleTaskId", returned);
    }
}

fn replay_saved_insert(collection: &str, link: &str, returned: Option<&str>) {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    if collection == "events" {
        ok(root, PUBLISH);
    } else {
        let mut task = task_upsert("");
        task["taskPath"] = json!(ONE);
        save(root, &record_path("patch"), &task);
    }
    let mut record = pending_for(root, ONE);
    let id = record["id"].as_str().unwrap().to_owned();
    let file = record_path(&id);
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    let mut state = get(root, STATE);
    assert_eq!(state["calls"].as_array().unwrap().len(), 1);
    // Reconstruct the interval after saving the returned ID but before binding.
    put(root, ONE, TIMED);
    if collection == "events" {
        fs::remove_file(root.join(LEDGER)).unwrap();
    }
    if let Some(remote) = returned {
        let generated = state["receipts"][&id]["result"]
            .as_str()
            .unwrap()
            .to_owned();
        let objects = state[collection].as_object_mut().unwrap();
        let object = objects.remove(&generated).unwrap();
        objects.insert(remote.into(), object);
        state["calls"][0]["id"] = json!(remote);
        state["receipts"][&id]["result"] = json!(remote);
        save(root, STATE, &state);
    }
    let remote = state["receipts"][&id]["result"].as_str().unwrap();
    record["googleTaskId"] = json!(remote);
    record["status"] = json!("syncing");
    record["lastError"] =
        json!("provider_outcome_unknown: verify the external result before retry");
    for (field, value, reason) in [
        ("googleTaskId", "wrong-result", "invalid receipt ID"),
        ("googleTaskListId", "changed-list", "different input"),
        ("op", "delete", "different input"),
    ] {
        let mut mismatch = record.clone();
        mismatch[field] = json!(value);
        save(root, &file, &mismatch);
        let before = snapshot(root);
        held(root, &id, reason);
        assert_eq!(snapshot(root), before);
    }
    save(root, &file, &record);
    refused(root, &["google", "retry", &id], "receipt");
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    let note = fs::read_to_string(root.join(ONE)).unwrap();
    let doc = atask_frontmatter::Document::parse(&note).unwrap();
    assert_eq!(doc.field(link).unwrap().as_str(), Some(remote));
    assert_eq!(state[collection].as_object().unwrap().len(), 1);
    assert!(state[collection][remote].is_object());
    if collection == "events" {
        assert_eq!(get(root, LEDGER)["events"][remote]["relPath"], ONE);
        converged(root, 1, 1);
    } else {
        assert_eq!(
            doc.field("googleTaskListId").unwrap().as_str(),
            Some("resolved")
        );
        assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    }
    assert_eq!(get(root, STATE), state);
}

#[test]
fn moved_persisted_insert_prevents_publication_and_drain_until_restored() {
    for status in ["syncing", "ready", "retryNeeded"] {
        let tmp = pair();
        let root = tmp.path();
        let record = persisted_insert(root, status);
        let id = record["id"].as_str().unwrap();
        move_one(root);
        let before = snapshot(root);
        for command in [PREVIEW, PUBLISH] {
            let plan = ok(root, command);
            assert_eq!(plan["counts"]["inserts"], 0);
            assert!(plan["held"][id].as_str().unwrap().contains(ONE));
            assert_eq!(plan["superseded"], json!([]));
        }
        let report = held(root, id, "google drain --dry-run, which shows");
        let reason = report["held"][id].as_str().unwrap();
        assert!(!reason.contains("google retry"), "{reason}");
        assert_eq!(report["held"].as_object().unwrap().len(), 2);
        assert_eq!(snapshot(root), before);
        fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
        held(root, id, "receipt");
        assert_eq!(get(root, &record_path(id)), record);
        // Restoring the path alone does not account for the saved event ID.
        assert_eq!(get(root, STATE)["calls"], json!([]));
    }
}

#[test]
fn a_retry_leaves_the_update_of_a_linked_event_to_the_drain() {
    let tmp = pair();
    let root = tmp.path();
    let id = persisted_insert(root, "retryNeeded")["id"].to_string();
    let id = id.trim_matches('"');
    move_one(root);
    put(root, MOVED, &linked(TIMED, "desktop-event"));
    let retry = &["google", "retry", id];
    refused(
        root,
        retry,
        "google retry does not apply. Run google drain --dry-run",
    );
    let report = viewed_drain(root, &[]);
    assert!(
        report["synced"].as_array().unwrap().contains(&json!(id)),
        "{report}"
    );
}

// Issue #94: without its saved ID the record is an insert. Only the view of that
// record can tell what refuses it.
#[test]
fn after_the_repair_of_a_saved_event_the_view_names_what_refuses_the_insert() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let mut record = insert_record(true, "a", ONE);
    record["googleTaskId"] = json!("unowned");
    record["status"] = json!("retryNeeded");
    record["attempts"] = json!(1);
    save(root, &record_path("a"), &record);
    let entry = json!({"calendarId":DEFAULT,"relPath":ONE,"payload":{},
        "syncedAt":"2026-07-20T00:00:00Z"});
    save(root, LEDGER, &json!({"schema":1,"events":{"other":entry}}));
    let without_retry = |why: &str| {
        let report = held(root, "a", why);
        let reason = report["held"]["a"].as_str().unwrap();
        assert!(!reason.contains("google retry"), "{reason}");
    };
    without_retry(NEXT);
    record["googleTaskId"] = json!("");
    save(root, &record_path("a"), &record);
    let why = "already has event \"other\"";
    without_retry(why);
    refused(root, &["google", "retry", "a"], why);

    save(root, LEDGER, &json!({"schema":1,"events":{}}));
    save(root, &record_path("b"), &insert_record(true, "b", ONE));
    without_retry("duplicate");
    refused(root, &["google", "retry", "a"], "duplicate");
    fs::remove_file(root.join(record_path("b"))).unwrap();

    move_one(root);
    without_retry("has no accessible note");
    refused(root, &["google", "retry", "a"], "has no accessible note");
}

#[test]
fn delete_rechecks_backrefs_even_when_the_original_note_is_gone() {
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    entry["relPath"] = json!(ONE);
    let live = TIMED.replace("title:", "calendarEventId: evt-a\ntitle:");
    let cancelled = live.replace("title:", "status: cancelled\ntitle:");
    let tmp = fixture(&json!({"notes":{(ONE):cancelled,(TWO):TIMED},
        "ledger":{"schema":1,"events":{"evt-a":entry}}}));
    let root = tmp.path();
    let mut state = get(root, STATE);
    state["events"] = json!({"evt-a":entry["payload"]});
    save(root, STATE, &state);
    ok(root, PUBLISH);
    let deletion = pending_for(root, ONE);
    assert_eq!(deletion["op"], "calendarDelete");
    let id = deletion["id"].as_str().unwrap();
    move_one(root);
    put(root, MOVED, &live);
    let report = held(root, id, MOVED);
    assert_eq!(report["synced"].as_array().unwrap().len(), 1);
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
    assert_eq!(get(root, STATE)["events"]["evt-a"], entry["payload"]);
    assert_eq!(get(root, LEDGER)["events"]["evt-a"], entry);
    assert_eq!(fs::read_to_string(root.join(MOVED)).unwrap(), live);
    let before = snapshot(root);
    let preview = ok(root, PREVIEW);
    assert_eq!(preview["superseded"], json!([id]));
    assert_eq!(snapshot(root), before);
    let plan = ok(root, PUBLISH);
    assert_eq!(plan["superseded"], preview["superseded"]);
    assert_eq!(
        rows(&plan),
        json!([{"relPath":MOVED,"action":"patch","eventId":"evt-a"}])
    );
    assert!(!root.join(record_path(id)).exists());
    ok(root, DRAIN);
    assert_eq!(get(root, LEDGER)["events"]["evt-a"]["relPath"], MOVED);
    assert!(
        get(root, STATE)["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|call| call["op"] != "calendarDelete")
    );
    converged(root, 2, 2);
}

fn queued_delete() -> TempDir {
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    entry["relPath"] = json!(ONE);
    let tmp = fixture(
        &json!({"notes":{(ONE):"---\ncalendarEventId: evt-a\ncalendarId: team\nstatus: cancelled\n---\n"},
        "ledger":{"schema":1,"events":{"evt-a":entry}}}),
    );
    let root = tmp.path();
    let mut state = get(root, STATE);
    state["events"] = json!({"evt-a":entry["payload"]});
    save(root, STATE, &state);
    ok(root, PUBLISH);
    tmp
}

#[test]
fn moved_inactive_backrefs_are_cleared_only_on_the_default_calendar() {
    for status in [
        "status: cancelled\ncalendarStart: invalid",
        "status: active",
    ] {
        let tmp = queued_delete();
        let root = tmp.path();
        let deletion = pending_for(root, ONE);
        move_one(root);
        put(
            root,
            MOVED,
            &format!("---\ncalendarEventId: evt-a\ncalendarId: team\n{status}\n---\nBody\n"),
        );
        let foreign = "---\ncalendarEventId: evt-a\ncalendarId: other\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n";
        put(root, TWO, foreign);
        assert_eq!(ok(root, PUBLISH)["superseded"], json!([]));
        let report = ok(root, DRAIN);
        assert_eq!(report["synced"], json!([deletion["id"]]));
        assert_eq!(
            fs::read_to_string(root.join(MOVED)).unwrap(),
            format!("---\n{status}\n---\nBody\n")
        );
        assert_eq!(fs::read_to_string(root.join(TWO)).unwrap(), foreign);
        converged(root, 1, 0);
    }
}

#[test]
fn live_again_only_supersedes_a_provably_unsent_delete() {
    for kind in [
        "unsent",
        "sent",
        "syncing",
        "released",
        "uncertain",
        "receipt",
    ] {
        let tmp = queued_delete();
        let root = tmp.path();
        let mut deletion = pending_for(root, ONE);
        let id = deletion["id"].as_str().unwrap().to_owned();
        match kind {
            "sent" => deletion["attempts"] = json!(1),
            "syncing" | "released" => deletion["status"] = json!("syncing"),
            "uncertain" => deletion["lastError"] = json!("provider_outcome_unknown: interrupted"),
            "receipt" => {
                let ledger = get(root, LEDGER);
                ok(root, DRAIN);
                save(root, LEDGER, &ledger);
            }
            _ => (),
        }
        save(root, &record_path(&id), &deletion);
        if kind == "released" {
            ok(root, &["google", "retry", &id]);
        }
        put(
            root,
            ONE,
            &TIMED.replace("title:", "calendarEventId: evt-a\ntitle:"),
        );
        let before = snapshot(root);
        let preview = ok(root, PREVIEW);
        assert_eq!(snapshot(root), before);
        let plan = ok(root, PUBLISH);
        assert_eq!(plan["superseded"], preview["superseded"]);
        if kind == "unsent" {
            assert_eq!(plan["superseded"], json!([id]));
            assert_eq!(plan["counts"]["patches"], 1);
            ok(root, DRAIN);
            converged(root, 1, 1);
        } else {
            assert_eq!(plan["superseded"], json!([]));
            assert_eq!(ok(root, DRAIN)["synced"], json!([]));
            assert_eq!(snapshot(root), before);
        }
    }
}

#[test]
fn retry_does_not_turn_an_empty_id_attempt_into_an_unsent_insert() {
    for prior_error in [None, Some("previous attempt failed")] {
        let tmp = pair();
        let root = tmp.path();
        ok(root, PUBLISH);
        let mut record = pending_for(root, ONE);
        let id = record["id"].as_str().unwrap().to_owned();
        record["status"] = json!("retryNeeded");
        if let Some(error) = prior_error {
            record["lastError"] = json!(error);
        }
        save(root, &record_path(&id), &record);
        ok(root, &["google", "retry", &id]);
        move_one(root);
        let plan = ok(root, PUBLISH);
        assert_eq!(plan["superseded"], json!([]));
        assert!(plan["held"][&id].as_str().unwrap().contains(ONE));
        assert_eq!(held(root, &id, "google drain")["synced"], json!([]));
        assert_eq!(get(root, STATE)["calls"], json!([]));
    }
}

#[test]
fn foreign_backref_cannot_block_or_receive_an_owned_deletion() {
    let tmp = queued_delete();
    let root = tmp.path();
    let deletion = pending_for(root, ONE);
    fs::remove_file(root.join(record_path(deletion["id"].as_str().unwrap()))).unwrap();
    move_one(root);
    let foreign = "---\ncalendarEventId: evt-a\ncalendarId: other\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n";
    put(root, TWO, foreign);
    let plan = ok(root, PREVIEW);
    assert_eq!(plan["counts"]["skippedForeign"], 1);
    assert_eq!(plan["counts"]["deletes"], 1);
    ok(root, PUBLISH);
    assert_eq!(pending_for(root, MOVED)["op"], "calendarDelete");
    ok(root, DRAIN);
    assert_eq!(fs::read_to_string(root.join(TWO)).unwrap(), foreign);
    assert!(
        !fs::read_to_string(root.join(MOVED))
            .unwrap()
            .contains("calendarEventId")
    );
    converged(root, 1, 0);
}

// The fixture compares the paths as they are written: the entry of a note that
// is gone does not hold a new note whose path differs only in case.
#[test]
fn the_fixture_plans_a_note_beside_the_entry_of_another_spelling() {
    let gone = "tasks/active/A.md";
    let tmp = fixture(&json!({"notes":{(gone):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    ok(root, DRAIN);
    fs::remove_file(root.join(gone)).unwrap();
    put(root, "tasks/active/a.md", TIMED);
    let plan = ok(root, PREVIEW);
    assert_eq!(plan["held"], json!({}), "{plan}");
    assert_eq!(plan["counts"]["inserts"], 1, "{plan}");
    assert_eq!(plan["counts"]["deletes"], 1, "{plan}");
}

fn task_delete(key: &str, remote: &str) -> Value {
    json!({"id":key,"op":"delete","status":"ready","attempts":0,
        "taskPath":ONE,"googleTaskId":remote,"googleTaskListId":"list"})
}

#[test]
fn ready_delete_checks_both_links_after_a_move_and_keeps_processing() {
    let tmp = pair();
    let root = tmp.path();
    put(
        root,
        ONE,
        "---\ngoogleTaskId: linked\ngoogleTaskListId: list\n---\n",
    );
    move_one(root);
    let state = json!({"schema":"atask.fake.v1","tasks":{"linked":{},"gone":{}},"calls":[]});
    save(root, STATE, &state);
    save(root, &record_path("a"), &task_delete("a", "linked"));
    save(root, &record_path("b"), &task_delete("b", "gone"));
    let report = held(root, "a", "linked");
    assert_eq!(report["synced"], json!(["b"]));
    assert_eq!(get(root, STATE)["tasks"], json!({"linked":{}}));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
    put(
        root,
        MOVED,
        "---\ngoogleTaskId: linked\ngoogleTaskListId: different\n---\n",
    );
    assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
}

#[test]
fn only_due_retries_are_sent_and_prepared_receipts_stay_held() {
    let tmp = pair();
    let root = tmp.path();
    for (key, date) in [
        ("due", "2000-01-01T00:00:00Z"),
        ("future", "2999-01-01T00:00:00Z"),
    ] {
        let mut record = task_delete(key, key);
        record["status"] = json!("retryNeeded");
        record["nextRetryAt"] = json!(date);
        save(root, &record_path(key), &record);
    }
    assert_eq!(
        held(root, "future", "retryNeeded")["synced"],
        json!(["due"])
    );
    let mut prepared = task_delete("due", "due");
    prepared["status"] = json!("prepared");
    save(root, &record_path("due"), &prepared);
    assert_eq!(held(root, "due", "prepared")["synced"], json!([]));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

#[test]
fn interrupted_records_require_receipts_or_explicit_release() {
    for (status, error, why) in [
        ("syncing", None, "google retry"),
        ("authBlocked", None, "google retry"),
        ("retryNeeded", None, "google retry"),
        (
            "ready",
            Some("provider_outcome_unknown: pending"),
            "restore its receipt",
        ),
        (
            "retryNeeded",
            Some("provider_succeeded_local_commit_failed: interrupted"),
            "restore its receipt",
        ),
        (
            "syncing",
            Some("write_back_failed: interrupted"),
            "restore its receipt",
        ),
    ] {
        let tmp = pair();
        let root = tmp.path();
        let mut record = task_delete("a", "gone");
        record["status"] = json!(status);
        record["lastError"] = json!(error);
        save(root, &record_path("a"), &record);
        held(root, "a", why);
        assert_eq!(get(root, STATE)["calls"], json!([]));
        if error.is_some() {
            refused(root, &["google", "retry", "a"], why);
        } else {
            ok(root, &["google", "retry", "a"]);
            assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
            record["lastError"] = json!("provider_succeeded_local_commit_failed: interrupted");
            save(root, &record_path("a"), &record);
            refused(root, &["google", "retry", "a"], "receipt");
            assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
        }
    }
}

#[test]
fn unrecognized_errors_require_verification_before_manual_retry() {
    for (status, error) in [
        ("retryNeeded", "gws_spawn_failed: fixture detail"),
        (
            "retryNeeded",
            "upsert_task_missing_recreating: fixture detail",
        ),
        ("retryNeeded", "429 fixture detail"),
        ("authBlocked", "authentication required: fixture detail"),
        ("syncing", "future_outcome: fixture detail"),
        ("ready", "network unreachable: fixture detail"),
    ] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        let mut record = insert_record(true, "pending", ONE);
        record["status"] = json!(status);
        record["lastError"] = json!(error);
        if status == "retryNeeded" {
            record["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
        }
        let file = record_path("pending");
        save(root, &file, &record);
        let before = snapshot(root);
        let report = held(root, "pending", "unrecognized lastError");
        let reason = report["held"]["pending"].as_str().unwrap();
        assert!(
            reason.contains("google status") && !reason.contains("fixture detail"),
            "{reason}"
        );
        let next = format!(
            "Verify nothing was applied for this record, then check that its original note is at the record's taskPath (put it back if it moved; if another note is there, keep the record held), clear lastError and {NEXT}"
        );
        assert!(reason.contains(&next), "{reason}");
        refused(root, &["google", "retry", "pending"], &next);
        assert_eq!(snapshot(root), before);
        assert_eq!(get(root, STATE)["calls"], json!([]));

        // Model manual repair after checking the fixture's empty call log.
        record.as_object_mut().unwrap().remove("lastError");
        save(root, &file, &record);
        if status != "ready" {
            ok(root, &["google", "retry", "pending"]);
        }
        assert_eq!(ok(root, DRAIN)["synced"], json!(["pending"]));
        converged(root, 1, 1);
    }
}

#[test]
fn provider_rejections_leave_no_changes_that_leak_into_the_next_record() {
    let tmp = pair();
    let root = tmp.path();
    let mut insert = task_upsert("");
    insert["id"] = json!("a");
    insert["taskPath"] = json!(ONE);
    insert["attempts"] = json!(3);
    save(root, &record_path("a"), &insert);
    put(root, TWO, "---\nstatus: done\ngoogleTaskId: invalid\n---\n");
    save(
        root,
        &record_path("b"),
        &json!({"id":"b","op":"complete","taskPath":TWO,
        "status":"ready","googleTaskId":"invalid"}),
    );
    save(root, &record_path("c"), &task_delete("c", "independent"));
    let collision = format!("fake-{}", hash("a"));
    let tasks = json!({(collision):{"title":"keep"},"invalid":false});
    save(
        root,
        STATE,
        &json!({"schema":"atask.fake.v1","tasks":tasks}),
    );
    let queued = || ["a", "b"].map(|id| fs::read(root.join(record_path(id))).unwrap());
    let before = queued();
    // The fake provider refuses these calls, which the view cannot foresee.
    for synced in [json!(["c"]), json!([])] {
        let report = run(root, DRAIN);
        assert_eq!(report["synced"], synced);
        for (id, why) in [("a", "collision"), ("b", "invalid fake task")] {
            assert!(report["held"][id].as_str().unwrap().contains(why));
        }
        assert_eq!(queued(), before);
    }
    let state = get(root, STATE);
    assert_eq!(state["tasks"], tasks);
    assert_eq!(state["calls"].as_array().unwrap().len(), 1);
    assert_eq!(state["calls"][0]["record"], "c");
    assert_eq!(state["receipts"].as_object().unwrap().len(), 1);
}

#[test]
fn receipt_resumes_failed_task_and_calendar_binding_without_repeating_the_effect() {
    for calendar in [true, false] {
        let tmp = pair();
        let root = tmp.path();
        let field = if calendar {
            "calendarEventId"
        } else {
            "googleTaskId"
        };
        put(
            root,
            ONE,
            &TIMED.replace("title:", &format!("{field}: &blank ''\ntitle:")),
        );
        for (id, note) in [("a", ONE), ("b", TWO)] {
            save(root, &record_path(id), &insert_record(calendar, id, note));
        }
        // The later delete must still run after the binding fails.
        save(root, &record_path("c"), &task_delete("c", "independent"));
        let before = fs::read(root.join(record_path("b"))).unwrap();
        // The call succeeds in this drain and only then the binding fails. The
        // view lists that call and holds the insert behind it.
        let report = viewed_drain(root, &[]);
        assert!(
            report["held"]["a"]
                .as_str()
                .unwrap()
                .contains("google drain"),
            "{report}"
        );
        assert_eq!(report["synced"], json!(["c"]));
        assert!(report["held"]["b"].as_str().unwrap().contains("insert a"));
        assert_eq!(fs::read(root.join(record_path("b"))).unwrap(), before);
        let state = get(root, STATE);
        let id = state["receipts"]["a"]["result"].as_str().unwrap();
        assert_eq!(state["calls"].as_array().unwrap().len(), 2);
        assert_eq!(state["calls"][1]["record"], "c");
        if calendar {
            assert!(!root.join(LEDGER).exists());
        }
        // The insert behind it repeats why the receipt could not be settled.
        let report = held(root, "b", "receipt saved but local settlement failed");
        let why = report["held"]["a"].as_str().unwrap();
        assert_eq!(
            report["held"]["b"],
            format!("insert a remains unresolved. {why}")
        );
        assert_eq!(state, get(root, STATE));
        put(root, ONE, TIMED);
        assert_eq!(ok(root, DRAIN)["synced"], json!(["a", "b"]));
        assert!(fs::read_to_string(root.join(ONE)).unwrap().contains(id));
        let after = get(root, STATE);
        assert_eq!(after["calls"].as_array().unwrap().len(), 3);
        assert_eq!(after["calls"][2]["record"], "b");
        assert_eq!(
            after[if calendar { "events" } else { "tasks" }]
                .as_object()
                .unwrap()
                .len(),
            2
        );
        if calendar {
            converged(root, 3, 2);
        }
    }
}

#[test]
fn title_fallback_removes_only_the_last_extension() {
    let tmp = fixture(&json!({"notes":{}}));
    let root = tmp.path();
    let note = "---\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n";
    put(root, "tasks/active/Focus.MD", note);
    put(root, "tasks/active/focus.md.md", note);
    ok(root, PUBLISH);
    assert_eq!(
        pending_for(root, "tasks/active/Focus.MD")["calendar"]["summary"],
        "Focus"
    );
    assert_eq!(
        pending_for(root, "tasks/active/focus.md.md")["calendar"]["summary"],
        "focus.md"
    );
    ok(root, DRAIN);
    converged(root, 2, 2);
}

#[test]
fn ignored_notes_veto_calendar_deletes_without_becoming_sync_inputs() {
    let live = TIMED.replace("title:", "calendarEventId: evt-a\ntitle:");
    for (ignore, note, blocked) in [
        (".maruignore", live.as_str(), true),
        (".anchorignore", live.as_str(), true),
        (".maruignore", "---\ntitle: [\n---\n", true),
        (
            ".maruignore",
            "---\n<<: {calendarEventId: evt-a}\n---\n",
            true,
        ),
        (".maruignore", "invalid encoding", true),
        (".maruignore", "---\ncalendarEventId: evt-a\n---\n", false),
        (
            ".maruignore",
            "---\ncalendarEventId: evt-a\nstatus: cancelled\ncalendarStart: '2026-07-21T10:00:00Z'\n---\n",
            false,
        ),
    ] {
        let tmp = queued_delete();
        let root = tmp.path();
        let deletion = pending_for(root, ONE);
        let id = deletion["id"].as_str().unwrap();
        fs::remove_file(root.join(record_path(id))).unwrap();
        move_one(root);
        put(root, ignore, MOVED);
        if note == "invalid encoding" {
            fs::write(root.join(MOVED), [255]).unwrap();
        } else {
            put(root, MOVED, note);
        }
        put(root, TWO, TIMED);
        let before = snapshot(root);
        let preview = ok(root, PREVIEW);
        assert_eq!(snapshot(root), before);
        assert_eq!(preview["counts"]["deletes"], usize::from(!blocked));
        assert_eq!(preview["counts"]["patches"], 0);
        assert_eq!(preview["counts"]["inserts"], 1);
        let plan = ok(root, PUBLISH);
        assert_eq!(plan["actions"], preview["actions"]);
        assert_eq!(plan["held"], preview["held"]);
        if blocked {
            assert!(
                plan["held"]["calendarDelete:evt-a"]
                    .as_str()
                    .unwrap()
                    .contains(MOVED)
            );
            // A delete queued before the note moved must be rechecked at drain.
            save(root, &record_path(id), &deletion);
            assert_eq!(held(root, id, MOVED)["synced"].as_array().unwrap().len(), 1);
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
            assert!(get(root, STATE)["events"]["evt-a"].is_object());
            assert!(get(root, LEDGER)["events"]["evt-a"].is_object());
            assert_eq!(
                fs::read(root.join(MOVED)).unwrap(),
                before[&root.join(MOVED)]
            );
        } else {
            assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 2);
            assert!(get(root, STATE)["events"].get("evt-a").is_none());
            assert!(get(root, LEDGER)["events"].get("evt-a").is_none());
        }
    }
}

#[test]
fn task_delete_requires_the_recorded_parent_even_when_every_root_is_missing() {
    let tmp = fixture(&json!({"notes":{}}));
    let root = tmp.path();
    save(root, &record_path("a"), &task_delete("a", "removed"));
    for dir in [None, Some("calendar"), Some("tasks")] {
        if let Some(dir) = dir {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let report = held(root, "a", "restore");
        assert!(report["held"]["a"].as_str().unwrap().contains(ONE));
        assert_eq!(get(root, STATE)["calls"], json!([]));
    }
    fs::create_dir(root.join("tasks/active")).unwrap();
    assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

#[test]
fn task_upsert_requires_explicit_links_before_using_a_merged_note() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let note = "tasks/active/focus.md";
    let merged = "---\n<<: {googleTaskId: old, googleTaskListId: resolved}\n---\n";
    put(root, note, merged);
    save(root, &record_path("patch"), &task_upsert(""));
    let before = snapshot(root);
    held_unscanned(root, "patch", "YAML merge");
    assert_eq!(before, snapshot(root));
    assert_eq!(get(root, STATE)["calls"], json!([]));
    put(
        root,
        note,
        "---\ngoogleTaskId: old\ngoogleTaskListId: resolved\n---\n",
    );
    save(root, &record_path("patch"), &task_upsert("old"));
    assert_eq!(ok(root, DRAIN)["synced"], json!(["patch"]));
    assert_eq!(get(root, STATE)["calls"][0]["id"], "old");
}

#[test]
fn task_delete_needs_distinct_explicit_lists_for_the_same_task_id() {
    for (record_list, note_list) in [
        (Some("list"), None),
        (None, Some("list")),
        (None, Some("@default")),
        (Some("@default"), Some("list")),
        (Some("list"), Some("@default")),
        (Some(" "), Some("list")),
        (None, None),
    ] {
        let tmp = pair();
        let root = tmp.path();
        let mut record = task_delete("a", "shared");
        if let Some(list) = record_list {
            record["googleTaskListId"] = json!(list);
        } else {
            record.as_object_mut().unwrap().remove("googleTaskListId");
        }
        save(root, &record_path("a"), &record);
        let list = note_list.map_or(String::new(), |s| format!("googleTaskListId: '{s}'\n"));
        put(
            root,
            TWO,
            &format!("---\ngoogleTaskId: shared\n{list}---\n"),
        );
        let before = snapshot(root);
        let blank = record_list == Some(" ");
        held(root, "a", if blank { "task list" } else { "linked" });
        assert_eq!(before, snapshot(root));
        assert_eq!(get(root, STATE)["calls"], json!([]));
    }
}

fn preview_then_publish(root: &Path) -> Value {
    let before = snapshot(root);
    let mut preview = ok(root, PREVIEW);
    assert_eq!(snapshot(root), before);
    preview["dryRun"] = json!(false);
    assert_eq!(ok(root, PUBLISH), preview);
    preview
}

#[test]
fn ledger_moves_precede_insert_checks_and_unrelated_work_still_publishes() {
    let other = "tasks/active/independent.md";
    for moved in [None, Some("tasks/active/a0.md"), Some(TWO), Some(MOVED)] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        ok(root, PUBLISH);
        ok(root, DRAIN);
        let state = get(root, STATE);
        let event = state["calls"][0]["id"].as_str().unwrap();
        let original = fs::read_to_string(root.join(ONE)).unwrap();
        if let Some(path) = moved {
            put(root, path, &original.replace("Initial", "Edited"));
        }
        let ignored = moved == Some(MOVED);
        if ignored {
            put(root, ".maruignore", MOVED);
        }
        put(root, ONE, TIMED);
        put(root, other, TIMED);
        let plan = preview_then_publish(root);
        assert_eq!(pending_for(root, other)["op"], "calendarUpsert");
        let key = format!("calendarInsert:{ONE}");
        if moved.is_none() || ignored {
            assert!(plan["held"][&key].as_str().unwrap().contains(event));
            assert_eq!(plan["counts"]["inserts"], 1);
            assert_eq!(plan["counts"]["deletes"], usize::from(!ignored));
            if ignored {
                assert!(plan["held"][format!("calendarDelete:{event}")].is_string());
                ok(root, DRAIN);
                assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
                assert_eq!(get(root, STATE)["events"][event], state["events"][event]);
                assert_eq!(get(root, LEDGER)["events"][event]["relPath"], ONE);
                assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), TIMED);
            } else {
                ok(root, DRAIN);
                assert!(get(root, STATE)["events"].get(event).is_none());
                assert_eq!(preview_then_publish(root)["counts"]["inserts"], 1);
                ok(root, DRAIN);
                converged(root, 4, 2);
                let ledger = get(root, LEDGER);
                assert_eq!(
                    ledger["events"]
                        .as_object()
                        .unwrap()
                        .values()
                        .filter(|entry| entry["relPath"] == ONE)
                        .count(),
                    1
                );
            }
        } else {
            assert_eq!(plan["held"], json!({}));
            assert_eq!(plan["counts"]["inserts"], 2);
            assert_eq!(plan["counts"]["patches"], 1);
            assert_eq!(
                get(root, LEDGER)["events"][event]["relPath"].as_str(),
                moved
            );
            ok(root, DRAIN);
            assert_eq!(get(root, STATE)["events"][event]["summary"], "Edited");
            converged(root, 4, 3);
        }
    }
}

#[test]
fn receipt_settlement_precedes_same_kind_insert_holds_in_either_order() {
    for calendar in [false, true] {
        for (a, b) in [("aa", "zz"), ("zz", "aa")] {
            for saved in [false, true] {
                for receipt in [false, true] {
                    for moved in [false, true] {
                        check_interrupted_insert(calendar, a, b, saved, receipt, moved);
                    }
                }
            }
        }
    }
}

fn check_interrupted_insert(
    calendar: bool,
    a: &str,
    b: &str,
    saved: bool,
    receipt: bool,
    moved: bool,
) {
    let tmp = pair();
    let root = tmp.path();
    let collection = if calendar { "events" } else { "tasks" };
    let mut original = insert_record(calendar, a, ONE);
    save(root, &record_path(a), &original);
    assert_eq!(ok(root, DRAIN)["synced"], json!([a]));
    let committed = get(root, STATE);
    let remote = committed["receipts"][a]["result"].as_str().unwrap();
    // Lose the binding after the call, optionally losing the receipt as well.
    put(root, ONE, TIMED);
    if calendar {
        fs::remove_file(root.join(LEDGER)).unwrap();
    }
    if moved {
        fs::create_dir_all(root.join("tasks/backlog")).unwrap();
        fs::rename(root.join(ONE), root.join(MOVED)).unwrap();
    }
    if !receipt {
        let mut unknown = committed.clone();
        unknown["receipts"] = json!({});
        save(root, STATE, &unknown);
    }
    original["status"] = json!("syncing");
    if saved {
        original["googleTaskId"] = json!(remote);
    }
    save(root, &record_path(a), &original);
    save(
        root,
        &record_path(b),
        &insert_record(calendar, b, if moved { MOVED } else { ONE }),
    );
    save(
        root,
        &record_path("other"),
        &insert_record(calendar, "other", TWO),
    );
    let before = snapshot(root);
    let report = ok(root, DRAIN);
    assert!(report["held"][b].is_string(), "{report}");
    let b_file = root.join(record_path(b));
    assert_eq!(fs::read(&b_file).unwrap(), before[&b_file]);
    let settled = receipt && !moved;
    if settled {
        assert_eq!(report["synced"], json!([a, "other"]));
    } else {
        assert!(report["held"][a].is_string(), "{report}");
        assert!(
            report["held"]["other"].as_str().unwrap().contains(a),
            "{report}"
        );
        assert_eq!(snapshot(root), before);
        if saved && !receipt {
            refused(root, &["google", "retry", a], "receipt");
        }
    }
    let state = get(root, STATE);
    let count = 1 + usize::from(settled);
    assert_eq!(state["calls"].as_array().unwrap().len(), count);
    assert_eq!(state[collection].as_object().unwrap().len(), count);
    assert!(state[collection][remote].is_object());
    if !settled {
        // Reconcile the stray duplicate and restore the original evidence.
        fs::remove_file(&b_file).unwrap();
        if moved {
            fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
        }
        save(root, STATE, &committed);
        assert_eq!(ok(root, DRAIN)["synced"], json!([a, "other"]));
    }
    assert!(fs::read_to_string(root.join(ONE)).unwrap().contains(remote));
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    let state = get(root, STATE);
    assert_eq!(state["calls"].as_array().unwrap().len(), 2);
    assert_eq!(state["calls"][1]["record"], "other");
    assert_eq!(state[collection].as_object().unwrap().len(), 2);
    if calendar {
        assert_eq!(get(root, LEDGER)["events"][remote]["relPath"], ONE);
    }
}

#[test]
fn retry_releases_empty_ids_and_known_failures_without_deadlock() {
    for calendar in [false, true] {
        // File names sort a-1.json before a.json. Replay orders by ID.
        for (a, b) in [("a", "a-1"), ("a-1", "a")] {
            let tmp = pair();
            let root = tmp.path();
            let mut interrupted = insert_record(calendar, a, ONE);
            interrupted["status"] = json!("syncing");
            save(root, &record_path(a), &interrupted);
            save(root, &record_path(b), &insert_record(calendar, b, TWO));
            let before = snapshot(root);
            held(root, b, &format!("google retry {a}"));
            assert_eq!(snapshot(root), before);
            ok(root, &["google", "retry", a]);
            let mut state = get(root, STATE);
            state["failOnce"] = json!([a, b]);
            save(root, STATE, &state);
            assert_eq!(ok(root, DRAIN)["failed"], json!(["a", "a-1"]));
            for id in [a, b] {
                ok(root, &["google", "retry", id]);
            }
            assert_eq!(ok(root, DRAIN)["synced"], json!(["a", "a-1"]));
            let state = get(root, STATE);
            assert_eq!(state["calls"].as_array().unwrap().len(), 4);
            assert_eq!(
                state[if calendar { "events" } else { "tasks" }]
                    .as_object()
                    .unwrap()
                    .len(),
                2
            );
        }
    }
}

#[test]
fn task_retry_requires_a_link_for_an_interrupted_saved_id() {
    let tmp = pair();
    let root = tmp.path();
    let mut a = insert_record(false, "a", ONE);
    a["status"] = json!("syncing");
    a["googleTaskId"] = json!("saved");
    save(root, &record_path("a"), &a);
    save(root, &record_path("b"), &insert_record(false, "b", TWO));
    refused(root, &["google", "retry", "a"], "no live link");
    held(root, "b", NEXT);
    // The advice never replaces a newer link.
    put(root, ONE, "---\ngoogleTaskId: newer\n---\n");
    held(root, "a", "If it has a different ID");
    // The advice asks for the list too.
    put(root, ONE, "---\ngoogleTaskId: saved\n---\n");
    refused(root, &["google", "retry", "a"], "no live link");
    let linked = "---\ngoogleTaskId: saved\ngoogleTaskListId: resolved\n---\n";
    put(root, ONE, linked);
    // The view names the retry now. A drain would send the other insert.
    let view = ok(root, VIEW)["records"].to_string();
    assert!(
        view.contains("run google retry a and google drain"),
        "{view}"
    );
    ok(root, &["google", "retry", "a"]);
    save(
        root,
        &record_path("stray"),
        &insert_record(false, "stray", ONE),
    );
    let report = held(root, "stray", "googleTaskId");
    assert_eq!(report["synced"], json!(["a", "b"]));
    assert_eq!(get(root, STATE)["tasks"].as_object().unwrap().len(), 2);
}

// Issue #94: with the link back "b" is no longer held, so the next drain would send
// it too. The view has to show that first.
#[test]
fn a_failed_record_without_its_note_or_link_leads_to_the_view() {
    for saved in ["saved", ""] {
        let tmp = pair();
        let root = tmp.path();
        let whole = if saved.is_empty() {
            "---\ntitle: T\n---\n"
        } else {
            "---\ngoogleTaskId: saved\ngoogleTaskListId: resolved\n---\n"
        };
        put(root, ONE, "---\ntitle: T\n---\n");
        if saved.is_empty() {
            fs::remove_file(root.join(ONE)).unwrap();
        }
        let mut a = insert_record(false, "a", ONE);
        a["status"] = json!("retryNeeded");
        a["attempts"] = json!(1);
        a["googleTaskId"] = json!(saved);
        save(root, &record_path("a"), &a);
        let why = || {
            let view = ok(root, VIEW);
            view["records"][0]["reason"].as_str().unwrap().to_owned()
        };
        assert!(why().contains(NEXT), "{}", why());
        assert!(!why().contains("google retry"), "{}", why());
        if !saved.is_empty() {
            // Linked, but not at the path to which the step sends the person.
            put(root, MOVED, whole);
            assert!(why().contains(NEXT), "{}", why());
            assert!(!why().contains("google retry"), "{}", why());
            fs::remove_file(root.join(MOVED)).unwrap();
            // The link is right, but the note cannot be read.
            let merged = whole.replacen("---\n", "---\n<<: {tags: [x]}\n", 1);
            put(root, ONE, &merged);
            // The same for an interrupted one.
            for status in ["syncing", "retryNeeded"] {
                a["status"] = json!(status);
                save(root, &record_path("a"), &a);
                assert!(why().contains("Expand the YAML merge"), "{}", why());
                assert!(why().contains(NEXT), "{}", why());
            }
            #[cfg(unix)]
            {
                fs::remove_file(root.join(ONE)).unwrap();
                std::os::unix::fs::symlink(root.join(TWO), root.join(ONE)).unwrap();
                assert!(why().contains("unsafe workspace path"), "{}", why());
                fs::remove_file(root.join(ONE)).unwrap();
            }
        }
        put(root, ONE, "---\n<<: {tags: [x]}\n---\n");
        assert!(why().contains("Expand the YAML merge"), "{}", why());
        put(root, ONE, whole);
        save(root, &record_path("b"), &insert_record(false, "b", TWO));
        let retry = "run google retry a and google drain";
        assert!(why().contains(retry), "{}", why());
        ok(root, &["google", "retry", "a"]);
        assert_eq!(viewed_drain(root, &[])["synced"], json!(["a", "b"]));
    }
}

#[test]
fn unfinished_inserts_do_not_block_other_kinds_updates_or_deletes() {
    for calendar in [false, true] {
        for (a, b) in [("aa", "zz"), ("zz", "aa")] {
            let tmp = pair();
            let root = tmp.path();
            let mut pending = insert_record(calendar, a, ONE);
            pending["status"] = json!("retryNeeded");
            pending["lastError"] = json!("provider_outcome_unknown: interrupted");
            save(root, &record_path(a), &pending);
            save(root, &record_path(b), &insert_record(calendar, b, TWO));
            save(
                root,
                &record_path("independent"),
                &insert_record(!calendar, "independent", ONE),
            );
            let path = "tasks/active/linked.md";
            let linked = "---\ngoogleTaskId: existing\ngoogleTaskListId: resolved\n---\n";
            put(root, path, linked);
            let mut patch = insert_record(false, "patch", path);
            patch["googleTaskId"] = json!("existing");
            save(root, &record_path("patch"), &patch);
            save(root, &record_path("delete"), &task_delete("delete", "old"));
            let report = held(root, b, a);
            assert_eq!(report["synced"], json!(["delete", "independent", "patch"]));
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 3);
            held(root, a, "uncertain");
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 3);
        }
    }
}

#[test]
fn missing_task_update_blocks_only_while_its_saved_id_is_unlinked() {
    for (a, b) in [("aa", "zz"), ("zz", "aa")] {
        let tmp = pair();
        let root = tmp.path();
        let mut update = insert_record(false, a, "tasks/active/deleted.md");
        update["googleTaskId"] = json!("existing");
        save(root, &record_path(a), &update);
        save(root, &record_path(b), &insert_record(false, b, TWO));
        let before = snapshot(root);
        held(root, b, &format!("insert {a}"));
        assert_eq!(snapshot(root), before);
        // No list is the default one, so this is another task.
        let note = "---\ngoogleTaskId: existing\n---\n";
        put(root, ONE, note);
        held(root, b, &format!("insert {a}"));
        let note = note.replacen("---\n", "---\ngoogleTaskListId: resolved\n", 1);
        put(root, ONE, &note);
        assert_eq!(held(root, a, "Restore")["synced"], json!([b]));
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
    }
}

fn check_replacement_note(calendar: bool, saved: bool, ignored: bool) {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let file = record_path("insert");
    let mut record = insert_record(calendar, "insert", ONE);
    save(root, &file, &record);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["insert"]));
    let state = get(root, STATE);
    let remote = &state["receipts"]["insert"]["result"];
    record["status"] = json!("syncing");
    if saved {
        record["googleTaskId"] = remote.clone();
    }
    save(root, &file, &record);
    let archive = "tasks/archive/original.md";
    fs::create_dir(root.join("tasks/archive")).unwrap();
    fs::rename(root.join(ONE), root.join(archive)).unwrap();
    put(root, ONE, "---\ntitle: Replacement\n---\n");
    if ignored {
        put(root, ".maruignore", archive);
    }
    let before = snapshot(root);
    held(root, "insert", archive);
    assert_eq!(snapshot(root), before);
    fs::remove_file(root.join(ONE)).unwrap();
    fs::rename(root.join(archive), root.join(ONE)).unwrap();
    assert_eq!(ok(root, DRAIN)["synced"], json!(["insert"]));
    assert_eq!(get(root, &file)["googleTaskId"], *remote);
    assert_eq!(get(root, STATE), state);
    assert_eq!(state["calls"].as_array().unwrap().len(), 1);
    if calendar {
        converged(root, 1, 1);
    }
}

#[test]
fn task_receipt_rejects_replacement_notes() {
    for saved in [false, true] {
        for ignored in [false, true] {
            check_replacement_note(false, saved, ignored);
        }
    }
}

#[test]
fn calendar_receipt_rejects_replacement_notes() {
    for saved in [false, true] {
        for ignored in [false, true] {
            check_replacement_note(true, saved, ignored);
        }
    }
}

#[test]
fn ready_task_binding_checks_every_other_note_before_the_call() {
    let tmp = pair();
    let root = tmp.path();
    let mut record = insert_record(false, "patch", ONE);
    record["googleTaskId"] = json!("existing");
    save(root, &record_path("patch"), &record);
    put(root, ".anchorignore", TWO);
    for field in [
        "",
        "googleTaskListId: resolved",
        "googleTaskListId: '@default'",
        "googleTaskListId: [invalid]",
    ] {
        put(
            root,
            TWO,
            &format!("---\ngoogleTaskId: existing\n{field}\n---\n"),
        );
        let before = snapshot(root);
        held(root, "patch", TWO);
        assert_eq!(snapshot(root), before);
    }
    put(
        root,
        TWO,
        "---\ngoogleTaskId: existing\ngoogleTaskListId: distinct\n---\n",
    );
    put(root, ONE, "---\ngoogleTaskListId: distinct\n---\n");
    let before = snapshot(root);
    held(root, "patch", TWO);
    assert_eq!(snapshot(root), before);
    put(root, ONE, TIMED);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["patch"]));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

#[test]
fn invalid_note_timezone_uses_the_configured_default() {
    let tmp = fixture(&json!({"notes":{}}));
    let root = tmp.path();
    let local = "---\ntimezone: No/Such_Zone\ncalendarStart: '2026-07-21T10:00'\n---\n";
    put(root, ONE, local);
    preview_then_publish(root);
    let event = pending_for(root, ONE);
    assert_eq!(event["calendar"]["timeZone"], "Asia/Seoul");
    assert_eq!(event["calendar"]["startIso"], "2026-07-21T10:00:00+09:00");
    put(root, ONE, &local.replace("2026-07-21T10:00", "bad-start"));
    refused(root, PREVIEW, "invalid local time");
}

#[test]
fn unreadable_ignored_links_hold_receipt_binding_but_not_a_first_insert_or_linked_update() {
    for calendar in [false, true] {
        let tmp = pair();
        let root = tmp.path();
        let file = record_path("bind");
        let mut record = insert_record(calendar, "bind", ONE);
        put(root, ".maruignore", TWO);
        put(root, TWO, "---\ntitle: [\n---\n");
        save(root, &file, &record);
        assert_eq!(ok(root, DRAIN)["synced"], json!(["bind"]));
        let provider = get(root, STATE);
        let linked = fs::read_to_string(root.join(ONE)).unwrap();
        record["status"] = json!("syncing");
        save(root, &file, &record);
        put(root, ONE, TIMED);
        for invalid in ["---\ntitle: [\n---\n", "---\n<<: {title: Hidden}\n---\n"] {
            put(root, TWO, invalid);
            let before = snapshot(root);
            held(root, "bind", TWO);
            assert_eq!(snapshot(root), before);
        }
        put(root, TWO, TIMED);
        assert_eq!(ok(root, DRAIN)["synced"], json!(["bind"]));
        assert_eq!(get(root, STATE), provider);
        assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), linked);
        put(root, TWO, "---\ntitle: [\n---\n");
        let mut update = insert_record(calendar, "update", ONE);
        update["googleTaskId"] = provider["receipts"]["bind"]["result"].clone();
        save(root, &record_path("update"), &update);
        assert_eq!(ok(root, DRAIN)["synced"], json!(["update"]));
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn malformed_task_links_hold_deletes_until_repaired_even_in_ignored_notes() {
    for ignored in [false, true] {
        for (field, repair) in [
            ("googleTaskId: [g1]", "googleTaskId: null"),
            ("googleTaskId: {id: g1}", "googleTaskId: ''"),
            ("googleTaskId: 3", "googleTaskId: null"),
            (
                "googleTaskId: g1\ngoogleTaskListId: [list]",
                "googleTaskId: ''\ngoogleTaskListId: null",
            ),
        ] {
            let tmp = pair();
            let root = tmp.path();
            if ignored {
                put(root, ".maruignore", TWO);
            }
            put(root, TWO, &format!("---\n{field}\n---\n"));
            save(
                root,
                STATE,
                &json!({"schema":"atask.fake.v1","tasks":{"g1":{"title":"keep"}},"calls":[]}),
            );
            save(root, &record_path("remove"), &task_delete("remove", "g1"));
            let before = snapshot(root);
            let report = held(root, "remove", TWO);
            assert!(
                report["held"]["remove"]
                    .as_str()
                    .unwrap()
                    .contains("Restore a single ID")
            );
            assert_eq!(snapshot(root), before);
            assert_eq!(get(root, STATE)["calls"], json!([]));
            assert_eq!(get(root, STATE)["tasks"]["g1"]["title"], "keep");
            put(root, TWO, &format!("---\n{repair}\n---\n"));
            assert_eq!(ok(root, DRAIN)["synced"], json!(["remove"]));
            assert_eq!(get(root, STATE)["tasks"], json!({}));
            assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
        }
    }
}

#[test]
fn malformed_unrelated_notes_do_not_prevent_completion_or_reopening() {
    let tmp = pair();
    let root = tmp.path();
    put(
        root,
        ONE,
        "---\ngoogleTaskId: g1\ngoogleTaskListId: [list]\n---\n",
    );
    put(root, "tasks/active/bad.md", "---\ntitle: [\n---\n");
    fs::write(root.join("tasks/active/unreadable.md"), [255]).unwrap();
    for (op, status, remote) in [
        ("complete", "done", "completed"),
        ("reopen", "active", "needsAction"),
    ] {
        put(
            root,
            TWO,
            &format!("---\nstatus: {status}\ngoogleTaskId: g1\ngoogleTaskListId: list\n---\n"),
        );
        let mut record = task_delete(op, "g1");
        record["op"] = json!(op);
        save(root, &record_path(op), &record);
        // The calendar plan reads every note, so it cannot be made.
        refusal(root, PREVIEW);
        assert_eq!(viewed_drain(root, &[])["synced"], json!([op]));
        assert_eq!(get(root, STATE)["tasks"]["g1"]["status"], remote);
    }
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 2);
}

#[test]
fn malformed_links_cannot_release_an_interrupted_task_insert() {
    let tmp = pair();
    let root = tmp.path();
    let mut pending = insert_record(false, "pending", ONE);
    pending["googleTaskId"] = json!("g1");
    pending["status"] = json!("syncing");
    save(root, &record_path("pending"), &pending);
    save(root, &record_path("new"), &insert_record(false, "new", TWO));
    put(
        root,
        ONE,
        "---\ngoogleTaskId: g1\ngoogleTaskListId: {bad: list}\n---\n",
    );
    let before = snapshot(root);
    held(root, "new", "pending");
    refused(
        root,
        &["google", "retry", "pending"],
        "invalid googleTaskListId",
    );
    assert_eq!(snapshot(root), before);
}

#[test]
fn malformed_calendar_note_names_the_repair_and_drain_step() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    let record = pending_for(root, ONE);
    let id = record["id"].as_str().unwrap();
    put(root, ONE, "---\ntitle: [\n---\n");
    let before = snapshot(root);
    let report = held_unscanned(root, id, ONE);
    let reason = report["held"][id].as_str().unwrap();
    assert!(reason.contains("frontmatter") && reason.contains("google drain"));
    assert_eq!(snapshot(root), before);
    put(root, ONE, TIMED);
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    converged(root, 1, 1);
}

#[test]
fn unlinked_saved_ids_block_new_inserts_in_every_state_and_order() {
    for calendar in [false, true] {
        let objects = if calendar { "events" } else { "tasks" };
        for status in ["ready", "authBlocked", "retryNeeded", "syncing", "prepared"] {
            for (saved, new) in [("aa", "zz"), ("zz", "aa")] {
                let tmp = pair();
                let root = tmp.path();
                let mut original = insert_record(calendar, saved, ONE);
                original["status"] = json!(status);
                original["googleTaskId"] = json!("remote");
                let mut provider = get(root, STATE);
                provider[objects] = json!({"remote":{"summary":"Existing"}});
                save(root, STATE, &provider);
                save(root, &record_path(saved), &original);
                save(root, &record_path(new), &insert_record(calendar, new, ONE));
                let before = snapshot(root);
                let report = held(root, new, &format!("insert {saved}"));
                let replayed = !calendar && status == "ready";
                if replayed {
                    assert_eq!(report["synced"], json!([saved]));
                    assert_eq!(get(root, STATE)["calls"][0]["id"], "remote");
                    assert!(
                        fs::read_to_string(root.join(ONE))
                            .unwrap()
                            .contains("remote")
                    );
                } else {
                    assert!(report["held"][saved].is_string());
                    assert_eq!(snapshot(root), before);
                }
                let state = get(root, STATE);
                assert_eq!(
                    state["calls"].as_array().unwrap().len(),
                    usize::from(replayed)
                );
                assert_eq!(state[objects].as_object().unwrap().len(), 1);
                assert!(state[objects]["remote"].is_object());
                let after = snapshot(root);
                assert_eq!(ok(root, DRAIN)["synced"], json!([]));
                assert_eq!(snapshot(root), after);
            }
        }
    }
}

#[test]
fn claimed_transitions_require_maru_but_receipts_settle_locally() {
    for (op, status) in [("complete", "done"), ("reopen", "active")] {
        let tmp = pair();
        let root = tmp.path();
        let claim = ".maru/task-execution/t1.json";
        let file = record_path(op);
        let mut record = task_delete(op, "g1");
        record["op"] = json!(op);
        save(root, &file, &record);
        put(
            root,
            TWO,
            &format!(
                "---\ntaskId: t1\nstatus: {status}\ngoogleTaskId: g1\ngoogleTaskListId: list\n---\n"
            ),
        );
        for lifecycle in ["active", "released"] {
            save(
                root,
                claim,
                &json!({"taskId":"t1","taskPath":TWO,"lifecycle":lifecycle}),
            );
            let before = snapshot(root);
            let result = held(root, op, "execution claim");
            assert!(result["held"][op].as_str().unwrap().contains("Maru"));
            assert_eq!(snapshot(root), before);
            assert_eq!(get(root, STATE)["calls"], json!([]));
        }
        fs::remove_file(root.join(claim)).unwrap();
        assert_eq!(ok(root, DRAIN)["synced"], json!([op]));
        let provider = get(root, STATE);
        assert_eq!(provider["calls"].as_array().unwrap().len(), 1);
        save(root, &file, &record);
        save(
            root,
            claim,
            &json!({"taskId":"t1","taskPath":TWO,"lifecycle":"released"}),
        );
        assert_eq!(ok(root, DRAIN)["synced"], json!([op]));
        assert_eq!(get(root, STATE), provider);
        assert_eq!(get(root, claim)["lifecycle"], "released");
    }
}

#[test]
fn missing_transition_names_the_unreadable_note_and_repair() {
    for op in ["complete", "reopen"] {
        let tmp = pair();
        let root = tmp.path();
        let mut record = task_delete(op, "123");
        record["op"] = json!(op);
        save(root, &record_path(op), &record);
        for (scanned, note) in [
            (true, "---\ngoogleTaskId: 123\n---\n"),
            (false, "---\ntitle: [\n---\n"),
        ] {
            put(root, TWO, note);
            let before = snapshot(root);
            let report = if scanned {
                held(root, op, "task not found")
            } else {
                held_unscanned(root, op, "task not found")
            };
            let reason = report["held"][op].as_str().unwrap();
            assert!(reason.contains(TWO), "{reason}");
            assert!(
                reason.contains("Restore a single ID") || reason.contains("repair YAML"),
                "{reason}"
            );
            assert_eq!(snapshot(root), before);
        }
    }
}

#[test]
fn linked_updates_allow_new_inserts_in_both_orders() {
    for calendar in [false, true] {
        for (existing, new) in [("aa", "zz"), ("zz", "aa")] {
            let tmp = pair();
            let root = tmp.path();
            save(
                root,
                &record_path("initial"),
                &insert_record(calendar, "initial", ONE),
            );
            ok(root, DRAIN);
            let remote = get(root, STATE)["calls"][0]["id"].clone();
            let mut patch = insert_record(calendar, existing, ONE);
            patch["googleTaskId"] = remote.clone();
            let field = if calendar { "calendar" } else { "payload" };
            let title = if calendar { "summary" } else { "title" };
            patch[field][title] = json!("Changed");
            save(root, &record_path(existing), &patch);
            save(root, &record_path(new), &insert_record(calendar, new, TWO));
            assert_eq!(ok(root, DRAIN)["synced"], json!(["aa", "zz"]));
            let state = get(root, STATE);
            let objects = &state[if calendar { "events" } else { "tasks" }];
            assert_eq!(objects.as_object().unwrap().len(), 2);
            assert_eq!(objects[remote.as_str().unwrap()][title], "Changed");
            assert_eq!(state["calls"].as_array().unwrap().len(), 3);
        }
    }
}

// The table supplies the expected disposition, call delta and IDs. Construct
// provider state independently of those outputs, including interrupted writes.
#[test]
fn recovery_matrix() {
    let mut seen = BTreeSet::new();
    for line in include_str!("../docs/outbox-recovery.md").lines() {
        let Some(body) = line.strip_prefix("| ").and_then(|s| s.strip_suffix(" |")) else {
            continue;
        };
        if body.starts_with("Case |") || body.starts_with("--- |") {
            continue;
        }
        let cols: [&str; 11] = body.split(" | ").collect::<Vec<_>>().try_into().unwrap();
        assert!(seen.insert(cols[0]), "duplicate case {line}");
        eprintln!("{line}");
        recovery_case(cols);
    }
    assert_eq!(seen.len(), 191);
}

fn assert_prepared_hold(reason: &str, cause: &str) {
    assert!(
        reason.contains(cause)
            && reason.contains("Reconcile the original note with the outbox")
            && reason.contains("Reset attempts to 0 and clear")
            && reason.contains("only after verifying the change was never sent")
            && reason.contains(NEXT)
            && !reason.contains("instead of retry"),
        "{reason}"
    );
}

// Preview must report every hold that the next drain reports, also with another
// insert queued before or after the record.
fn preview_matches_drain(root: &Path, case: &str, extra: Option<&str>) {
    let tmp = TempDir::new().unwrap();
    let copy = tmp.path();
    for (path, raw) in snapshot(root) {
        let target = copy.join(path.strip_prefix(root).unwrap());
        if path.is_dir() {
            fs::create_dir_all(target).unwrap();
            continue;
        }
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, raw).unwrap();
    }
    if let Some(id) = extra {
        put(copy, "calendar/extra.md", TIMED);
        save(
            copy,
            &record_path(id),
            &insert_record(true, id, "calendar/extra.md"),
        );
    }
    let plan = ok(copy, PREVIEW);
    let report = ok(copy, DRAIN);
    for id in [Some(case), extra].into_iter().flatten() {
        assert_eq!(
            plan["held"][id], report["held"][id],
            "{case} with {extra:?}"
        );
    }
}

fn recovery_case(row: [&str; 11]) {
    let [
        case,
        op,
        status,
        marker,
        receipt,
        key,
        location,
        result,
        calls,
        final_ids,
        _,
    ] = row;
    let tmp = fixture(&json!({"notes":{}}));
    let root = tmp.path();
    let calendar = op.starts_with("calendar");
    let deleting = matches!(op, "delete" | "calendarDelete");
    let collection = if calendar { "events" } else { "tasks" };
    let saved = if key == "-" { "" } else { key };
    let generated = format!("fake-{}", hash(case));
    let id = if saved.is_empty() {
        generated.as_str()
    } else {
        saved
    };
    let mut r = match op {
        "calendarDelete" => json!({"id":case,"taskPath":ONE,"calendarId":DEFAULT}),
        "upsert" | "calendarUpsert" => insert_record(calendar, case, ONE),
        _ => task_delete(case, saved),
    };
    r["op"] = json!(op);
    r["status"] = json!(status);
    r["googleTaskId"] = json!(saved);
    r["attempts"] = json!(u32::from(
        location.contains("attempts 1") || matches!(marker, "failure" | "writeback")
    ));
    if marker != "-" {
        r["lastError"] = json!(match marker {
            "unknown" => "provider_outcome_unknown: interrupted",
            "commit" => "provider_succeeded_local_commit_failed: rejected",
            "writeback" => "write_back_failed: interrupted",
            "failure" => "simulated failure",
            _ => panic!("unknown error marker {marker}"),
        });
    }
    if location.ends_with(", due") {
        r["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
    } else if location.contains("future retry") {
        r["nextRetryAt"] = json!("2999-01-01T00:00:00Z");
    }
    let file = record_path(case);
    save(root, &file, &r);
    if op == "reopen" {
        let mut previous = task_delete("prior", "T");
        previous["op"] = json!("complete");
        previous["status"] = json!("synced");
        previous["createdAt"] = json!("2026-01-01T00:00:00Z");
        previous["updatedAt"] = previous["createdAt"].clone();
        save(root, &record_path("prior"), &previous);
    }

    let event = insert_record(true, case, ONE)["calendar"].clone();
    let mut provider = get(root, STATE);
    provider[collection] = json!({});
    if (receipt != "-" || !saved.is_empty()) && !(deleting && receipt == "yes") {
        provider[collection][id] = match op {
            "calendarUpsert" | "calendarDelete" => event.clone(),
            "complete" if receipt == "yes" => json!({"status":"completed"}),
            "reopen" if receipt == "yes" => json!({"status":"needsAction"}),
            "upsert" => r["payload"].clone(),
            _ => json!({}),
        };
    }
    if receipt != "-" {
        let mut intent = json!([
            case,
            op,
            ONE,
            saved,
            r["googleTaskListId"],
            r["calendarId"],
            r["calendar"],
            r["payload"]
        ]);
        if matches!(op, "upsert" | "calendarUpsert") && matches!(key, "T" | "U") {
            intent[3] = json!(""); // Original insert before the ID was persisted.
        }
        if matches!(case, "S22" | "M65") {
            intent[2] = json!(MOVED);
        }
        let returned = if matches!(case, "A38" | "S21" | "S44") {
            "wrong"
        } else {
            id
        };
        provider["receipts"][case] = json!({"intent":hash(&intent.to_string()),"result":returned});
    }
    save(root, STATE, &provider);
    if key == "E" {
        save(
            root,
            LEDGER,
            &json!({"schema":1,"events":{"E":{
                "relPath":ONE,"calendarId":DEFAULT,"payload":event
            }}}),
        );
    }

    if !location.contains("parent gone") {
        fs::create_dir_all(root.join("tasks/active")).unwrap();
    }
    let note = if location.starts_with("completed") {
        "tasks/archive/one.md"
    } else if case == "S41" {
        "calendar/current.md"
    } else if case == "M66" {
        "calendar/ignored.md"
    } else if location.starts_with("moved") {
        MOVED
    } else {
        ONE
    };
    if !matches!(
        location.split(',').next().unwrap(),
        "gone" | "missing" | "deleted"
    ) {
        if calendar {
            calendar_case_note(root, case, note, location, key, id);
        } else {
            task_case_note(root, case, note, location);
        }
    }
    if case == "P16" {
        put(root, ".maruignore", MOVED);
        put(root, MOVED, "---\ngoogleTaskId: [T]\n---\n");
    }

    let ws = Workspace::open_fixture(root).unwrap();
    let before = snapshot(root);
    if calendar {
        let mut preview =
            serde_json::to_value(ws.calendar_sync(None, false, None).unwrap()).unwrap();
        assert_eq!(snapshot(root), before);
        preview["dryRun"] = json!(false);
        assert_eq!(
            serde_json::to_value(ws.calendar_sync(None, true, None).unwrap()).unwrap(),
            preview
        );
        if result == "replaced" {
            assert_eq!(preview["superseded"], json!([case]));
            assert_eq!(get(root, LEDGER)["events"][id]["relPath"], note);
        } else {
            assert_eq!(preview["superseded"], json!([]));
            assert_eq!(snapshot(root), before, "unexpected publication for {case}");
            if final_ids.starts_with("move ") || (result == "sent" && key == "U") {
                assert!(preview["held"][case].is_null(), "{preview}");
            }
        }
    }
    if calendar && result != "replaced" {
        for extra in [None, Some("00"), Some("zz")] {
            preview_matches_drain(root, case, extra);
        }
    }
    let report = ok(root, DRAIN);
    let state = get(root, STATE);
    assert_eq!(
        state["calls"].as_array().unwrap().len(),
        calls.parse::<usize>().unwrap(),
        "{report}"
    );
    if calls == "0" {
        assert_eq!(state, provider);
    } else {
        assert_eq!(state["calls"][0]["id"], id);
        assert_eq!(state["calls"][0]["op"], op);
        assert_eq!(state["receipts"][case]["result"], id);
    }
    match result {
        "held" => {
            let reason = report["held"][case].as_str().unwrap();
            assert!(reason.contains(". "), "{reason}");
            match case {
                "P25" => assert!(reason.contains("saved event ID"), "{reason}"),
                "P32" | "P38" => assert_prepared_hold(reason, "a receipt exists"),
                "P33" => assert_prepared_hold(reason, "lastError is set"),
                "P34" => assert_prepared_hold(reason, "attempts is nonzero"),
                _ => {}
            }
            if matches!(case, "S04" | "S31") {
                assert!(
                    reason.contains("confirm the event")
                        && reason.contains("link it")
                        && reason.contains("Only clear the record's ID if the event does not belong to that note, because replay then creates a new event")
                        && !reason.contains("write_back_failed:")
                        && reason.contains("google drain"),
                    "{reason}"
                );
            }
            if matches!(case, "S05" | "S36") {
                assert!(
                    reason.contains("link it")
                        && reason.contains("does not belong")
                        && reason
                            .contains("verify the provider has no event created for this note")
                        && reason.contains(
                            "clear both the record's ID and the write_back_failed: marker"
                        )
                        && reason.contains("remove lastError")
                        && reason.contains(NEXT)
                        && reason.contains("creates a new event"),
                    "{reason}"
                );
            }
            assert_eq!(final_ids, "same");
            assert_eq!(snapshot(root), before);
        }
        "replaced" => {
            assert_eq!(final_ids, "keep E");
            assert!(!root.join(&file).exists());
            assert_eq!(report["synced"], json!([]));
        }
        "local" if final_ids == "discard" => {
            assert_eq!(report["discarded"], json!([case]));
            let mut expected = before.clone();
            expected.remove(&root.join(&file));
            assert_eq!(snapshot(root), expected);
        }
        "local" | "sent" => {
            assert_eq!(report["synced"], json!([case]), "{report}");
            let stored = get(root, &file);
            assert_eq!(stored["status"], "synced");
            assert_eq!(stored["googleTaskId"], id);
            let queued_path = if key == "U" && result == "sent" {
                note
            } else {
                ONE
            };
            assert_eq!(stored["taskPath"], queued_path);
            let objects = state[collection].as_object().unwrap();
            assert_eq!(objects.len(), usize::from(!deleting));
            let link = if calendar {
                "calendarEventId"
            } else {
                "googleTaskId"
            };
            let raw = fs::read_to_string(root.join(note)).unwrap_or_default();
            let fields = atask_frontmatter::Document::parse(&raw).unwrap();
            match final_ids {
                "completed" | "needsAction" => {
                    assert_eq!(objects[id]["status"], final_ids);
                    assert_eq!(fields.field(link).unwrap(), id);
                    assert_eq!(fields.field("googleTaskListId").unwrap(), "list");
                }
                "remove E" | "remove U" | "remove T" => {
                    assert!(!objects.contains_key(id));
                    assert!(fields.field(link).is_none() && fields.field("calendarId").is_none());
                    if calendar {
                        assert_eq!(get(root, LEDGER)["events"], json!({}));
                    }
                }
                "move E" | "move N" | "move U" | "bind T" | "bind N" | "bind U" | "bind E" => {
                    assert_eq!(
                        final_ids.split_once(' ').unwrap().1,
                        if key == "-" { "N" } else { key }
                    );
                    assert!(objects.contains_key(id));
                    assert_eq!(fields.field(link).unwrap(), id);
                    if calendar {
                        let ledger = get(root, LEDGER);
                        assert_eq!(ledger["events"].as_object().unwrap().len(), 1);
                        let entry = &ledger["events"][id];
                        assert_eq!(entry["relPath"], note);
                        assert_eq!(entry["calendarId"], DEFAULT);
                        assert_eq!(entry["payload"], r["calendar"]);
                        if final_ids.starts_with("move ") {
                            assert_eq!(
                                fs::read(root.join(note)).unwrap(),
                                before[&root.join(note)]
                            );
                            assert!(!root.join(ONE).exists());
                        } else {
                            assert_eq!(fields.field("calendarId").unwrap(), DEFAULT);
                        }
                    } else {
                        assert_eq!(fields.field("googleTaskListId").unwrap(), "resolved");
                    }
                }
                _ => panic!("unknown final IDs {final_ids}"),
            }
        }
        _ => panic!("unknown outcome {result}"),
    }
    let after = snapshot(root);
    let again = ok(root, DRAIN);
    assert_eq!(again["synced"], json!([]));
    assert_eq!(again["discarded"], json!([]), "{case}");
    assert_eq!(snapshot(root), after);
}

fn task_case_note(root: &Path, case: &str, note: &str, location: &str) {
    let mut raw = String::from("---\ntaskId: task\n");
    let status = match case {
        "P01" | "A39" => "DoNe",
        "P03" => "ACTIVE",
        "P04" => "dOnE",
        "P05" => "",
        "P06" => "[active]",
        "P07" | "P34" | "P40" | "A10" | "A18" | "A19" | "A38" => "done",
        "A01" => "DONE",
        "A02" => "open",
        _ => "active",
    };
    if !status.is_empty() {
        raw.push_str(&format!("status: {status}\n"));
    }
    if case == "P09" {
        raw.push_str("googleTaskId: different\ngoogleTaskListId: list\n");
    } else if case == "A09" {
        put(
            root,
            TWO,
            "---\ngoogleTaskId: T\ngoogleTaskListId: resolved\n---\n",
        );
    } else if !location.contains("unlinked") {
        let list = if location.contains("default list") {
            "@default"
        } else if location.contains("linked T") {
            "resolved"
        } else {
            "list"
        };
        raw.push_str(&format!("googleTaskId: T\ngoogleTaskListId: '{list}'\n"));
    }
    raw.push_str("---\n");
    put(root, note, &raw);
    if location.contains("claim") && !location.contains("unclaimed") {
        let lifecycle = if location.contains("released") {
            "released"
        } else {
            "active"
        };
        save(
            root,
            ".maru/task-execution/task.json",
            &json!({"lifecycle":lifecycle,"taskPath":note}),
        );
    }
}

fn calendar_case_note(root: &Path, case: &str, note: &str, location: &str, key: &str, id: &str) {
    let mut raw = String::from("---\ntitle: Initial\n");
    if !matches!(case, "P27" | "M67") {
        let hour = if case == "M08" { "11" } else { "10" };
        raw.push_str(&format!("calendarStart: '2026-07-21T{hour}:00:00Z'\n"));
    }
    if location.starts_with("completed") || location.contains("DoNe") {
        raw.push_str("status: DoNe\n");
    } else if case == "P26" {
        raw.push_str("status: CaNcElLeD\n");
    } else if location.contains("cancelled") {
        raw.push_str("status: cancelled\n");
    }
    if case == "S24" {
        raw.push_str("calendarEventId: different\n");
    } else if key == "E"
        || location.contains("linked U")
        || location.contains("linked N")
        || matches!(case, "M59" | "M61" | "M64")
    {
        raw.push_str(&format!("calendarEventId: {id}\n"));
    }
    if matches!(case, "M61" | "S36") {
        raw.push_str("calendar_event_id: different\n");
    }
    if matches!(case, "M62" | "S37") {
        raw.push_str("calendarId: other\n");
    }
    if case == "S41" {
        raw.push_str(&format!("calendarId: {DEFAULT}\n"));
    }
    raw.push_str("---\n");
    put(root, note, &raw);
    match case {
        "A32" | "M61" | "M66" | "S36" | "S40" => put(root, ".maruignore", note),
        "S23" => put(
            root,
            MOVED,
            &TIMED.replace("title:", "calendarEventId: U\ntitle:"),
        ),
        "M59" | "S35" => {
            put(root, ".maruignore", "calendar/second.md");
            put(root, "calendar/second.md", &raw);
        }
        "M60" => put(root, ONE, "---\ntitle: Replacement\n---\n"),
        "M64" | "S39" => {
            put(root, ".maruignore", "calendar/broken.md");
            put(
                root,
                "calendar/broken.md",
                "---\ncalendarEventId: [N]\n---\n",
            );
        }
        _ => {}
    }
}

#[test]
fn missing_note_does_not_mask_conflicting_preparation_evidence() {
    let tmp = fixture(&json!({"notes":{}}));
    let root = tmp.path();
    fs::create_dir_all(root.join("tasks/active")).unwrap();
    let mut record = insert_record(true, "pending", ONE);
    record["status"] = json!("prepared");
    record["attempts"] = json!(1);
    record["lastError"] = json!("provider_outcome_unknown: interrupted");
    record["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
    save(root, &record_path("pending"), &record);
    let before = snapshot(root);
    let plan = preview_then_publish(root);
    let report = held(root, "pending", "prepared");
    assert_eq!(plan["held"]["pending"], report["held"]["pending"]);
    let reason = report["held"]["pending"].as_str().unwrap();
    for cause in [
        "attempts is nonzero",
        "lastError is set",
        "nextRetryAt is set",
    ] {
        assert_prepared_hold(reason, cause);
    }
    assert_eq!(snapshot(root), before);
}

#[test]
fn unlisted_recovery_states_stay_held_without_releasing_new_inserts() {
    for (status, field, value, cause) in [
        (
            "prepared",
            "nextRetryAt",
            json!("2000-01-01T00:00:00Z"),
            "prepared",
        ),
        ("prepared", "attempts", json!("0"), "prepared"),
        (
            "ready",
            "lastError",
            json!({"detail":"interrupted"}),
            "uncertain",
        ),
        (
            "retryNeeded",
            "lastError",
            json!("future_outcome: unknown"),
            "uncertain",
        ),
    ] {
        let tmp = pair();
        let root = tmp.path();
        let mut record = insert_record(true, "pending", ONE);
        record["status"] = json!(status);
        if status == "retryNeeded" {
            record["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
        }
        record[field] = value;
        save(root, &record_path("pending"), &record);
        save(
            root,
            &record_path("second"),
            &insert_record(true, "second", TWO),
        );
        let before = snapshot(root);
        let plan = preview_then_publish(root);
        let report = held(root, "pending", cause);
        for result in [plan, report] {
            let reason = result["held"]["pending"].as_str().unwrap();
            match field {
                "nextRetryAt" => assert_prepared_hold(reason, "nextRetryAt is set"),
                "attempts" => assert_prepared_hold(reason, "attempts is missing or invalid"),
                _ => {}
            }
            assert!(
                reason.contains(cause) && reason.contains("google drain"),
                "{reason}"
            );
        }
        assert_eq!(snapshot(root), before);
        refused(root, &["google", "retry", "pending"], cause);
    }
}

#[test]
fn receipt_move_survives_interruption_after_ledger_save_in_either_order() {
    for (first, other) in [("aa", "zz"), ("zz", "aa")] {
        let tmp = pair();
        let root = tmp.path();
        let mut pending = insert_record(true, first, ONE);
        pending["status"] = json!("prepared");
        save(root, &record_path(first), &pending);
        assert_eq!(ok(root, DRAIN)["synced"], json!([first]));
        let state = get(root, STATE);
        let id = state["receipts"][first]["result"].as_str().unwrap();
        let note = format!(
            "---\ntitle: Edited\ncalendar_event_id: {id}\ncalendarStart: '2026-07-21T10:00:00Z'\n---\nbody\n"
        );
        fs::remove_file(root.join(ONE)).unwrap();
        put(root, MOVED, &note);
        pending["status"] = json!("ready");
        let mut ledger = get(root, LEDGER);
        ledger["events"][id]["relPath"] = json!(MOVED);
        save(root, LEDGER, &ledger);
        save(root, &record_path(first), &pending);
        save(root, &record_path(other), &insert_record(true, other, TWO));
        let report = ok(root, DRAIN);
        assert_eq!(report["synced"], json!([first, other]));
        assert_eq!(fs::read_to_string(root.join(MOVED)).unwrap(), note);
        let after = get(root, STATE);
        assert_eq!(after["calls"].as_array().unwrap().len(), 2);
        assert_eq!(after["calls"][1]["record"], other);
        assert_eq!(after["events"].as_object().unwrap().len(), 2);
        assert_eq!(after["events"][id], state["events"][id]);
        assert_eq!(after["receipts"][first], state["receipts"][first]);
        assert_eq!(
            get(root, LEDGER)["events"][id]["payload"],
            pending["calendar"]
        );
        let next = ok(root, PREVIEW);
        assert_eq!(
            rows(&next),
            json!([{"relPath":MOVED,"action":"patch","eventId":id}])
        );
        assert_eq!(ok(root, DRAIN)["synced"], json!([]));
        assert_eq!(get(root, STATE), after);
    }
}

#[test]
fn confirmed_patch_keeps_its_owner_after_a_known_failure() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let record = persisted_insert(root, "retryNeeded");
    let id = record["id"].as_str().unwrap();
    let event = "desktop-event";
    fs::remove_file(root.join(ONE)).unwrap();
    put(
        root,
        MOVED,
        &TIMED.replace("title:", "calendarEventId: desktop-event\ntitle:"),
    );
    let mut state = get(root, STATE);
    state["failOnce"] = json!([id]);
    state["events"][event]["summary"] = json!("Before patch");
    save(root, STATE, &state);
    assert_eq!(ok(root, DRAIN)["failed"], json!([id]));
    assert_eq!(get(root, LEDGER)["events"][event]["relPath"], MOVED);
    assert_eq!(get(root, STATE)["events"], state["events"]);
    assert_eq!(get(root, &record_path(id))["taskPath"], MOVED);
    ok(root, &["google", "retry", id]);
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    let after = get(root, STATE);
    assert_eq!(after["events"][event], record["calendar"]);
    for call in after["calls"].as_array().unwrap() {
        assert_eq!(call["id"], event);
        assert_eq!(call["op"], "calendarUpsert");
    }
    converged(root, 2, 1);
}

fn refusal(root: &Path, args: &[&str]) -> String {
    let out = cli(root, args).output().unwrap();
    assert!(!out.status.success(), "{args:?}");
    let error = String::from_utf8(out.stderr).unwrap();
    no_live_send(root, &error);
    error
}

// Issue #19: the gws provider, exercised only through a stub executable in a
// temp dir. No test runs the real gws binary or reaches an account.
#[cfg(unix)]
mod gws_stub {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SECRET: &str = "ya29.secret-token-for-tests";
    pub const RECEIPTS: &str = GWS_RECEIPTS;

    pub struct Stub {
        pub dir: TempDir,
    }

    impl Stub {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"#!/bin/sh
here="{here}"
printf '%s\n' "$*" >> "$here/log"
mode=$(cat "$here/mode" 2>/dev/null || echo ok)
case "$mode" in
  ok)
    case "$*" in
      *" insert "*) n=$(wc -l < "$here/log" | tr -d ' '); printf '{{"id":"evt-%s"}}\n' "$n" ;;
      *" delete "*) ;;
      *) printf '%s\n' "$*" | sed -nE 's/.*"(eventId|task)":("[^"]*").*/{{"id":\2}}/p' ;;
    esac ;;
  bad) printf '{{"error":{{"code":400,"message":"Invalid argument"}}}}\n' >&2; exit 1 ;;
  disabled) printf '{{"error":{{"code":403,"errors":[{{"reason":"accessNotConfigured"}}]}}}}\n' >&2; exit 1 ;;
  auth) printf '{{"error":{{"code":401,"message":"token {SECRET} expired"}}}}\n' >&2; exit 1 ;;
  gone) printf '{{"error":{{"code":404,"message":"Not Found"}}}}\n' >&2; exit 1 ;;
  plain404) printf 'HTTP 404\n' >&2; exit 1 ;;
  rate) printf '{{"error":{{"code":403,"errors":[{{"reason":"rateLimitExceeded"}}]}}}}\n' >&2; exit 1 ;;
  userrate) printf '{{"error":{{"code":403,"errors":[{{"reason":"userRateLimitExceeded"}}]}}}}\n' >&2; exit 1 ;;
  quota) printf '{{"error":{{"code":403,"errors":[{{"reason":"quotaExceeded"}}]}}}}\n' >&2; exit 1 ;;
  organizer) printf '{{"error":{{"code":403,"errors":[{{"reason":"forbiddenForNonOrganizer"}}]}}}}\n' >&2; exit 1 ;;
  mixed) printf 'warning: rateLimitExceeded earlier\n'; printf '{{"error":{{"code":500,"errors":[{{"reason":"backendError"}}]}}}}\n' >&2; exit 1 ;;
  denied) printf '{{"error":{{"code":403,"message":"The caller does not have permission"}}}}\n' >&2; exit 1 ;;
  tree) sh -c 'sleep 30 & echo $! > "$0/grandchild"; wait' "$here" ;;
  serveronce)
    if [ "$(wc -l < "$here/log" | tr -d ' ')" = 1 ]; then printf '{{"error":{{"code":500}}}}\n' >&2; exit 1; fi
    printf '{{"id":"evt-ok"}}\n' ;;
  lingering) (sleep 5) & printf '{{"id":"evt-x"}}\n' ;;
  server) printf '{{"error":{{"code":500,"message":"backend {SECRET}"}}}}\n' >&2; exit 1 ;;
  slow) sleep 5; printf '{{"id":"late"}}\n' ;;
  garbled) printf 'not json {SECRET}\n' ;;
  say) cat "$here/say" ;;
  meanwhile) cp "$here/note" "$(cat "$here/path")"; cat "$here/say" ;;
  during) cat "$here/say"; sh "$here/during" "$(cat "$here/path")" "$here/note" ;;
  locked) cp "$here/note" "$(cat "$here/path")"; chmod 000 "$(cat "$here/path")"; cat "$here/say" ;;
  tell) cat "$here/say"; cat "$here/tell" >&2 ;;
  flood) cat "$here/say"; head -c 3000000 /dev/zero | tr '\0' ' ' ;;
  behind) sleep 30 >/dev/null & printf '{{"id":"evt-behind"}}\n' ;;
  other) printf '{{"id":"evt-other"}}\n' ;;
  worker) (sleep 0.5; echo x > "$here/effect"; printf '{{"id":"evt-late"}}\n') & ;;
  quietworker) (sleep 0.5; echo x > "$here/effect") >/dev/null 2>&1 & ;;
  refusedworker) (sleep 0.5; echo x > "$here/effect") >/dev/null 2>&1 & printf '{{"error":{{"code":429}}}}\n' >&2; exit 1 ;;
  silent) ;;
  quickworker) (echo x > "$here/effect") >/dev/null 2>&1 & ;;
  cut429) printf '{{"id":"evt-1",'; printf '{{"error":{{"code":429}}}}\n' >&2; exit 1 ;;
  refuse) cat "$here/say"; cat "$here/tell" >&2; exit 1 ;;
  torn) printf '{{"id":"evt-torn"}}\n'; printf '{{"error":{{"code":500}}}}\n' >&2 ;;
esac
"#,
                here = dir.path().display()
            );
            let bin = dir.path().join("gws");
            fs::write(&bin, script).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }
        pub fn bin(&self) -> PathBuf {
            self.dir.path().join("gws")
        }
        pub fn mode(&self, mode: &str) {
            fs::write(self.dir.path().join("mode"), mode).unwrap();
        }
        pub fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("log"))
                .map(|s| s.lines().map(str::to_owned).collect())
                .unwrap_or_default()
        }
    }

    // Same notes and ledger as the fake fixture, with the provider switched
    // by explicit configuration only.
    pub fn live(case: &Value, stub: &Stub) -> TempDir {
        let tmp = fixture(case);
        go_live(tmp.path(), stub);
        tmp
    }

    // Sets the real provider in a workspace that used the fixture.
    pub fn go_live(root: &Path, stub: &Stub) {
        fs::remove_file(root.join(STATE)).unwrap();
        put(
            root,
            "workspace.config.yaml",
            &CONFIG.replacen(
                "task_management:",
                &format!(
                    "task_management:\n  provider: gws\n  gws_binary: {}\n  gws_timeout_seconds: 3",
                    stub.bin().display()
                ),
                1,
            ),
        );
    }

    // Queues the calendar plan as a build could that still published it with the
    // real client: atask itself refuses that now.
    pub fn queue(root: &Path) -> Value {
        const CONFIG_FILE: &str = "workspace.config.yaml";
        let config = fs::read_to_string(root.join(CONFIG_FILE)).unwrap();
        // Some cases leave a file of the fixture there, which gws ignores.
        let left = fs::read(root.join(STATE)).ok();
        save(root, STATE, &json!({"schema":"atask.fake.v1","calls":[]}));
        let fake: String = (config.lines())
            .filter(|line| !line.contains("gws_timeout_seconds:"))
            .map(
                |line| match line.split_once(':').map(|(key, _)| key.trim()) {
                    Some("provider") => String::new(),
                    Some("gws_binary") => "  gws_binary: fake-gws\n".to_owned(),
                    _ => format!("{line}\n"),
                },
            )
            .collect();
        put(root, CONFIG_FILE, &fake);
        let report = ok(root, PUBLISH);
        put(root, CONFIG_FILE, &config);
        match left {
            Some(left) => fs::write(root.join(STATE), left).unwrap(),
            None => fs::remove_file(root.join(STATE)).unwrap(),
        }
        report
    }

    // Queues a task change for this note, the only kind that gws sends: a new
    // task, or an update once the note is linked.
    pub fn queue_unapproved(root: &Path, path: &str) -> String {
        let note = fs::read_to_string(root.join(path)).unwrap_or_default();
        let saved = note.lines().find_map(|l| l.strip_prefix("googleTaskId: "));
        let saved = saved.unwrap_or("").trim_matches('"');
        if saved.is_empty() {
            put(root, path, "---\ntitle: Initial\nstatus: active\n---\n");
        }
        let id = format!(
            "{}-{}",
            if saved.is_empty() { "new" } else { "edit" },
            &hash(path)[..8]
        );
        let mut record = insert_record(false, &id, path);
        record["googleTaskId"] = json!(saved);
        save(root, &record_path(&id), &record);
        id
    }

    // A release build has no switch, so the call needs an approval.
    pub fn queue_task(root: &Path, path: &str) -> String {
        let id = queue_unapproved(root, path);
        let note = fs::read_to_string(root.join(path)).unwrap();
        let mut record = get(root, &record_path(&id));
        let list = note
            .lines()
            .find_map(|l| l.strip_prefix("googleTaskListId: "));
        let status = ok(root, STATUS);
        let mut said = status.as_array().unwrap().iter();
        let intent = &said.find(|r| r["id"] == json!(id)).unwrap()["intent"];
        record["sendApproval"] = json!({"intent": intent, "noteList": list,
            "approvedAt": chrono::Utc::now().to_rfc3339()});
        save(root, &record_path(&id), &record);
        id
    }

    // Leaves the receipt of a call that made `event` for this record.
    pub fn leave_receipt(root: &Path, id: &str, event: &str) {
        let status = ok(root, STATUS);
        let mut said = status.as_array().unwrap().iter();
        let said = said.find(|r| r["id"] == id).unwrap();
        let mut receipts = if root.join(RECEIPTS).exists() {
            get(root, RECEIPTS)
        } else {
            json!({"schema":"atask.gws-receipts.v1","receipts":{}})
        };
        receipts["receipts"][id] = json!({"intent":said["intent"],"result":event});
        save(root, RECEIPTS, &receipts);
    }

    // Settles this calendar record by such a receipt, without a call.
    pub fn landed(root: &Path, id: &str, event: &str) {
        leave_receipt(root, id, event);
        let report = ok(root, &[SETTLE_ONLY, &["--", &name_of(root, id)]].concat());
        assert_eq!(report["synced"], json!([id]), "{report}");
    }

    pub fn no_secret(root: &Path, text: &str) {
        assert!(!text.contains(SECRET), "{text}");
        for (path, bytes) in snapshot(root) {
            assert!(
                !String::from_utf8_lossy(&bytes).contains(SECRET),
                "{}",
                path.display()
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn gws_preview_makes_no_calls_and_matches_the_fake_plan() {
    use gws_stub::*;
    let stub = Stub::new();
    let case = json!({"notes":{(ONE):TIMED,(TWO):TIMED}});
    let fake = fixture(&case);
    let real = live(&case, &stub);
    let before = snapshot(real.path());
    let plan = |root: &Path| {
        let mut plan = ok(root, PREVIEW);
        // That of the real client also covers the ledger.
        let name = plan.as_object_mut().unwrap().remove("fingerprint");
        (plan, name)
    };
    let (real_plan, fake_plan) = (plan(real.path()), plan(fake.path()));
    assert_eq!(real_plan.0, fake_plan.0);
    assert_ne!(real_plan.1, fake_plan.1);
    assert_eq!(snapshot(real.path()), before);
    assert!(stub.calls().is_empty());
}

#[cfg(unix)]
#[test]
fn gws_publish_and_drain_converge_without_duplicates() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue(root);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    landed(root, &id, "evt-1");
    assert_eq!(get(root, &record_path(&id))["googleTaskId"], "evt-1");
    assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], "evt-1");
    assert_eq!(get(root, LEDGER)["events"].as_object().unwrap().len(), 1);

    // A second preview and drain change nothing and call nothing.
    let before = snapshot(root);
    let plan = queue(root);
    for key in ["inserts", "deletes", "patches", "pending"] {
        assert_eq!(plan["counts"][key], 0, "{plan}");
    }
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(snapshot(root), before);
    assert!(stub.calls().is_empty());
}

#[cfg(unix)]
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
fn gws_failures_map_to_recognized_states_without_leaking_output() {
    use gws_stub::*;
    for (mode, status, error, failed) in [
        (
            "bad",
            "authBlocked",
            "provider rejected the request as invalid. Nothing was applied",
            true,
        ),
        ("auth", "authBlocked", "provider login expired", true),
        ("disabled", "authBlocked", "provider API disabled", true),
        ("gone", "authBlocked", "provider_rejected_not_found:", false),
        // Loose text never stands in for a structured rejection.
        (
            "plain404",
            "authBlocked",
            "provider_outcome_unknown:",
            false,
        ),
        // A 403 is classified by its reason: limits and permissions.
        ("rate", "authBlocked", "provider rate limited", true),
        ("userrate", "authBlocked", "provider rate limited", true),
        ("quota", "authBlocked", "provider rate limited", true),
        (
            "organizer",
            "authBlocked",
            "provider_permission_denied:",
            false,
        ),
        (
            "denied",
            "authBlocked",
            "provider_permission_denied:",
            false,
        ),
        ("server", "authBlocked", "provider_outcome_unknown:", false),
        // A result that is cut off may have landed, whatever else was printed.
        (
            "cut429",
            "authBlocked",
            "provider_outcome_unknown: gws printed a JSON object that is cut off",
            false,
        ),
        // A server error wins over a stray rate-limit warning in the output.
        ("mixed", "authBlocked", "provider_outcome_unknown:", false),
        (
            "slow",
            "authBlocked",
            "provider_outcome_unknown: gws did not finish within 3s",
            false,
        ),
        (
            "garbled",
            "authBlocked",
            "provider_outcome_unknown: gws succeeded without",
            false,
        ),
    ] {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue_task(root, ONE);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        stub.mode(mode);
        let out = cli(root, DRAIN).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{mode}: {text}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let record = get(root, &record_path(&id));
        assert_eq!(record["status"], status, "{mode}: {record}");
        assert!(
            record["lastError"].as_str().unwrap().starts_with(error),
            "{mode}: {record}"
        );
        // No message with a remedy leads to another live send.
        assert_eq!(
            record["lastError"].as_str().unwrap().contains(
                "Then follow \"Sending one record\" in docs/live-run.md to send it again"
            ),
            failed,
            "{mode}: {record}"
        );
        assert_eq!(record["googleTaskId"], "", "{mode}");
        assert_eq!(report["synced"], json!([]), "{mode}");
        assert_eq!(
            report["failed"].as_array().unwrap().contains(&json!(id)),
            failed,
            "{mode}: {report}"
        );
        // Anything not recognized as no effect is held on the first drain.
        assert_eq!(
            report["held"].get(&id).is_some(),
            !failed,
            "{mode}: {report}"
        );
        assert!(
            !root.join(RECEIPTS).exists() || get(root, RECEIPTS)["receipts"][&id].is_null(),
            "{mode}"
        );
        no_secret(root, &text);

        // The report says what became of the call. How to recover is in the
        // view, in the words of google retry.
        if !failed {
            let text = refusal(root, &["google", "retry", &id]);
            let steps = text.trim().split_once(": ").unwrap().1;
            let held = &report["held"][&id];
            assert!(points_to_view(held, &json!(id), true), "{mode}: {report}");
            let cause = record["lastError"].as_str().unwrap();
            let known = held.as_str().unwrap().split(". ").next().unwrap();
            assert!(cause.starts_with(known), "{mode}: {report}");
            let view = run(root, &["google", "drain", "--dry-run"]);
            let shown = view["records"][0]["reason"].as_str().unwrap();
            assert!(shown.contains(steps), "{mode}: {shown}\n{steps}");
        }

        // Nothing is resent on the next drain: no-effect failures wait for
        // an approval, unknown outcomes for a person.
        stub.mode("ok");
        let again = ok(root, DRAIN);
        if failed {
            let check = needs_approval(&id);
            assert!(
                again["held"][&id].as_str().unwrap().contains(&check),
                "{mode}: {again}"
            );
            let intent = ok(root, STATUS)[0]["intent"].as_str().unwrap().to_owned();
            let confirm = [
                "google",
                "confirm",
                &id,
                "--intent",
                &intent,
                "--remote-id",
                "evt-1",
            ];
            assert!(refusal(root, &confirm).contains(&check), "{mode}");
        }
        assert_eq!(again["synced"], json!([]), "{mode}: {again}");
        assert_eq!(stub.calls().len(), 1, "{mode}");

        // The mechanism stays: a recognized no-effect failure is released by
        // google retry and sent once. Anything else is refused
        // until a person reconciles it.
        let retry = cli(root, &["google", "retry", &id]).output().unwrap();
        assert_eq!(retry.status.success(), failed, "{mode}");
        if failed {
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]), "{mode}");
            assert_eq!(stub.calls().len(), 2, "{mode}");
            assert!(get(root, RECEIPTS)["receipts"][&id].is_object(), "{mode}");
        } else {
            assert_eq!(ok(root, DRAIN)["synced"], json!([]), "{mode}");
            assert_eq!(stub.calls().len(), 1, "{mode}");
        }
        // No remedy may send the rest of the queue with another login.
        let cause = record["lastError"].as_str().unwrap();
        assert!(!cause.contains("sign in to gws with"), "{mode}: {cause}");
        if mode == "auth" {
            assert!(cause.contains("with the same account"), "{cause}");
        }
        // A target that was not found is a known cause with its own checks.
        // Without the error the record can still be released.
        if mode == "gone" {
            let text = refusal(root, &["google", "retry", &id]);
            assert!(
                text.contains(&needs_approval(&id))
                    && text.contains("If it is gone for good, reconcile the note by hand")
                    && !text.contains("unrecognized lastError"),
                "{text}"
            );
            let mut record = record.clone();
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &record_path(&id), &record);
            ok(root, &["google", "retry", &id]);
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
            assert_eq!(stub.calls().len(), 2);
        }
        // A refusal for missing permission was sent but applied nothing.
        if error.starts_with("provider_permission_denied:") {
            let text = refusal(root, &["google", "retry", &id]);
            let steps = format!(
                "so nothing was applied. lastError in google status names the access to restore first. {}",
                needs_approval(&id)
            );
            assert!(text.contains(&steps), "{mode}: {text}");
            let mut record = record;
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &record_path(&id), &record);
            ok(root, &["google", "retry", &id]);
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]), "{mode}");
            assert_eq!(stub.calls().len(), 2, "{mode}");
        }
    }
}

#[cfg(unix)]
#[test]
fn gws_needs_explicit_absolute_configuration() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
    for (from, to, why) in [
        (
            "provider: gws",
            "provider: real",
            "unknown task_management.provider",
        ),
        (
            &format!("gws_binary: {}", stub.bin().display()),
            "gws_binary: gws",
            "absolute path",
        ),
        (
            "gws_timeout_seconds: 3",
            "gws_timeout_seconds: 0",
            "between 1 and",
        ),
    ] {
        put(root, "workspace.config.yaml", &config.replacen(from, to, 1));
        refused(root, PUBLISH, why);
        refused(root, DRAIN, why);
    }
    assert!(stub.calls().is_empty());
}

#[cfg(unix)]
#[test]
fn gws_unknown_insert_holds_later_inserts_in_the_same_drain() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
    let root = tmp.path();
    queue_task(root, ONE);
    queue_task(root, TWO);
    stub.mode("serveronce");
    let report = run(root, DRAIN);
    assert_eq!(report["synced"], json!([]), "{report}");
    assert_eq!(stub.calls().len(), 1, "{report}");
    assert_eq!(report["held"].as_object().unwrap().len(), 2, "{report}");
    let view = run(root, &["google", "drain", "--dry-run"]);
    assert!(view.to_string().contains("remains unresolved"), "{view}");
    // The next drain still sends nothing.
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(stub.calls().len(), 1);
}

// The npm launcher runs the real client as its own child. A timeout must stop
// the whole process group, not only the direct child. Unix only: the Windows
// path is not exercised here.
#[cfg(unix)]
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
fn gws_timeout_kills_the_whole_process_tree() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue_task(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    stub.mode("tree");
    let started = std::time::Instant::now();
    run(root, DRAIN);
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid = fs::read_to_string(stub.dir.path().join("grandchild")).unwrap();
    let alive = || {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(), "grandchild {} survived the timeout", pid.trim());
    let record = get(root, &record_path(&id));
    assert!(
        record["lastError"]
            .as_str()
            .unwrap()
            .starts_with("provider_outcome_unknown:"),
        "{record}"
    );

    // Its recovery points to the live steps, not to a fixture.
    let error = refusal(root, &["google", "retry", &id]);
    assert!(
        error.contains("docs/live-run.md") && !error.contains("fixture"),
        "{error}"
    );

    // Status shows the destination and record file those steps name.
    let file = root.canonicalize().unwrap().join(record_path(&id));
    let status = ok(root, STATUS);
    let row = status
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(id))
        .unwrap();
    assert!(
        row["googleTaskListId"].is_string() && row["taskPath"].is_string(),
        "{row}"
    );
    assert_eq!(row["recordFile"], json!(file.display().to_string()));

    // Follow it: the stub created nothing, so remove lastError, retry,
    // drain. Exactly one insert follows the timed-out call.
    let mut record = get(root, &record_path(&id));
    assert!(
        record["lastError"]
            .as_str()
            .unwrap()
            .contains("every process of the call was stopped"),
        "{record}"
    );
    record.as_object_mut().unwrap().remove("lastError");
    save(root, &record_path(&id), &record);
    stub.mode("ok");
    ok(root, &["google", "retry", &id]);
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    let calls = stub.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].contains(" insert "), "{calls:?}");
}

// A person who finds the timed-out insert applied records it with the intent
// google status shows. Drain then links it without a second insert.
#[cfg(unix)]
#[test]
fn gws_confirmed_insert_settles_without_another_call() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue_task(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    stub.mode("slow");
    run(root, DRAIN);
    let status = ok(root, STATUS);
    let row = status
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(id))
        .unwrap()
        .clone();
    let intent = row["intent"].as_str().unwrap().to_owned();

    // A stale intent, an untrimmed ID and an unknown record are refused and
    // leave the receipt file unchanged.
    let receipts = fs::read(root.join(RECEIPTS)).ok();
    for args in [
        vec![
            "google",
            "confirm",
            &id,
            "--intent",
            "stale",
            "--remote-id",
            "evt-found",
        ],
        vec![
            "google",
            "confirm",
            &id,
            "--intent",
            &intent,
            "--remote-id",
            " evt-found",
        ],
        vec![
            "google",
            "confirm",
            "unknown-id",
            "--intent",
            &intent,
            "--remote-id",
            "evt-found",
        ],
    ] {
        let out = cli(root, &args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert_eq!(fs::read(root.join(RECEIPTS)).ok(), receipts, "{args:?}");
    }

    ok(
        root,
        &[
            "google",
            "confirm",
            &id,
            "--intent",
            &intent,
            "--remote-id",
            "evt-found",
        ],
    );
    // A second confirmation cannot replace the first.
    let out = cli(
        root,
        &[
            "google",
            "confirm",
            &id,
            "--intent",
            &intent,
            "--remote-id",
            "evt-other",
        ],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    // gws refuses a drain without names, so both refusals print a whole one.
    let step = format!("google drain --settle-only -- {}", name_of(root, &id));
    let warned = |text: &str| {
        text.contains("already has a receipt. Run google drain --dry-run --settle-only -- ")
            && text.contains(&format!("If it shows settle, run {step}, which settles it"))
    };
    assert!(warned(&String::from_utf8_lossy(&out.stderr)));
    assert!(warned(&refusal(root, &["google", "retry", &id])));
    stub.mode("ok");
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    // Once synced there is nothing left to drain, so nothing says to.
    let again = [
        "google",
        "confirm",
        &id,
        "--intent",
        &intent,
        "--remote-id",
        "evt-found",
    ];
    let text = refusal(root, &again);
    assert!(
        text.contains("already synced. Inspect google status") && !text.contains("google drain"),
        "{text}"
    );
    let record = get(root, &record_path(&id));
    assert_eq!(record["googleTaskId"], json!("evt-found"));
    assert_eq!(stub.calls().len(), 1, "{:?}", stub.calls());
}

// Builds between 0.2.0 and issue #46 saved six of these errors with another
// remedy, and 0.3.0 five of them with a third one. A record that has one is held exactly like the same failure now.
#[cfg(unix)]
#[test]
fn gws_holds_an_earlier_wording_like_the_present_one() {
    use gws_stub::*;
    use std::os::unix::fs::PermissionsExt;
    const NOTE: &str = ", check that the original note of an insert or update is still at the record's taskPath (put it back if it moved; if another note is there, do not retry)";
    let next = |cause: &str| format!("{cause}. Next{NOTE}, then run google retry with this id");
    for (mode, earlier) in [
        (
            "bad",
            format!(
                "provider rejected the request as invalid. Nothing was applied. Inspect the queued payload in the record file, since google retry sends it again unchanged. Before any retry{NOTE}"
            ),
        ),
        (
            "rate",
            next("provider rate limited. Nothing was applied. Wait for the limit to reset"),
        ),
        (
            "disabled",
            next(
                "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project and wait a few minutes",
            ),
        ),
        (
            "auth",
            next(
                "provider login expired. Nothing was applied. Sign in to gws again with the same account",
            ),
        ),
        (
            "missing",
            next("gws could not be started. Nothing was applied. Check task_management.gws_binary"),
        ),
    ] {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue_task(root, ONE);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        if mode == "missing" {
            // A file that cannot be run is still a valid gws_binary.
            let file = fs::Permissions::from_mode(0o644);
            fs::set_permissions(stub.bin(), file).unwrap();
            run(root, DRAIN);
        } else {
            stub.mode(mode);
            run(root, DRAIN);
        }
        let mut record = get(root, &record_path(&id));
        assert_ne!(record["lastError"], earlier, "{mode}");
        let calls = stub.calls().len();
        // What the view, the drain, the preview and a retry say about it.
        let says = || {
            let why = ok(root, DRAIN)["held"][&id].clone();
            assert!(
                why.as_str().unwrap().contains(&needs_approval(&id)),
                "{why}"
            );
            assert_eq!(viewed_drain(root, &[])["held"][&id], why, "{mode}");
            let file = root.join(record_path(&id));
            let before = fs::read(&file).unwrap();
            let retry = cli(root, &["google", "retry", &id]).output().unwrap();
            let end = (retry.status.success(), String::from_utf8(retry.stderr));
            fs::write(&file, &before).unwrap();
            let shown = ok(root, STATUS)[0]["lastError"].clone();
            assert_eq!(fs::read(file).unwrap(), before, "{mode}");
            (why, end, shown)
        };
        let now = says();
        // 0.3.0 wrote that no step was allowed yet.
        let present = record["lastError"].as_str().unwrap().to_owned();
        let held = present.replace(
            "Then follow \"Sending one record\" in docs/live-run.md to send it again",
            "Then keep the record as it is: docs/live-run.md does not allow sending it again before issue #52",
        );
        assert_ne!(held, present, "{mode}");
        for earlier in [earlier, held] {
            record["lastError"] = json!(earlier);
            save(root, &record_path(&id), &record);
            assert_eq!(says(), now, "{mode}");
        }
        assert_eq!(stub.calls().len(), calls, "{mode}");
        // The errors of a fixture run name no step here, and a value that is
        // no text is shown as it is.
        for (saved, shown) in [
            (
                json!("simulated failure. Run google retry with this id"),
                json!("simulated failure"),
            ),
            (
                json!("previous outcome not recorded. Check the fixture before replay"),
                json!("previous outcome not recorded"),
            ),
            (json!(7), json!(7)),
        ] {
            record["lastError"] = saved;
            save(root, &record_path(&id), &record);
            assert_eq!(ok(root, STATUS)[0]["lastError"], shown);
        }
    }
    // An event that this account may not change was left with an earlier step.
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue(root);
    let mut record = pending_for(root, ONE);
    record["status"] = json!("authBlocked");
    record["lastError"] = json!(
        "provider_permission_denied: the signed-in account may not change this event or calendar. Ask the calendar owner for edit access (\"Make changes to events\"), or for an event you do not organize, ask its organizer to allow the change or to make it. Do not switch gws to another account, since google drain sends every queued record with that login"
    );
    save(root, &record_path(record["id"].as_str().unwrap()), &record);
    let shown = ok(root, STATUS)[0]["lastError"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        shown,
        format!(
            "provider_permission_denied: the signed-in account may not change this event or calendar. Nothing was applied. {}",
            PLANNED
        )
    );
}

// Only a change that may have been applied can be confirmed. A record whose
// call had no effect keeps its own recovery and gains no receipt.
#[cfg(unix)]
#[test]
fn gws_confirm_refuses_records_without_an_unknown_outcome() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue_unapproved(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    let mut record = get(root, &record_path(&id));
    record["status"] = json!("retryNeeded");
    record["lastError"] = json!("simulated auth failure");
    save(root, &record_path(&id), &record);
    let intent = ok(root, STATUS)[0]["intent"].as_str().unwrap().to_owned();
    let out = cli(
        root,
        &[
            "google",
            "confirm",
            &id,
            "--intent",
            &intent,
            "--remote-id",
            "evt-found",
        ],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("not held with an unrecorded provider outcome")
            && error.contains("Inspect it with google status"),
        "{error}"
    );
    assert!(!root.join(RECEIPTS).exists());
    assert!(stub.calls().is_empty());
}

// atask has no signal handler, and the client runs in a group of its own. A
// client that outlives atask can still apply the call, so the marker saved
// before the call says so and the next drain sends nothing.
#[cfg(unix)]
#[test]
fn gws_interrupted_call_stays_held_and_names_the_running_client() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
    put(
        root,
        "workspace.config.yaml",
        &config.replace("gws_timeout_seconds: 3", "gws_timeout_seconds: 60"),
    );
    queue_task(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    stub.mode("tree");
    let mut drain = cli(root, DRAIN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let marker = stub.dir.path().join("grandchild");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(&marker).map_or(true, |s| s.trim().is_empty()) {
        assert!(std::time::Instant::now() < deadline, "client never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let client = fs::read_to_string(&marker).unwrap();
    let kill = |pid: &str| {
        let status = Command::new("kill").arg(pid.trim()).status();
        status.unwrap().success()
    };
    assert!(kill(&drain.id().to_string()));
    assert!(!drain.wait().unwrap().success());
    // It was still running. Ending it also ends the stub that waits for it.
    assert!(kill(&client));

    let record = get(root, &record_path(&id));
    let error = record["lastError"].as_str().unwrap();
    assert!(
        error.starts_with("provider_outcome_unknown:")
            && error.contains("a client may still be running"),
        "{error}"
    );
    assert!(record["sendApproval"].is_null(), "{record}");
    let report = ok(root, DRAIN);
    let held = report["held"][&id].as_str().unwrap();
    assert!(
        held.contains("no gws or node process from that call is still running"),
        "{held}"
    );
    assert_eq!(get(root, &record_path(&id)), record);
    assert_eq!(stub.calls().len(), 1, "{:?}", stub.calls());
}

// The client exits before a process it started, which holds stdout
// ("lingering") or stderr ("behind"), or neither pipe, and may still send the
// request. The process is stopped at once, and nothing the client printed or
// returned settles the call.
#[cfg(unix)]
#[test]
fn gws_work_left_behind_never_lands_or_settles() {
    use gws_stub::*;
    for patch in [false, true] {
        for mode in [
            "behind",
            "lingering",
            "worker",
            "quietworker",
            "refusedworker",
        ] {
            let at = format!("{mode}, patch {patch}");
            let stub = Stub::new();
            let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
            let root = tmp.path();
            queue_task(root, ONE);
            if patch {
                ok(root, DRAIN);
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                put(root, ONE, &note.replace("Initial", "Edited"));
                queue_task(root, ONE);
            }
            let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
            stub.mode(mode);
            let report = run(root, DRAIN);
            let held = report["held"][&id].as_str().unwrap();
            assert!(
                held.starts_with(
                    "provider_outcome_unknown: gws exited while a process it started was still running, so every process of the call was stopped"
                ),
                "{at}: {report}"
            );
            assert!(
                !root.join(RECEIPTS).exists() || get(root, RECEIPTS)["receipts"][&id].is_null(),
                "{at}"
            );
            if mode.ends_with("worker") {
                std::thread::sleep(Duration::from_millis(700));
                assert!(!stub.dir.path().join("effect").exists(), "{at}");
            }
        }
    }
}

// An error printed beside the ID contradicts it, and a saved ID does not make
// that output, another item's ID or no output at all a success.
#[cfg(unix)]
#[test]
fn gws_error_beside_an_id_stays_unknown() {
    use gws_stub::*;
    const EXITED: &str = "provider_outcome_unknown: gws reported an error and exited with status 0";
    const SILENT: &str = "provider_outcome_unknown: gws succeeded without a readable result ID";
    const OTHER: &str =
        "provider_outcome_unknown: gws succeeded but named another item than the saved ID";
    for (patch, mode, reason) in [
        (false, "torn", EXITED),
        (true, "torn", EXITED),
        (true, "other", OTHER),
        (true, "silent", SILENT),
        // Whether this worker is seen or is already gone, the call is held.
        (false, "quickworker", "provider_outcome_unknown: gws "),
        (true, "quickworker", "provider_outcome_unknown: gws "),
    ] {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue_task(root, ONE);
        if patch {
            ok(root, DRAIN);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            put(root, ONE, &note.replace("Initial", "Edited"));
            queue_task(root, ONE);
        }
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        stub.mode(mode);
        let report = run(root, DRAIN);
        let held = report["held"][&id].as_str().unwrap();
        assert!(held.starts_with(reason), "{mode}: {report}");
        // A first call without a result leaves no receipt file at all.
        assert!(
            !root.join(RECEIPTS).exists() || get(root, RECEIPTS)["receipts"][&id].is_null(),
            "{mode}"
        );
    }
}

// An error that is not an object contradicts exit 0 as well, beside an ID or
// on a delete, which needs no ID. A null error is no error.
#[cfg(unix)]
#[test]
fn gws_error_of_another_shape_contradicts_success() {
    use gws_stub::*;
    const EXITED: &str = "provider_outcome_unknown: gws reported an error and exited with status 0";
    let result = r#"{"id":"evt-1"}"#;
    let text = r#"{"error":"backend timed out"}"#;
    let null = r#"{"error":null}"#;
    for (delete, say, tell, held) in [
        (false, result, text, true),
        (false, r#"{"id":"evt-1","error":"partial"}"#, "", true),
        (false, result, r#"{"error":["x"]}"#, true),
        (false, result, null, false),
        (true, text, "", true),
        (true, "", text, true),
        (true, "", null, false),
    ] {
        let at = format!("delete {delete}, {say}, {tell}");
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        let id = if delete {
            save(root, &record_path("gone"), &task_delete("gone", "task-1"));
            let name = name_of(root, "gone");
            let intent = name.split_once('=').unwrap().1;
            let args = ["google", "approve", "--intent", intent, "--", "gone"];
            ok(root, &args);
            "gone".to_owned()
        } else {
            queue_task(root, ONE);
            pending_for(root, ONE)["id"].as_str().unwrap().to_owned()
        };
        fs::write(stub.dir.path().join("say"), say).unwrap();
        fs::write(stub.dir.path().join("tell"), tell).unwrap();
        stub.mode("tell");
        let report = run(root, DRAIN);
        if !held {
            assert_eq!(report["synced"], json!([id]), "{at}: {report}");
            continue;
        }
        let reason = report["held"][&id].as_str().unwrap();
        assert!(reason.starts_with(EXITED), "{at}: {report}");
        assert_eq!(
            get(root, &record_path(&id))["status"],
            "authBlocked",
            "{at}"
        );
        assert!(
            !root.join(RECEIPTS).exists() || get(root, RECEIPTS)["receipts"][&id].is_null(),
            "{at}"
        );
    }
}

// Every result the client printed has to name the same item.
#[cfg(unix)]
#[test]
fn gws_results_that_disagree_stay_unknown() {
    use gws_stub::*;
    const MANY: &str = "provider_outcome_unknown: gws succeeded but named more than one item";
    const OTHER: &str =
        "provider_outcome_unknown: gws succeeded but named another item than the saved ID";
    // The first insert of the stub is evt-1, which the patch then saves.
    let (same, other) = (r#"{"id":"evt-1"}"#, r#"{"id":"evt-2"}"#);
    const NONE: &str = "provider_outcome_unknown: gws succeeded without a readable result ID";
    const CUT: &str = "provider_outcome_unknown: gws printed a JSON object that is cut off";
    // A result cut off inside an attendee names no item.
    let torn = r#"{"attendees":[{"id":"evt-2"}"#;
    let whole = serde_json::to_string_pretty(&json!({
        "kind": "calendar#event",
        "creator": {"id": "person-1", "self": true},
        "attendees": [{"id": "person-2"}, {"id": "person-3"}],
        "conferenceData": {"conferenceId": "abc", "entryPoints": [{"id": "evt-2"}]},
        "id": "evt-1",
        "status": "confirmed",
    }))
    .unwrap();
    for (patch, say, tell, reason) in [
        (false, format!("{same}{other}"), "", Some(MANY)),
        (false, format!("{same}\n{same}"), "", None),
        (false, format!("{{}}\n{same}"), "", None),
        (false, format!("{{}}\n{same}{other}"), "", Some(MANY)),
        (false, torn.into(), "", Some(CUT)),
        (true, torn.into(), "", Some(CUT)),
        (true, same.into(), r#"{"error":{"code":"#, Some(CUT)),
        (true, same.into(), "warning: {loose} text", None),
        (false, same.into(), other, Some(MANY)),
        (false, same.into(), same, None),
        (false, String::new(), other, Some(NONE)),
        // What is saved becomes the note's link, so it has to be a Google ID.
        (false, r#"{"id":"--"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":"_"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":"evt 1"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":"'evt-1'"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":" evt-1"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":"evt-1\n"}"#.into(), "", Some(NONE)),
        (false, r#"{"id":" "}"#.into(), "", Some(NONE)),
        (true, r#"{"id":" evt-1 "}"#.into(), "", Some(OTHER)),
        (false, r#"{"id":"_evt-1"}"#.into(), "", None),
        (true, format!("{same}{other}"), "", Some(OTHER)),
        (true, format!("{{}}\n{other}"), "", Some(OTHER)),
        (true, format!("{same}{same}"), "", None),
        // The real client prints the whole event, with IDs of other things.
        (false, whole.clone(), "", None),
        (true, whole, "", None),
        (true, same.into(), other, Some(OTHER)),
        (true, "{}".into(), other, Some(OTHER)),
    ] {
        let at = format!("patch {patch}, {say}, {tell}");
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue_task(root, ONE);
        if patch {
            ok(root, DRAIN);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            put(root, ONE, &note.replace("Initial", "Edited"));
            queue_task(root, ONE);
        }
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        fs::write(stub.dir.path().join("say"), &say).unwrap();
        fs::write(stub.dir.path().join("tell"), tell).unwrap();
        stub.mode("tell");
        let report = run(root, DRAIN);
        let Some(reason) = reason else {
            assert_eq!(report["synced"], json!([id]), "{at}: {report}");
            continue;
        };
        let held = report["held"][&id].as_str().unwrap();
        assert!(held.starts_with(reason), "{at}: {report}");
        assert!(
            !root.join(RECEIPTS).exists() || get(root, RECEIPTS)["receipts"][&id].is_null(),
            "{at}"
        );
    }
}

// A rejection counts only when everything else that was printed can be read.
// Only a `{word}` is loose text; any other brace may open a result.
#[cfg(unix)]
#[test]
fn gws_unreadable_object_beside_a_rejection_stays_unknown() {
    use gws_stub::*;
    const CUT: &str = "provider_outcome_unknown: gws printed a JSON object that is cut off";
    const LIMITED: &str = "provider rate limited";
    for (say, reason) in [
        ("{id:\"evt-1\"}", CUT),
        ("{ id : \"evt-1\" }", CUT),
        ("{'id': 'evt-1'}", CUT),
        ("{error: {code: 500}}", CUT),
        ("{\n  id:\n", CUT),
        ("{id", CUT),
        ("{", CUT),
        ("{id, \"id\":\"evt-1\"}", CUT),
        ("{, \"id\":\"evt-1\"}", CUT),
        ("{\"id\"}", CUT),
        ("{/* x */ \"id\":\"evt-1\"}", CUT),
        ("warning: { in config: x", CUT),
        ("warning: {loose} text", LIMITED),
        ("warning: {} text", LIMITED),
        ("", LIMITED),
    ] {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue_task(root, ONE);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        fs::write(stub.dir.path().join("say"), say).unwrap();
        fs::write(
            stub.dir.path().join("tell"),
            r#"{"error":{"code":429,"message":"slow down"}}"#,
        )
        .unwrap();
        stub.mode("refuse");
        let report = run(root, DRAIN);
        let record = get(root, &record_path(&id));
        let error = record["lastError"].as_str().unwrap();
        assert!(error.starts_with(reason), "{say}: {error}");
        assert_eq!(report["held"][&id].is_string(), reason == CUT, "{report}");
    }
}

// A drain saves a live failure in the record. It must not first need to write
// the receipt file, which did not change.
// Only the use of an approval is saved there before the call.
#[cfg(unix)]
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
fn gws_failure_is_saved_without_writing_receipts() {
    use gws_stub::*;
    use std::os::unix::fs::PermissionsExt;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue_unapproved(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    stub.mode("rate");
    let today = root.join(".maru/today");
    let set = |mode| fs::set_permissions(&today, fs::Permissions::from_mode(mode)).unwrap();
    set(0o555);
    // A drain without names is refused, but the lock and the call need none.
    let out = cli(root, DRAIN).output();
    set(0o755);
    let out = out.unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["failed"], json!([id]), "{report}");
    let record = get(root, &record_path(&id));
    assert_eq!(record["status"], "authBlocked");
    let error = record["lastError"].as_str().unwrap();
    assert!(error.starts_with("provider rate limited"), "{error}");
    assert!(!root.join(RECEIPTS).exists());
}

// Output past the limit may hide an error or another ID, so nothing before it
// settles the call. The client is still read to the end.
#[cfg(unix)]
#[test]
fn gws_output_past_the_limit_is_not_a_result() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue_task(root, ONE);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    fs::write(stub.dir.path().join("say"), r#"{"id":"evt-1"}"#).unwrap();
    stub.mode("flood");
    assert_eq!(run(root, DRAIN)["synced"], json!([]));
    let error = get(root, &record_path(&id))["lastError"].clone();
    assert!(
        error
            .as_str()
            .unwrap()
            .starts_with("provider_outcome_unknown: gws printed more than 1 MiB"),
        "{error}"
    );
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(stub.calls().len(), 1);
}

// Issue #19: every held live record prints the same recovery. One table runs
// its command, and the release steps of docs/live-run.md, for each marker,
// operation and state, from a workspace path and with IDs that need quoting.
#[cfg(unix)]
mod gws_recovery {
    use super::{gws_stub::*, *};

    const ODD: &str = "-o'k $(touch pwned); touch pwned";
    const FOUND: &str = "-evt_found";
    const MARKERS: [&str; 3] = [
        "provider_outcome_unknown: test",
        "provider_succeeded_local_commit_failed: test",
        "write_back_failed: test",
    ];
    const UNRECOGNIZED: &str = "something nobody recognizes";
    const GONE: &str = "provider_rejected_not_found: Google reported that the item or its calendar or list does not exist. Nothing was applied. Inspect it with google status and reconcile the note";
    const STATES: [&str; 4] = ["ready", "syncing", "retryNeeded", "authBlocked"];
    /// An event ID as a receipt gives it.
    const PLAIN: &str = "evt-odd";
    /// One that a call can name, and that still looks like an option.
    const SENT: &str = "-evt_sent";

    // An update without a ledger entry whose event ID a call can name.
    fn unbound(stub: &Stub) -> (TempDir, String) {
        callable("calendar unbound", stub)
    }

    // A record whose event ID, if it has one, a call can name.
    fn callable(op: &str, stub: &Stub) -> (TempDir, String) {
        let (tmp, id) = pending(op, stub);
        let files = snapshot(&tmp.path().join(OUTBOX)).into_keys();
        let others = [ONE, LEDGER, RECEIPTS].map(|f| tmp.path().join(f));
        for file in files.chain(others.into_iter().filter(|f| f.exists())) {
            let text = fs::read_to_string(&file).unwrap();
            fs::write(&file, text.replace(ODD, SENT)).unwrap();
        }
        (tmp, id)
    }

    // A workspace with one pending record for `op`, and that record's ID.
    fn pending(op: &str, stub: &Stub) -> (TempDir, String) {
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), stub);
        let root = tmp.path();
        if let Some(kind) = op.strip_prefix("calendar ") {
            queue(root);
            if kind != "insert" {
                let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
                landed(root, &id, PLAIN);
                // A call cannot return this ID, but an older file may hold it.
                let done = snapshot(&root.join(OUTBOX)).into_keys();
                for file in done.chain([LEDGER, RECEIPTS].map(|f| root.join(f))) {
                    let text = fs::read_to_string(&file).unwrap();
                    fs::write(&file, text.replace(PLAIN, ODD)).unwrap();
                }
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let note = note.replace(&json!(PLAIN).to_string(), PLAIN);
                put(root, ONE, &note.replace(PLAIN, &json!(ODD).to_string()));
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let edited = if kind == "delete" {
                    note.replace("title: Initial", "title: Initial\nstatus: cancelled")
                } else {
                    note.replace("Initial", "Edited")
                };
                put(root, ONE, &edited);
                if kind == "delete" {
                    leave_delete(root, ODD);
                } else {
                    queue(root);
                }
            }
            let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
            if kind == "unbound" {
                let mut ledger = get(root, LEDGER);
                ledger["events"] = json!({});
                save(root, LEDGER, &ledger);
            }
            // The callers set the state a call left behind. It took the
            // approval with it.
            let mut record = get(root, &record_path(&id));
            record.as_object_mut().unwrap().remove("sendApproval");
            save(root, &record_path(&id), &record);
            return (tmp, id);
        }
        // A record ID may look like a flag.
        let id = "--help";
        let mut record = insert_record(false, id, ONE);
        let links = format!("googleTaskId: {}\ngoogleTaskListId: resolved\n", json!(ODD));
        let note = match op {
            "task patch" => format!("status: active\n{links}"),
            "task complete" => format!("status: done\n{links}"),
            "task reopen" => format!("status: active\n{links}"),
            _ => "status: active\n".into(),
        };
        put(root, ONE, &format!("---\ntitle: Initial\n{note}---\n"));
        if op != "task insert" {
            record["googleTaskId"] = json!(ODD);
        }
        match op {
            "task complete" => record["op"] = json!("complete"),
            "task reopen" => record["op"] = json!("reopen"),
            "task delete" => record["op"] = json!("delete"),
            _ => {}
        }
        save(root, &record_path(id), &record);
        (tmp, id.into())
    }

    fn copy(template: &Path) -> (TempDir, PathBuf) {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("it's here");
        let copied = Command::new("cp")
            .arg("-R")
            .args([template, &root])
            .status();
        assert!(copied.unwrap().success());
        (outer, root)
    }

    // Runs a printed command as a person would paste it, but able to send.
    fn shell(root: &Path, command: &str, remote: &str) -> Result<(), String> {
        let bin = Path::new(env!("CARGO_BIN_EXE_atask")).parent().unwrap();
        let out = Command::new("sh")
            .args(["-c", command])
            .current_dir(root)
            .env("HOME", root)
            .env("REMOTE_ID", remote)
            .env(LIVE_SEND, "1")
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap();
        assert!(!root.join("pwned").exists(), "{command}");
        if out.status.success() {
            return Ok(());
        }
        let error = String::from_utf8(out.stderr).unwrap();
        no_live_send(root, &error);
        Err(error)
    }

    // Runs one step. A drain without names is refused and prints the view,
    // which shows the names to pass, and the drain that only settles them. Both
    // are run as printed, from another directory. The refusal never prints a
    // drain that sends, so that one is written out here.
    fn paste(root: &Path, step: &str, at: &str) {
        let mut command = format!("atask --workspace . {step}");
        if step.starts_with("google drain") {
            let unchanged = snapshot(root);
            let error = shell(root, &command, "").expect_err(at);
            let printed: Vec<_> = error.split('`').skip(1).step_by(2).collect();
            assert_eq!(printed.len(), 2, "{at}: {error}");
            assert!(printed[0].ends_with("--dry-run --settle-only"), "{error}");
            assert!(
                printed[1].ends_with("drain --settle-only -- NAME..."),
                "{error}"
            );
            shell(root, &format!("cd / && {}", printed[0]), "")
                .unwrap_or_else(|e| panic!("{at}: {}: {e}", printed[0]));
            assert_eq!(snapshot(root), unchanged, "{at}");
            let settle = printed[1].replace("NAME...", &names(root).join(" "));
            let drain = if step == "google drain" {
                settle.replace(" --settle-only", "")
            } else {
                settle
            };
            command = format!("cd / && {drain}");
        }
        shell(root, &command, "").unwrap_or_else(|e| panic!("{at}: {command}: {e}"));
    }

    fn intent(root: &Path) -> String {
        ok(root, STATUS)
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["status"] != "synced")
            .unwrap()["intent"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn confirm(root: &Path, id: &str, remote: &str) -> Result<(), String> {
        let name = name_of(root, id);
        let command = format!(
            "atask --workspace . google confirm --intent {} --remote-id=\"$REMOTE_ID\" -- {id}",
            name.split_once('=').unwrap().1
        );
        shell(root, &command, remote)
    }

    // Tries the confirmation of a calendar change in a copy. A record that the
    // command takes settles in the next drain without a call, and is not taken
    // twice. A refusal changes nothing, and that record can still be ended.
    fn settles(root: &Path, id: &str, remote: &str) -> Result<(), String> {
        let (_outer, copied) = copy(root);
        let root = copied.as_path();
        let before = snapshot(root);
        if let Err(error) = confirm(root, id, remote) {
            assert_eq!(snapshot(root), before, "{error}");
            ends(root, id, true);
            return Err(error);
        }
        let (saved, calls) = (snapshot(root), call_count(root));
        assert!(confirm(root, id, remote).is_err());
        assert_eq!(snapshot(root), saved);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, id)]);
        assert_eq!(report["synced"], json!([id]), "{report}");
        assert_eq!(call_count(root), calls);
        Ok(())
    }

    // The refusal of a record that may have been applied, with its cause.
    fn unconfirmed(root: &Path, id: &str, remote: &str, cause: &str) {
        let error = settles(root, id, remote).unwrap_err();
        let start = format!(
            "atask: record {id} cannot be confirmed as it is, so nothing was changed. Keep it held and run google drain --dry-run, which shows the ways on. To give this change up instead, follow \"Ending a record\" in docs/live-run.md. Cause: {cause}"
        );
        assert!(error.starts_with(&start), "{error}");
    }
    // Said of the links that a live preview holds.
    const STAY: &str = "Leave the notes, their links and the ledger as they are until the person has decided what the event needs";
    const UNTRACKED: &str = "the ledger has no entry for its event";
    const KEYED: &str = "the record names its calendar by the key";

    fn table(op: &str) {
        let stub = Stub::new();
        let (template, id) = pending(op, &stub);
        let file = record_path(&id);
        let retry = ["google", "retry", "--", &id];
        let unlinked = op == "task unlinked";
        let insert = op.ends_with("insert");
        let remote = if insert { FOUND } else { ODD };
        for (status, attempts) in STATES.iter().flat_map(|s| [(s, 0), (s, 1)]) {
            let stuck = |status: &str, error: &str| {
                let (outer, root) = copy(template.path());
                let mut record = get(&root, &file);
                record["status"] = json!(status);
                record["attempts"] = json!(attempts);
                record["lastError"] = json!(error);
                save(&root, &file, &record);
                (outer, root)
            };
            // The release steps after lastError is gone. Drain comes last.
            let steps = |status: &str| {
                let end = if id.starts_with('-') { "-- " } else { "" };
                let steps = [format!("google retry {end}{id}"), "google drain".to_owned()];
                steps[usize::from(status == "ready")..].to_vec()
            };
            let run = |root: &Path, steps: &[String], calls: usize, at: &str| {
                let before = stub.calls().len();
                for step in steps {
                    paste(root, step, at);
                }
                assert_eq!(get(root, &file)["status"], "synced", "{at}");
                assert_eq!(stub.calls().len() - before, calls, "{at}");
                let status = match op {
                    "task complete" => "completed",
                    "task reopen" => "needsAction",
                    _ => return,
                };
                if calls > 0 {
                    let sent = format!(
                        "tasks tasks patch --params {} --json {} --format json",
                        json!({"tasklist":"resolved","task":ODD}),
                        json!({"status":status})
                    );
                    assert_eq!(stub.calls().last(), Some(&sent), "{at}");
                }
            };
            let refused = |root: &Path, remote: &str, at: &str| {
                let before = snapshot(root);
                let error = confirm(root, &id, remote).expect_err(at);
                assert_eq!(snapshot(root), before, "{at}: {error}");
                error
            };
            // Without an error, `syncing` still says that a call was interrupted.
            let clear = |root: &Path| {
                let mut record = get(root, &file);
                if record["status"] == "syncing" {
                    record["status"] = json!("retryNeeded");
                }
                record.as_object_mut().unwrap().remove("lastError");
                save(root, &file, &record);
            };
            let relink = |root: &Path, task: &str| {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let kept: Vec<&str> = note
                    .lines()
                    .filter(|line| !line.starts_with("googleTaskId:"))
                    .collect();
                let mut links = format!("title: Initial\ngoogleTaskId: {}", json!(task));
                // With its list, as "Recovering an uncertain live call" says.
                if task == ODD && !note.contains("googleTaskListId:") {
                    links += "\ngoogleTaskListId: resolved";
                }
                let note = kept.join("\n") + "\n";
                put(root, ONE, &note.replace("title: Initial", &links));
            };
            // Nothing says what an unrecognized error means, so it is checked
            // at the provider like an unknown outcome.
            for marker in MARKERS.into_iter().chain([UNRECOGNIZED]) {
                let at = format!("{op}, {status}, {attempts} attempts, {marker}");
                let (_outer, root) = stuck(status, marker);
                let text = refusal(&root, &retry);
                if op.starts_with("calendar") {
                    // One text, whatever the marker says. The command takes
                    // what the ledger has an entry for. The record can be ended.
                    let hold = calendar_hold(&root, &id, true);
                    assert_eq!(text.trim_end(), format!("atask: {hold}"), "{at}");
                    let calls = stub.calls().len();
                    if op == "calendar unbound" {
                        unconfirmed(&root, &id, remote, UNTRACKED);
                    } else {
                        settles(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                        let other = settles(&root, &id, "").unwrap_err();
                        assert!(other.contains("remote ID for"), "{at}: {other}");
                    }
                    held(&root, &id, &hold);
                    ends(&root, &id, true);

                    let (_outer, root) = stuck(status, marker);
                    clear(&root);
                    // The ledger refuses to release one that it does not have.
                    if *status != "ready" && op != "calendar unbound" {
                        paste(&root, &steps(status)[0], &at);
                    }
                    // Without that error nothing in the record tells of a call,
                    // but the release of a delete with no attempts marks it.
                    let marked = op == "calendar delete" && *status != "ready" && attempts == 0;
                    let hold = calendar_hold(&root, &id, marked);
                    assert_eq!(
                        held_reason(&viewed_drain(&root, &[]), &id),
                        Some(hold),
                        "{at}"
                    );
                    ends(&root, &id, true);
                    assert_eq!(stub.calls().len(), calls, "{at}");
                    continue;
                }
                let place = root.canonicalize().unwrap().display().to_string();
                let command = format!(
                    "atask --workspace '{}' google confirm --intent {} --remote-id=\"$REMOTE_ID\" -- {id}",
                    place.replace('\'', r"'\''"),
                    intent(&root)
                );
                let expected = format!(
                    "uncertain or interrupted record {id} has no matching receipt, so the gws call may or may not have been applied. First follow steps 1 to 4 of \"Recovering an uncertain live call\" in docs/live-run.md: keep the desktop app closed, make sure no gws or node process from that call is still running and check the original note. If the effect was applied, set REMOTE_ID to the ID of the item it changed and run `{command}`, then google drain --dry-run --settle-only and google drain --settle-only with the name it shows for {id}{}. Otherwise keep the record held and follow step 5 there",
                    if op.ends_with("insert") {
                        ". Before it saves anything, it also checks that ID against the notes and the ledger, which nothing can do before the ID is known"
                    } else {
                        ""
                    }
                );
                assert!(text.contains(&expected), "{at}: {text}");

                // An unset variable, and quotes copied from JSON output.
                refused(&root, "", &at);
                refused(&root, &format!("\"{remote}\""), &at);
                shell(&root, &command, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                run(&root, &["google drain --settle-only".into()], 0, &at);
                if unlinked || op == "task insert" {
                    let note = fs::read_to_string(root.join(ONE)).unwrap();
                    assert!(note.contains("googleTaskId:"), "{at}: {note}");
                }

                let (_outer, root) = stuck(status, marker);
                clear(&root);
                if unlinked {
                    let mut record = get(&root, &file);
                    record["googleTaskId"] = json!("");
                    save(&root, &file, &record);
                }
                run(&root, &steps(status), 1, &at);
                if unlinked {
                    // The other release: the item exists and is not a match.
                    let (_outer, root) = stuck(status, marker);
                    relink(&root, ODD);
                    clear(&root);
                    run(&root, &steps(status), 1, &at);
                }
                // A newer link on the note is never replaced or passed over.
                if op.starts_with("task") && op != "task delete" {
                    let (_outer, root) = stuck(status, marker);
                    relink(&root, "newer");
                    let note = fs::read(root.join(ONE)).unwrap();
                    refused(&root, remote, &at);
                    assert_eq!(fs::read(root.join(ONE)).unwrap(), note, "{at}");
                    // Another note sharing the ID on no named list does not
                    // stand in for the relinked one.
                    if matches!(op, "task complete" | "task reopen") {
                        let other =
                            format!("---\ntitle: Other\ngoogleTaskId: {}\n---\n", json!(ODD));
                        put(&root, TWO, &other);
                        let error = refused(&root, remote, &at);
                        assert!(error.contains("0 notes carry"), "{at}: {error}");
                    }
                }
                // An upsert needs its note back at the recorded path, both
                // to confirm and to release.
                if matches!(op, "task insert" | "task patch" | "task unlinked") {
                    let moved = |root: &Path| {
                        fs::create_dir_all(root.join(MOVED).parent().unwrap()).unwrap();
                        fs::rename(root.join(ONE), root.join(MOVED)).unwrap();
                    };
                    let (_outer, root) = stuck(status, marker);
                    moved(&root);
                    refused(&root, remote, &at);
                    // Another note at that path does not stand in for it.
                    if op == "task patch" {
                        put(&root, ONE, "---\ntitle: Other\n---\n");
                        refused(&root, remote, &at);
                    }
                    fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
                    confirm(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                    run(&root, &["google drain --settle-only".into()], 0, &at);

                    let (_outer, root) = stuck(status, marker);
                    if !insert {
                        relink(&root, ODD);
                    }
                    moved(&root);
                    clear(&root);
                    let before = stub.calls().len();
                    let _ = cli(&root, &retry).output().unwrap();
                    assert_eq!(ok(&root, DRAIN)["synced"], json!([]), "{at}");
                    assert_eq!(stub.calls().len(), before, "{at}");
                    fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
                    let now = get(&root, &file)["status"].as_str().unwrap().to_owned();
                    run(&root, &steps(&now), 1, &at);
                }
                // A completion or reopening follows its note across a move.
                if matches!(op, "task complete" | "task reopen") {
                    let (_outer, root) = stuck(status, marker);
                    fs::create_dir_all(root.join(TWO).parent().unwrap()).unwrap();
                    fs::copy(root.join(ONE), root.join(TWO)).unwrap();
                    let error = refused(&root, remote, &at);
                    assert!(error.contains("2 notes carry"), "{at}: {error}");

                    // A note that cannot be read may carry the same link, so
                    // nothing is confirmed until it can, even beside one
                    // readable match.
                    let raw = fs::read(root.join(TWO)).unwrap();
                    let plain = String::from_utf8(raw.clone()).unwrap();
                    let merged = plain.replacen("---\n", "---\n<<: {owner: me}\n", 1);
                    let binary = [raw.as_slice(), b"\xff\n"].concat();
                    for (path, damaged) in [
                        (ONE, binary.as_slice()),
                        (TWO, binary.as_slice()),
                        (TWO, merged.as_bytes()),
                    ] {
                        fs::remove_file(root.join(TWO)).unwrap();
                        fs::write(root.join(path), damaged).unwrap();
                        let error = refused(&root, remote, &at);
                        assert!(
                            error.contains(&format!("{path:?}"))
                                && error.contains("Repair the note named here first"),
                            "{at}: {error}"
                        );
                        fs::write(root.join(ONE), &raw).unwrap();
                        fs::write(root.join(TWO), "---\ntitle: Other\n---\n").unwrap();
                    }
                    confirm(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                    run(&root, &["google drain --settle-only".into()], 0, &at);

                    // The effect still counts after the note has changed.
                    let (_outer, root) = stuck(status, marker);
                    let note = fs::read_to_string(root.join(ONE)).unwrap();
                    let (from, to) = if op == "task complete" {
                        ("status: done", "status: active")
                    } else {
                        ("status: active", "status: done")
                    };
                    put(&root, ONE, &note.replace(from, to));
                    confirm(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                    run(&root, &["google drain --settle-only".into()], 0, &at);

                    let (_outer, root) = stuck(status, marker);
                    fs::create_dir_all(root.join(MOVED).parent().unwrap()).unwrap();
                    fs::rename(root.join(ONE), root.join(MOVED)).unwrap();
                    confirm(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                    run(&root, &["google drain --settle-only".into()], 0, &at);
                }
                // A preparation was never sent, whatever its error says.
                let (_outer, root) = stuck("prepared", marker);
                let error = refused(&root, remote, &at);
                assert!(error.contains("not held with an unrecorded"), "{error}");
                assert!(!error.contains("to send it"), "{error}");
            }
        }
    }

    // Issue #46: what an older version or the desktop app left without an error
    // also stays held, and no text offers a way to send it. A call that was
    // interrupted without an error may have been applied, so that of a task can be
    // confirmed.
    #[test]
    fn a_record_without_an_error_or_receipt_needs_approval() {
        for op in ["calendar insert", "calendar unbound", "task complete"] {
            for status in ["authBlocked", "syncing"] {
                let stub = Stub::new();
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                let file = record_path(&id);
                let mut record = get(root, &file);
                record["status"] = json!(status);
                record["attempts"] = json!(1);
                record.as_object_mut().unwrap().remove("lastError");
                save(root, &file, &record);
                let calls = stub.calls().len();
                // This also compares a calendar hold with the sync preview.
                let report = ok(root, DRAIN);
                let why = report["held"][&id].as_str().unwrap();
                if op != "task complete" {
                    assert_eq!(
                        why,
                        calendar_hold(root, &id, status == "syncing"),
                        "{op}, {status}"
                    );
                    let plan = ok(root, PREVIEW);
                    assert_eq!(plan["held"][&id], pointer(&id), "{op}, {status}");
                } else if status == "syncing" {
                    assert!(why.contains("google confirm --intent"), "{why}");
                } else {
                    assert!(why.contains(&needs_approval(&id)), "{why}");
                    assert!(!why.contains("google confirm --intent"), "{why}");
                }
                assert_eq!(stub.calls().len(), calls, "{op}, {status}");
            }
        }
    }

    // A task whose saved ID no note carries can be confirmed, so its hold says
    // how, also when the call was interrupted without an error.
    #[test]
    fn an_interrupted_saved_task_names_the_confirmation() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        let mut record = insert_record(false, "one", ONE);
        record["googleTaskId"] = json!("x");
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(root, &record_path("one"), &record);
        let report = held(root, "one", "google confirm --intent");
        let why = report["held"]["one"].as_str().unwrap();
        assert!(!why.contains("google drain. Without one"), "{why}");
        confirm(root, "one", "x").unwrap();
        assert!(stub.calls().is_empty());
    }

    // A target that was not found is checked by what the record does. The
    // steps printed for each kind release it once the target is back.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_target_not_found_prints_the_checks_of_its_operation() {
        const NOTE_ID: &str = "the note still carries that ID";
        const NO_ITEM: &str = "the googleTaskId";
        for op in [
            "task insert",
            "task patch",
            "task complete",
            "task reopen",
            "task delete",
        ] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let file = record_path(&id);
            stub.mode("gone");
            let report = run(root, DRAIN);
            let held = &report["held"][&id];
            assert!(points_to_view(held, &json!(id), true), "{op}: {report}");
            let sent = stub.calls().len();
            let shown = held_reason(&run(root, VIEW), &id).unwrap();
            let text = refusal(root, &["google", "retry", "--", &id]);
            for text in [&shown, &text] {
                assert!(text.contains("so nothing was applied"), "{op}: {text}");
                assert!(text.contains(&needs_approval(&id)), "{op}: {text}");
                let place = "check the list";
                assert!(text.contains(place), "{op}: {text}");
                let (insert, delete) = (op.ends_with("insert"), op.ends_with("delete"));
                assert_eq!(text.contains(NO_ITEM), !insert, "{op}: {text}");
                assert_eq!(text.contains(NOTE_ID), !insert && !delete, "{op}: {text}");
                assert_eq!(text.contains("nothing is left to delete"), delete, "{op}");
                assert_eq!(
                    text.contains("If only the item is gone for good"),
                    op == "task patch",
                    "{op}"
                );
                let by_hand = !delete && op != "task patch";
                assert_eq!(text.contains("reconcile the note by hand"), by_hand, "{op}");
                // The check comes before the command, because a wrong calendar
                // or login looks like a gone item.
                assert_eq!(
                    text.split_once("google confirm --intent")
                        .is_some_and(|(check, _)| check.contains(place)),
                    delete,
                    "{op}: {text}"
                );
            }
            // Only a delete is settled while the target is gone, by the ID of
            // its own item, and nothing queues it again.
            let before = snapshot(root);
            if op.ends_with("delete") {
                let (_outer, copied) = copy(root);
                end_refused(&copied, &id, false, "confirm the record instead");
                ends(&copied, &id, true);
                let (_outer, copied) = copy(root);
                confirm(&copied, &id, "another").expect_err(op);
                assert_eq!(get(&copied, &file), get(root, &file), "{op}");
                confirm(&copied, &id, ODD).unwrap_or_else(|e| panic!("{op}: {e}"));
                paste(&copied, "google drain --settle-only", op);
                assert_eq!(get(&copied, &file)["status"], "synced", "{op}");
                assert_eq!(stub.calls().len(), sent, "{op}");
            } else {
                confirm(root, &id, ODD).expect_err(op);
            }
            assert_eq!(snapshot(root), before, "{op}");

            let mut record = get(root, &file);
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &file, &record);
            stub.mode("ok");
            let end = if id.starts_with('-') { "-- " } else { "" };
            let steps = [format!("google retry {end}{id}"), "google drain".to_owned()];
            for step in steps {
                paste(root, &step, op);
            }
            assert_eq!(get(root, &file)["status"], "synced", "{op}");
            assert_eq!(stub.calls().len(), sent + 1, "{op}");
        }
    }

    // v0.2.0 saved this text for loose output too, even beside the ID of an
    // insert that landed, so it proves nothing about the effect.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_not_found_saved_by_an_older_version_is_verified_first() {
        for op in [
            "calendar insert",
            "calendar patch",
            "calendar delete",
            "task insert",
            "task patch",
            "task complete",
            "task reopen",
            "task delete",
        ] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let file = record_path(&id);
            let mut record = get(root, &file);
            record["status"] = json!("retryNeeded");
            record["attempts"] = json!(1);
            record["lastError"] = json!(
                "provider_rejected_not_found: the remote object or list does not exist. Inspect it with google status and reconcile the note"
            );
            save(root, &file, &record);
            let sent = stub.calls().len();
            let report = ok(root, DRAIN);
            let before = snapshot(root);
            let text = refusal(root, &["google", "retry", "--", &id]);
            assert_eq!(snapshot(root), before, "{op}");
            for text in [report["held"][&id].as_str().unwrap(), &text] {
                let way = if op.starts_with("calendar") {
                    "may or may not have been applied. atask "
                } else {
                    "google confirm --intent"
                };
                assert!(
                    text.contains(way) && !text.contains("so nothing was applied"),
                    "{op}: {text}"
                );
            }
            assert_eq!(get(root, &file)["lastError"], record["lastError"], "{op}");
            assert_eq!(stub.calls().len(), sent, "{op}");

            // The mechanism that releases it stays, and sends it once, but no
            // change of an event.
            record.as_object_mut().unwrap().remove("lastError");
            save(root, &file, &record);
            let end = if id.starts_with('-') { "-- " } else { "" };
            let steps = [format!("google retry {end}{id}"), "google drain".to_owned()];
            for step in steps {
                paste(root, &step, op);
            }
            let sends = !op.starts_with("calendar");
            assert_eq!(get(root, &file)["status"] == "synced", sends, "{op}");
            assert_eq!(stub.calls().len(), sent + usize::from(sends), "{op}");
        }
    }

    // "Records left by atask 0.2.0" in docs/live-run.md: both values it saved
    // for loose text are an unknown outcome, which waits in whatever status it
    // had until a person confirms the effect or releases the record.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_record_left_by_an_older_version_is_confirmed_or_released() {
        for op in [
            "calendar insert",
            "calendar patch",
            "calendar delete",
            "task insert",
            "task patch",
            "task complete",
            "task reopen",
            "task delete",
        ] {
            for old in [
                "provider_rejected_not_found: the remote object or list does not exist. Inspect it with google status and reconcile the note",
                "provider_outcome_unknown: previous attempt failed",
                "previous attempt failed",
            ] {
                for (status, applied) in ["authBlocked", "retryNeeded", "ready"]
                    .into_iter()
                    .flat_map(|status| [(status, true), (status, false)])
                {
                    let stub = Stub::new();
                    let (tmp, id) = pending(op, &stub);
                    let root = tmp.path();
                    let file = record_path(&id);
                    let mut record = get(root, &file);
                    record["status"] = json!(status);
                    record["attempts"] = json!(1);
                    record["lastError"] = json!(old);
                    save(root, &file, &record);
                    let sent = stub.calls().len();

                    // Undecided, it stays as it is and nothing is sent.
                    assert!(ok(root, DRAIN)["held"][&id].is_string(), "{op}");
                    refusal(root, &["google", "retry", "--", &id]);
                    assert_eq!(get(root, &file), record, "{op}");
                    assert_eq!(stub.calls().len(), sent, "{op}");

                    if applied {
                        let remote = if op.ends_with("insert") { FOUND } else { ODD };
                        confirm(root, &id, remote).unwrap();
                    } else {
                        record.as_object_mut().unwrap().remove("lastError");
                        save(root, &file, &record);
                        if status != "ready" {
                            ok(root, &["google", "retry", "--", &id]);
                        }
                    }
                    ok(root, DRAIN);
                    // A released change of an event is not sent either.
                    let sends = !applied && !op.starts_with("calendar");
                    let settled = get(root, &file)["status"] == "synced";
                    assert_eq!(settled, applied || sends, "{op}");
                    let calls = sent + usize::from(sends);
                    assert_eq!(stub.calls().len(), calls, "{op}");
                }
            }
        }
    }

    // A held record waits as it is, even when its retry time has passed, and
    // can still be confirmed or released.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_held_record_waits_and_can_still_be_settled() {
        for op in [
            "calendar insert",
            "calendar patch",
            "calendar delete",
            "task insert",
            "task patch",
            "task complete",
            "task reopen",
            "task delete",
        ] {
            let stub = Stub::new();
            let (template, id) = pending(op, &stub);
            let file = record_path(&id);
            let remote = if op.ends_with("insert") { FOUND } else { ODD };
            for error in MARKERS.into_iter().chain([UNRECOGNIZED]) {
                for end in ["confirm", "release"] {
                    let at = format!("{op}, {error}, {end}");
                    let (_outer, root) = copy(template.path());
                    let mut record = get(&root, &file);
                    record["status"] = json!("authBlocked");
                    record["attempts"] = json!(1);
                    record["lastError"] = json!(error);
                    record["nextRetryAt"] = json!("2020-01-01T00:00:00Z");
                    save(&root, &file, &record);
                    let sent = stub.calls().len();

                    assert!(ok(&root, DRAIN)["held"][&id].is_string(), "{at}");
                    refusal(&root, &["google", "retry", "--", &id]);
                    assert_eq!(get(&root, &file), record, "{at}");
                    assert_eq!(stub.calls().len(), sent, "{at}");

                    if end == "release" {
                        record.as_object_mut().unwrap().remove("lastError");
                        save(&root, &file, &record);
                        ok(&root, &["google", "retry", "--", &id]);
                    } else {
                        confirm(&root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                    }
                    let report = ok(&root, DRAIN);
                    // A released change of an event is not sent either.
                    let sends = end == "release" && !op.starts_with("calendar");
                    let record = get(&root, &file);
                    let settled = record["status"] == "synced";
                    let synced = end == "confirm" || sends;
                    assert_eq!(settled, synced, "{at}: {record}, {report}");
                    let calls = sent + usize::from(sends);
                    assert_eq!(stub.calls().len(), calls, "{at}");
                }
            }
        }
    }

    // Waiting for an older receipt does not answer whether this record's own
    // call landed, so the hold says how to settle that as well.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_wait_for_a_receipt_still_says_how_to_recover_the_record() {
        for (marker, changed) in [
            (MARKERS[0], false),
            (MARKERS[0], true),
            (UNRECOGNIZED, false),
            (UNRECOGNIZED, true),
        ] {
            let stub = Stub::new();
            let (tmp, first) = pending("task patch", &stub);
            let root = tmp.path();
            ok(root, DRAIN);
            let mut record = get(root, &record_path(&first));
            record["status"] = json!("syncing");
            let queued = record.clone();
            if changed {
                record["payload"]["title"] = json!("Changed after the call");
            }
            save(root, &record_path(&first), &record);
            record["id"] = json!("second");
            record["payload"]["title"] = json!("Newer");
            record["status"] = json!("retryNeeded");
            record["lastError"] = json!(marker);
            save(root, &record_path("second"), &record);
            let sent = stub.calls().len();

            let report = viewed_drain(root, &[&name_of(root, "second")]);
            let why = report["held"]["second"].as_str().unwrap();
            let cause = if changed {
                "no longer matches its receipt"
            } else {
                "has a receipt"
            };
            assert!(why.contains(cause), "{why}");
            let step = format!(
                "google confirm --intent {} --remote-id=\"$REMOTE_ID\" -- second",
                name_of(root, "second").split_once('=').unwrap().1
            );
            assert!(why.contains(&step), "{why}");
            shell(root, &format!("atask --workspace . {step}"), ODD).unwrap();
            save(root, &record_path(&first), &queued);
            let report = viewed_drain(root, &[]);
            assert_eq!(report["synced"], json!([first, "second"]), "{report}");
            assert_eq!(stub.calls().len(), sent, "{marker}");
        }
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn the_calendar_preview_holds_what_waits_for_an_older_receipt() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        fs::remove_file(root.join(record_path(&id))).unwrap();
        for id in ["first", "second"] {
            record["id"] = json!(id);
            save(root, &record_path(id), &record);
            leave_receipt(root, id, ODD);
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
        }
        for id in ["first", "second"] {
            let mut record = get(root, &record_path(id));
            record["status"] = json!("syncing");
            if id == "first" {
                record["calendar"]["summary"] = json!("Changed after the call");
            }
            save(root, &record_path(id), &record);
        }
        // Neither a receipt nor a call may go ahead of the one that is held.
        record["id"] = json!("third");
        save(root, &record_path("third"), &record);
        let plan = ok(root, PREVIEW);
        let view = run(root, VIEW);
        let report = viewed_drain(root, &[]);
        assert_eq!(plan["held"], all_planned(root, &report["held"]));
        let why = report["held"]["second"].as_str().unwrap();
        assert!(why.contains("record first no longer matches"), "{report}");
        held(root, "third", UNSENT);
        // Held or not, a row says whether its own receipt matches.
        for (at, id, receipt) in [(0, "first", false), (1, "second", true)] {
            assert_eq!(view["records"][at]["id"], id);
            assert_eq!(view["records"][at]["receipt"], receipt, "{view}");
        }
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn the_calendar_preview_shares_the_wait_behind_a_web_receipt() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        let first = insert_record(true, "z", ONE);
        save(root, &record_path("z"), &first);
        landed(root, "z", PLAIN);
        save(root, &record_path("z"), &web(first));
        let mut stuck = insert_record(true, "b", ONE);
        stuck["status"] = json!("authBlocked");
        stuck["attempts"] = json!(1);
        save(root, &record_path("c"), &insert_record(true, "c", TWO));
        for error in ["odd", MARKERS[0], MARKERS[1], MARKERS[2]] {
            stuck["lastError"] = json!(error);
            save(root, &record_path("b"), &stuck);
            let plan = ok(root, PREVIEW);
            let report = viewed_drain(root, &[]);
            // No call of either would follow the receipt, so none waits for it.
            for (id, cause) in [("b", UNSENT), ("c", UNSENT)] {
                let why = report["held"][id].as_str().unwrap();
                assert!(why.contains(cause), "{report}");
                let shown = planned(root, id, &report["held"][id]);
                assert_eq!(plan["held"][id], shown, "{error}");
            }
            super::no_release_step(report["held"]["c"].as_str().unwrap());
            // The hold of the other leaves it to the command, which takes no
            // record before the receipt is settled.
            unconfirmed(root, "b", FOUND, "record z has a receipt");
        }
    }

    // Neither task is listed in the plan, but both decide what it says.
    #[test]
    fn the_calendar_preview_gives_no_step_while_a_web_task_receipt_waits() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        let mut receipts = json!({"schema":"atask.gws-receipts.v1","receipts":{}});
        for id in ["a", "b"] {
            save(root, &record_path(id), &super::task_delete(id, "task-1"));
            let name = name_of(root, id);
            let intent = name.split_once('=').unwrap().1;
            receipts["receipts"][id] = json!({"intent":intent,"result":"task-1"});
        }
        save(root, GWS_RECEIPTS, &receipts);
        // Only a task change waits for them. No calendar change is sent after.
        save(root, &record_path("d"), &insert_record(true, "d", ONE));
        let mut lost = insert_record(false, "c", TWO);
        lost["status"] = json!("syncing");
        lost["attempts"] = json!(1);
        save(root, &record_path("c"), &lost);
        let mut changed = super::task_delete("b", "other");
        changed["taskPath"] = json!(MOVED);
        save(root, &record_path("b"), &changed);
        for is_web in [false, true] {
            let first = super::task_delete("a", "task-1");
            let first = if is_web { web(first) } else { first };
            save(root, &record_path("a"), &first);
            let plan = ok(root, PREVIEW);
            assert_eq!(plan["held"].as_object().unwrap().len(), 1, "{plan}");
            let view = ok(root, VIEW);
            let rows = view["records"].as_array().unwrap();
            let row = rows.iter().find(|r| r["id"] == "c").unwrap();
            let why = row["reason"].as_str().unwrap();
            assert_eq!(plan["held"]["d"], pointer("d"));
            assert_eq!(
                held_reason(&view, "d"),
                Some(calendar_hold(root, "d", false))
            );
            assert!(why.contains("record b no longer matches"), "{why}");
            assert_eq!(why.contains("--settle-only"), !is_web, "{why}");
            if is_web {
                super::no_release_step(why);
                let report = viewed_drain(root, &[&name_of(root, "c")]);
                assert_eq!(report["held"]["c"], why);
            }
        }
    }

    // A record that was changed after its call no longer says what that was for,
    // whichever field was changed. Until it is restored it holds every call and
    // every later receipt, tasks and calendar events alike.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_changed_record_holds_all_that_comes_after_its_receipt() {
        let edits = [
            (false, "op", json!("delete")),
            (false, "op", json!("calendarDelete")),
            (false, "taskPath", json!(MOVED)),
            (false, "googleTaskId", json!("other")),
            (false, "googleTaskListId", json!("other")),
            (false, "payload", json!({"title":"Changed"})),
            (true, "op", json!("calendarDelete")),
            (true, "op", json!("delete")),
            (true, "taskPath", json!(MOVED)),
            (true, "googleTaskId", json!("other")),
            (true, "calendarId", json!("other")),
            (true, "calendar", json!({"summary":"Changed"})),
        ];
        for (calendar, field, value) in edits {
            let at = format!("{calendar} {field} {value}");
            let stub = Stub::new();
            let event = "calendar/unrelated.md";
            let settled = "calendar/settled.md";
            let notes = json!({(ONE):TIMED,(event):TIMED,(settled):TIMED});
            let tmp = live(&json!({"notes":notes}), &stub);
            let root = tmp.path();
            let queued = insert_record(calendar, "m", ONE);
            // The first call and the first receipt are older, the rest newer.
            for mut record in [
                super::task_delete("a-call", "task-1"),
                super::task_delete("b-receipt", "task-2"),
                queued.clone(),
                insert_record(false, "x-call", event),
                insert_record(true, "y-receipt", settled),
                super::task_delete("z-receipt", "task-3"),
            ] {
                // Each delete is for a note of its own.
                if record["op"] == "delete" {
                    record["taskPath"] = json!(format!(
                        "tasks/active/{}.md",
                        record["id"].as_str().unwrap()
                    ));
                }
                save(root, &record_path(record["id"].as_str().unwrap()), &record);
            }
            let mut receipts = json!({"schema":"atask.gws-receipts.v1","receipts":{}});
            for (id, result) in [
                ("b-receipt", "task-2"),
                ("m", "mine"),
                ("y-receipt", "evt-y"),
                ("z-receipt", "task-3"),
            ] {
                let name = name_of(root, id);
                let intent = name.split_once('=').unwrap().1;
                receipts["receipts"][id] = json!({"intent":intent,"result":result});
            }
            save(root, GWS_RECEIPTS, &receipts);
            let mut changed = queued.clone();
            changed[field] = value;
            save(root, &record_path("m"), &changed);
            let waiting = ["a-call", "x-call", "y-receipt", "z-receipt"];
            let before = waiting.map(|id| get(root, &record_path(id)));

            // Also if it is not among the named records.
            let report = viewed_drain(root, &[&name_of(root, "a-call")]);
            let why = report["held"]["a-call"].as_str().expect(&at);
            assert!(why.contains("record m no longer matches"), "{at}: {why}");
            // An unsettled receipt of its kind also holds this insert, but that
            // one waits for the changed record itself.
            let report = viewed_drain(root, &[&name_of(root, "x-call")]);
            let why = report["held"]["x-call"].as_str().expect(&at);
            let changed_first = why.starts_with("record m no longer matches");
            assert!(changed_first, "{at}: {why}");

            let plan = run(root, PREVIEW);
            let report = viewed_drain(root, &[]);
            assert_eq!(report["synced"], json!(["b-receipt"]), "{at}: {report}");
            assert_eq!(report["held"].as_object().unwrap().len(), 5, "{at}");
            for id in waiting {
                let why = report["held"][id].as_str().expect(&at);
                assert!(why.contains("record m no longer matches"), "{at}: {why}");
            }
            assert_eq!(
                plan["held"]["y-receipt"], report["held"]["y-receipt"],
                "{at}: {plan}"
            );
            assert_eq!(waiting.map(|id| get(root, &record_path(id))), before);
            assert_eq!(get(root, &record_path("m")), changed);
            assert_eq!(stub.calls().len(), 0, "{at}");

            // The reason's own steps release them.
            save(root, &record_path("m"), &queued);
            let report = viewed(root, SETTLE_ONLY, &[&name_of(root, "m")]);
            assert_eq!(report["synced"], json!(["m"]), "{at}: {report}");
            assert_eq!(stub.calls().len(), 0, "{at}");
            let report = viewed_drain(root, &[]);
            assert_eq!(report["held"], json!({}), "{at}");
            assert_eq!(report["synced"].as_array().unwrap().len(), 4, "{at}");
            assert_eq!(stub.calls().len(), 2, "{at}");
        }
    }

    // A call whose note cannot take the result leaves a matching receipt. Only
    // records for the same note or item wait for it.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_unsettled_call_is_not_a_changed_record() {
        let stub = Stub::new();
        let note = "---\ngoogleTaskId: &blank ''\ntitle: One\n---\n";
        let tmp = live(&json!({"notes":{(ONE):note}}), &stub);
        let root = tmp.path();
        let mut other = super::task_delete("c", "task-c");
        other["taskPath"] = json!("tasks/active/gone.md");
        for record in [
            insert_record(false, "a", ONE),
            super::task_delete("b", "task-b"),
            other,
        ] {
            save(root, &record_path(record["id"].as_str().unwrap()), &record);
        }
        for synced in [json!(["c"]), json!([])] {
            let report = viewed_drain(root, &[]);
            assert_eq!(report["synced"], synced, "{report}");
            let why = held_reason(&run(root, VIEW), "b").unwrap();
            assert!(why.contains("record a has a receipt"), "{why}");
            assert_eq!(stub.calls().len(), 2);
        }
    }

    // With another kind of op the record no longer reserves its note. Publishing
    // waits for it, so the test saves a second insert itself to show that the drain
    // alone keeps that one from the provider.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_changed_insert_does_not_let_a_second_one_out() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue(root);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        landed(root, &id, PLAIN);
        let sent = stub.calls().len();
        put(root, ONE, TIMED);
        let _ = fs::remove_file(root.join(LEDGER));
        let mut queued = get(root, &record_path(&id));
        queued["status"] = json!("ready");
        queued["googleTaskId"] = json!("");
        let mut changed = queued.clone();
        changed["op"] = json!("upsert");
        save(root, &record_path(&id), &changed);
        let second = "second".to_owned();
        save(
            root,
            &record_path(&second),
            &insert_record(true, &second, ONE),
        );
        let report = viewed_drain(root, &[]);
        let why = report["held"][&second].as_str().unwrap();
        assert!(why.contains(UNSENT), "{why}");
        save(root, &record_path(&id), &queued);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
        assert_eq!(report["synced"], json!([id]));
        let report = viewed_drain(root, &[]);
        let why = report["held"][&second].as_str().unwrap();
        assert!(why.contains(UNSENT), "{why}");
        assert_eq!(stub.calls().len(), sent);
    }

    // A changed record is named first, and a record held for its own reason
    // still says how to recover.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_changed_record_does_not_hide_how_to_recover_another() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        let queued = super::task_delete("m", "task-m");
        save(root, &record_path("m"), &queued);
        ok(root, DRAIN);
        let mut changed = queued.clone();
        changed["googleTaskListId"] = json!("other");
        save(root, &record_path("m"), &changed);
        save(root, &record_path("new"), &insert_record(true, "new", TWO));
        let mut lost = insert_record(false, "lost", ONE);
        lost["status"] = json!("syncing");
        let steps = "google confirm --intent";
        for error in [
            "provider_outcome_unknown: no result was recorded",
            UNRECOGNIZED,
        ] {
            lost["lastError"] = json!(error);
            save(root, &record_path("lost"), &lost);
            let plan = run(root, PREVIEW);
            let report = viewed_drain(root, &[]);
            let why = report["held"]["lost"].as_str().unwrap();
            assert!(why.starts_with("record m no longer matches"), "{why}");
            assert_eq!(why.matches(steps).count(), 1, "{why}");
            // Nothing sends the new one, so no other record holds it.
            let new = report["held"]["new"].as_str().unwrap();
            assert!(new.contains(UNSENT) && !new.contains("record m"), "{new}");
            assert_eq!(plan["held"]["new"], pointer("new"));
        }
        assert_eq!(stub.calls().len(), 1);
    }

    // Dropping a preparation that never landed makes no call, so it does not
    // wait for a changed record.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_changed_record_does_not_hold_a_discard() {
        for (changed_id, same_note) in [("a", false), ("z", false), ("a", true), ("z", true)] {
            let stub = Stub::new();
            let note = |status: &str| {
                format!(
                    "---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n"
                )
            };
            let tmp = live(&json!({"notes":{(ONE):note("active")}}), &stub);
            let root = tmp.path();
            let mut changed = super::task_delete(changed_id, "gone");
            changed["taskPath"] = json!("tasks/active/gone.md");
            save(root, &record_path(changed_id), &changed);
            ok(root, DRAIN);
            changed["googleTaskListId"] = json!("other");
            if same_note {
                changed["taskPath"] = json!(ONE);
            }
            save(root, &record_path(changed_id), &changed);
            let mut prepared = super::task_delete("m", "x");
            prepared["op"] = json!("complete");
            prepared["status"] = json!("prepared");
            save(root, &record_path("m"), &prepared);
            // One that landed needs a call, and that waits.
            put(root, ONE, &note("done"));
            let report = viewed_drain(root, &[&name_of(root, "m")]);
            let why = report["held"]["m"].as_str().unwrap();
            assert!(why.contains("no longer matches its receipt"), "{why}");
            put(root, ONE, &note("active"));
            let report = viewed(root, SETTLE_ONLY, &[&name_of(root, "m")]);
            assert_eq!(report["discarded"], json!(["m"]), "{report}");
            assert_eq!(stub.calls().len(), 1);
        }
    }

    // A verified task receipt names a task, so an event with the same ID can be
    // adopted. A changed record can have been for an event, so that one waits.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn only_a_changed_task_record_reserves_an_event() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(TWO):linked(TIMED, "shared")}}), &stub);
        let root = tmp.path();
        let mut record = super::task_delete("a", "shared");
        record["taskPath"] = json!("tasks/active/gone.md");
        save(root, &record_path("a"), &record);
        ok(root, DRAIN);
        save(root, &record_path("a"), &record);
        let plan = ok(root, PREVIEW);
        assert_eq!(actions_for(&plan, "shared"), ["adopt"], "{plan}");
        record["googleTaskListId"] = json!("other");
        save(root, &record_path("a"), &record);
        let plan = ok(root, PREVIEW);
        assert_eq!(actions_for(&plan, "shared"), ["pending"], "{plan}");
    }

    // Of two changed records the older one is restored and settled first. The
    // reason of the newer one says so. The older one does not wait for the newer.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn changed_records_settle_in_order() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        let queued = ["a", "b"].map(|id| super::task_delete(id, id));
        for (id, record) in ["a", "b"].iter().zip(&queued) {
            save(root, &record_path(id), record);
        }
        ok(root, DRAIN);
        let sent = stub.calls().len();
        for (id, record) in ["a", "b"].iter().zip(&queued) {
            let mut changed = record.clone();
            changed["googleTaskListId"] = json!("other");
            save(root, &record_path(id), &changed);
        }
        save(root, &record_path("b"), &queued[1]);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, "b")]);
        let why = report["held"]["b"].as_str().unwrap();
        assert!(why.contains("record a no longer matches"), "{why}");

        let mut changed = queued[1].clone();
        changed["googleTaskListId"] = json!("other");
        save(root, &record_path("b"), &changed);
        save(root, &record_path("a"), &queued[0]);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, "a")]);
        assert_eq!(report["synced"], json!(["a"]), "{report}");
        let report = viewed_drain(root, &[]);
        let why = report["held"]["b"].as_str().unwrap();
        assert!(
            why.contains("Restore the record's original values"),
            "{why}"
        );
        save(root, &record_path("b"), &queued[1]);
        assert_eq!(viewed_drain(root, &[])["synced"], json!(["b"]));
        assert_eq!(stub.calls().len(), sent);
    }

    // The note of a confirmed update moved to a path whose own insert receipt
    // is held. The update stays held for its own reason, which the receipt
    // does not replace: settling that one would not release it.
    #[test]
    fn a_linked_retry_stays_held_beside_a_receipt_for_the_same_note() {
        let stub = Stub::new();
        let (tmp, first) = pending("calendar insert", &stub);
        let root = tmp.path();
        let queued = get(root, &record_path(&first));
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        leave_receipt(root, &first, PLAIN);
        put(root, ONE, &super::linked(&note, ODD));
        let mut retry = queued.clone();
        retry["id"] = json!("second");
        retry["taskPath"] = json!(TWO);
        retry["googleTaskId"] = json!(ODD);
        retry["status"] = json!("retryNeeded");
        retry["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
        save(root, &record_path("second"), &retry);
        let sent = stub.calls().len();

        let plan = ok(root, PREVIEW);
        let report = viewed_drain(root, &[]);
        assert_eq!(plan["held"], all_planned(root, &report["held"]));
        assert!(report["held"][&first].is_string(), "{report}");
        let why = report["held"]["second"].as_str().unwrap();
        assert_eq!(why, calendar_hold(root, "second", false));
        assert_eq!(get(root, &record_path("second")), retry);
        assert_eq!(stub.calls().len(), sent);
        assert!(!root.join(LEDGER).exists());
    }

    // The cancelled note of a queued deletion moved to the path of an insert
    // whose receipt is held. The deletion edits that note, so it waits too.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_delete_waits_for_a_receipt_at_the_current_path_of_its_note() {
        let stub = Stub::new();
        let (tmp, first) = pending("calendar insert", &stub);
        let root = tmp.path();
        let queued = get(root, &record_path(&first));
        landed(root, &first, PLAIN);
        save(root, &record_path(&first), &queued);
        let old = json!({"calendarId":DEFAULT,"relPath":TWO,"payload":queued["calendar"]});
        save(root, LEDGER, &json!({"schema":1,"events":{"evt-old":old}}));
        let cancelled = TIMED.replace("title:", "status: cancelled\ntitle:");
        put(root, ONE, &super::linked(&cancelled, "evt-old"));
        let mut delete = queued.clone();
        delete["id"] = json!("second");
        delete["op"] = json!("calendarDelete");
        delete["taskPath"] = json!(TWO);
        delete["googleTaskId"] = json!("evt-old");
        save(root, &record_path("second"), &delete);
        let (sent, note) = (stub.calls().len(), fs::read(root.join(ONE)).unwrap());

        assert_waits(root, &first, UNSENT);
        assert_eq!(get(root, &record_path("second")), delete);
        assert_eq!(fs::read(root.join(ONE)).unwrap(), note);
        assert_eq!(stub.calls().len(), sent);

        // The reason's own steps release it: repair, settle, then view again.
        put(root, ONE, TIMED);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &first)]);
        assert_eq!(report["synced"], json!([first]));
        held(root, "second", UNSENT);
        assert_eq!(stub.calls().len(), sent);
    }

    // An insert that was edited after its call no longer matches its receipt.
    // A later patch of its event would be undone by settling it afterwards.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_damaged_receipt_still_holds_later_calls_for_its_event() {
        let stub = Stub::new();
        let (tmp, first) = pending("calendar insert", &stub);
        let root = tmp.path();
        let queued = get(root, &record_path(&first));
        landed(root, &first, PLAIN);
        let event = json!(PLAIN);
        let id = event.as_str().unwrap();
        fs::create_dir_all(root.join(MOVED).parent().unwrap()).unwrap();
        fs::rename(root.join(ONE), root.join(MOVED)).unwrap();
        let mut ledger = get(root, LEDGER);
        ledger["events"][id]["relPath"] = json!(MOVED);
        save(root, LEDGER, &ledger);
        let mut damaged = queued.clone();
        damaged["calendar"]["summary"] = json!("Changed after the call");
        save(root, &record_path(&first), &damaged);
        let mut patch = queued.clone();
        patch["id"] = json!("second");
        patch["taskPath"] = json!(MOVED);
        patch["googleTaskId"] = event.clone();
        patch["calendar"]["summary"] = json!("Newer");
        save(root, &record_path("second"), &patch);
        let sent = stub.calls().len();

        // The later call waits anyway, for the reason of every calendar change.
        let view = assert_waits(root, &first, UNSENT);
        let row = (view["records"].as_array().unwrap().iter())
            .find(|r| r["id"] == json!(first))
            .unwrap();
        assert_eq!(row["receipt"], false, "{row}");
        assert_eq!(get(root, &record_path("second")), patch);
        assert_eq!(get(root, LEDGER), ledger);
        assert_eq!(stub.calls().len(), sent);

        save(root, &record_path(&first), &queued);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &first)]);
        assert_eq!(report["synced"], json!([first]));
        held(root, "second", UNSENT);
        assert_eq!(stub.calls().len(), sent);
    }

    // Both records are held, "second" because of the receipt of the first, in
    // the drain, its view and the calendar preview. Returns the view.
    fn assert_waits(root: &Path, first: &str, cause: &str) -> Value {
        let (plan, view) = (ok(root, PREVIEW), run(root, VIEW));
        let report = viewed_drain(root, &[]);
        assert_eq!(plan["held"], all_planned(root, &report["held"]));
        assert!(report["held"][first].is_string(), "{report}");
        let why = report["held"]["second"].as_str().expect("second is held");
        assert!(why.contains(cause), "{why}");
        view
    }

    // The calendar preview does not list a queued task change. The outbox
    // status does.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn status_lists_a_queued_task_change_the_preview_leaves_out() {
        let stub = Stub::new();
        let (tmp, id) = pending("task complete", &stub);
        let root = tmp.path();
        let before = snapshot(root);
        assert!(!ok(root, PREVIEW).to_string().contains(&id));
        let status = ok(root, STATUS);
        assert_eq!(status[0]["id"], json!(id));
        assert_eq!(status[0]["status"], "ready");
        assert_eq!(snapshot(root), before);
        assert_eq!(stub.calls().len(), 0);
        ok(root, DRAIN);
        assert_eq!(stub.calls().len(), 1);
    }

    // The ID a preview assumes for an insert matches no ID a record names.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_saved_id_named_like_a_pending_insert_is_still_sent() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        let mut insert = insert_record(false, "a", ONE);
        insert["googleTaskListId"] = json!("list");
        save(root, &record_path("a"), &insert);
        let name = name_of(root, "a");
        let intent = name.split_once('=').unwrap().1;
        let mut delete = super::task_delete("b", &format!("pending-{intent}"));
        delete["taskPath"] = json!(TWO);
        save(root, &record_path("b"), &delete);
        let report = viewed_drain(root, &[]);
        assert_eq!(report["synced"], json!(["a", "b"]), "{report}");
        assert_eq!(stub.calls().len(), 2);
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_named_drain_settles_a_receipt_and_leaves_the_rest_of_the_queue() {
        const THIRD: &str = "tasks/active/third.md";
        let stub = Stub::new();
        let (tmp, other) = pending("task complete", &stub);
        let root = tmp.path();
        put(root, TWO, TIMED);
        let id = "insert".to_owned();
        let mut insert = insert_record(true, &id, TWO);
        insert["status"] = json!("retryNeeded");
        insert["attempts"] = json!(1);
        insert["lastError"] = json!("provider_outcome_unknown: previous attempt failed");
        save(root, &record_path(&id), &insert);

        leave_receipt(root, &id, FOUND);
        let status = ok(root, STATUS);
        let open = status.as_array().unwrap().iter();
        assert!(open.clone().any(|r| r["id"] == json!(id)));
        assert!(
            open.clone()
                .any(|r| r["id"] == json!(other) && r["status"] == "ready")
        );
        assert_eq!(stub.calls().len(), 0);

        // Settling the insert also stops blocking this one.
        put(root, THIRD, TASK);
        let blocked = insert_record(false, "zz", THIRD);
        save(root, &record_path("zz"), &blocked);
        let untouched = |id: &str| fs::read(root.join(record_path(id))).unwrap();
        let note = |path: &str| fs::read(root.join(path)).unwrap();
        let unnamed = || [untouched(&other), untouched("zz"), note(ONE), note(THIRD)];
        let before = unnamed();
        let all = snapshot(root);

        // Without names nothing settles either.
        let out = Command::new(env!("CARGO_BIN_EXE_atask"))
            .arg("--workspace")
            .arg(root)
            .args(DRAIN)
            .env("HOME", root)
            .output()
            .unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{error}");
        assert!(
            error.contains("google drain --dry-run --settle-only`"),
            "{error}"
        );
        assert_eq!(snapshot(root), all);
        assert_eq!(stub.calls().len(), 0);

        let view = run(root, VIEW);
        let row = |id: &str| {
            let mut rows = view["records"].as_array().unwrap().iter();
            rows.find(|r| r["id"] == id).unwrap().clone()
        };
        assert_eq!(row(&id)["outcome"], "settle");
        assert_eq!(row(&id)["receipt"], true);
        assert_eq!(row(&other)["outcome"], "send");
        assert_eq!(row("zz")["outcome"], "send");

        let settled = row(&id)["name"].as_str().unwrap().to_owned();
        let report = viewed_drain(root, &[&settled]);
        assert_eq!(report["synced"], json!([id]));
        assert_eq!(report["held"], json!({}));
        assert_eq!(unnamed(), before);
        assert_eq!(stub.calls().len(), 0);

        ok(root, DRAIN);
        for id in [&id, &other, "zz"] {
            assert_eq!(get(root, &record_path(id))["status"], "synced");
        }
        assert_eq!(stub.calls().len(), 2);
    }

    // A delete is held alike with and without the ledger entry of its event, but
    // only the entry shows that atask made the event.
    #[test]
    fn a_calendar_delete_is_confirmed_only_with_its_ledger_entry() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar delete", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(MARKERS[0]);
        save(root, &record_path(&id), &record);
        let calls = stub.calls().len();
        let hold = calendar_hold(root, &id, true);
        settles(root, &id, ODD).unwrap();
        assert_eq!(held_reason(&run(root, VIEW), &id), Some(hold.clone()));
        save(root, LEDGER, &json!({"schema":1,"events":{}}));
        unconfirmed(root, &id, ODD, UNTRACKED);
        assert_eq!(held_reason(&run(root, VIEW), &id), Some(hold));
        assert_eq!(stub.calls().len(), calls);
    }

    // The reason for this one record: the view of a drain lists its records, and
    // every other report has a map of what it holds.
    fn held_reason(report: &Value, id: &str) -> Option<String> {
        let mut rows = report["records"].as_array().into_iter().flatten();
        let row = rows.find(|row| row["id"] == id && row["outcome"] == "hold");
        let reason = row.map_or(&report["held"][id], |row| &row["reason"]);
        reason.as_str().map(str::to_owned)
    }

    // Whether each command that explains the record offers its confirmation. The
    // preview of the calendar plan only points to the view of the drain. This
    // reads the reason for this record alone. No command writes, except that the
    // drain settles other records and sends this one while its approval counts.
    fn offers(root: &Path, id: &str, unreadable: bool) -> [bool; 5] {
        let calendar = get(root, &record_path(id))["op"]
            .as_str()
            .unwrap()
            .starts_with("calendar");
        // The approval of the plan that queued it counts for an unchanged record.
        let view = shipped(root, VIEW);
        let mut rows = view["records"].as_array().unwrap().iter();
        let sent = rows.find(|row| row["id"] == id).unwrap()["outcome"] == "send";
        let name = name_of(root, id);
        let name = name.split_once('=').unwrap().1;
        let commands: [&[&str]; 5] = [
            VIEW,
            PREVIEW,
            &["google", "retry", "--", id],
            &end_args(id, name, false),
            DRAIN,
        ];
        commands.map(|args| {
            let (_outer, copied) = copy(root);
            let kept = || {
                let mut files = snapshot(&copied);
                files.retain(|path, _| args != DRAIN || *path == copied.join(record_path(id)));
                assert!(!files.is_empty());
                files
            };
            let before = kept();
            let out = shipped_cli(&copied, args).output().unwrap();
            let writes = sent && args == DRAIN;
            assert_eq!(kept() != before, writes, "{args:?} and the files");
            let error = String::from_utf8(out.stderr).unwrap();
            let text = if args == PREVIEW && unreadable {
                // A plan needs every note, so it names the unreadable one alone.
                assert_eq!(out.status.code(), Some(1), "{error}");
                assert!(
                    error.starts_with("atask: incomplete calendar scan.")
                        || error.contains("unsupported YAML merge key"),
                    "{error}"
                );
                error
            } else if [VIEW, PREVIEW, DRAIN].contains(&args) {
                assert_eq!(out.status.code(), Some(0), "{args:?}: {error}");
                let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                let reason = held_reason(&report, id);
                // The preview of the calendar plan names no task record.
                let named = !sent && (calendar || args != PREVIEW);
                assert_eq!(reason.is_some(), named, "{args:?}: {report}");
                if let Some(why) = reason.as_ref().filter(|_| args == PREVIEW) {
                    assert!(*why == pointer(id) || why.contains("execution claim"));
                }
                reason.unwrap_or_default()
            } else {
                assert_eq!(out.status.code(), Some(1), "{args:?}: {error}");
                assert!(out.stdout.is_empty() && error.contains(id), "{error}");
                error
            };
            text.contains("google confirm --intent") || text.contains("confirm the record instead")
        })
    }

    // Gives every note a desktop execution claim. Then each text about the
    // record names the claim, says nothing about a change of a note, and offers
    // no command, whatever the text was without the claim.
    fn claims_come_first(root: &Path, id: &str, remote: &str, unreadable: bool, at: &str) {
        const STEPS: [&str; 12] = [
            "Restore",
            "Repair",
            "Reconcile",
            "Correct",
            "Expand",
            "Put the note back",
            "put the ID back",
            "remove that link",
            "remove the field",
            "Its delete waits",
            "google confirm --intent",
            "confirm the record instead",
        ];
        for lifecycle in ["active", "released"] {
            let (_outer, copied) = copy(root);
            let root = copied.as_path();
            let mut claimed = false;
            for (note, task) in [(ONE, "t1"), (TWO, "t2")] {
                if let Ok(text) = fs::read_to_string(root.join(note)) {
                    let text = text.replacen("---\n", &format!("---\ntaskId: {task}\n"), 1);
                    put(root, note, &text);
                    let claim = json!({"taskId":task,"taskPath":note,"lifecycle":lifecycle});
                    save(root, &format!(".maru/task-execution/{task}.json"), &claim);
                    claimed = true;
                }
            }
            if !claimed {
                continue;
            }
            let before = snapshot(root);
            let name = name_of(root, id);
            let intent = name.split_once('=').unwrap().1;
            // Only what settles without a change of a note can still be
            // confirmed, and is still offered.
            let (_outer, tried) = copy(root);
            let fits = confirm(&tried, id, remote).is_ok();
            let op = name_op(root, id);
            assert!(
                !fits || ["complete", "reopen", "delete"].contains(&&*op),
                "{at}"
            );
            let commands: [&[&str]; 6] = [
                VIEW,
                PREVIEW,
                DRAIN,
                &["google", "retry", "--", id],
                &end_args(id, intent, false),
                &[
                    "google",
                    "confirm",
                    "--intent",
                    intent,
                    &format!("--remote-id={remote}"),
                    "--",
                    id,
                ],
            ];
            for args in &commands[..if fits { 5 } else { 6 }] {
                let args = *args;
                let at = format!("{at}, {lifecycle}, {args:?}");
                let out = shipped_cli(root, args).output().unwrap();
                let texts = if out.status.success() {
                    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                    let own = held_reason(&report, id);
                    let calendar = op.starts_with("calendar");
                    assert!(
                        own.is_some() || (args == PREVIEW && !calendar),
                        "{at}: {report}"
                    );
                    let held = report["held"].as_object().into_iter().flatten();
                    let held = held.map(|(_, why)| why.as_str().unwrap().to_owned());
                    held.chain(own).collect()
                } else if args == PREVIEW && unreadable {
                    continue;
                } else {
                    vec![String::from_utf8(out.stderr).unwrap()]
                };
                // A command that refuses a calendar change always says the same.
                let command = ![VIEW, PREVIEW, DRAIN].contains(&args);
                let same = command
                    && op.starts_with("calendar")
                    && (args[1] == "end" || texts[0].contains(UNSENT));
                for text in texts {
                    let named = text.contains("execution claim");
                    assert!(same || named != fits, "{at}: {text}");
                    let steps = &STEPS[..if fits { 10 } else { 12 }];
                    let step = steps.iter().find(|step| text.contains(**step));
                    assert!(step.is_none(), "{at}: {step:?} in {text}");
                }
            }
            assert_eq!(snapshot(root), before, "{at}");
        }
    }

    fn name_op(root: &Path, id: &str) -> String {
        get(root, &record_path(id))["op"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    // An insert returned its ID only to the call that was lost. What the note or
    // the ledger already names for the path is the one ID that can settle.
    #[test]
    fn an_applied_insert_is_confirmed_only_with_an_event_that_fits() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar insert", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(root, &record_path(&id), &record);
        settles(root, &id, FOUND).unwrap();
        for no_id in ["", "a b", ODD] {
            unconfirmed(root, &id, no_id, "remote ID for ");
        }
        let entry = |path: &str| {
            let mut ledger = parse(TRACKED)["ledger"].clone();
            let mut entry = ledger["events"]["evt-a"].clone();
            entry["relPath"] = json!(path);
            ledger["events"] = json!({ (PLAIN): entry });
            ledger
        };
        // The person may name an event that another note has.
        save(root, LEDGER, &entry(TWO));
        settles(root, &id, FOUND).unwrap();
        unconfirmed(
            root,
            &id,
            PLAIN,
            "event \"evt-odd\" already has a ledger entry",
        );
        save(root, LEDGER, &entry(ONE));
        unconfirmed(root, &id, FOUND, "calendar note");
        settles(root, &id, PLAIN).unwrap();
        // A note has one event at most, also over two calendars.
        let foreign = |path: &str| {
            let mut ledger = entry(path);
            ledger["events"][PLAIN]["calendarId"] = json!("elsewhere@example.com");
            ledger
        };
        let second =
            |path: &str| format!("calendar note {path:?} already has event {PLAIN:?} on calendar");
        save(root, LEDGER, &foreign(ONE));
        unconfirmed(root, &id, FOUND, &second(ONE));
        unconfirmed(root, &id, PLAIN, "receipt event evt-odd has a conflicting");
        let (_outer, after) = copy(root);
        ends(&after, &id, true);
        // An entry can spell the path in another way. It counts for the note unless
        // it has a file of its own.
        let other = "tasks/active/ONE.md";
        let one_file = root.join(other).exists();
        for ledger in [entry(other), foreign(other)] {
            save(root, LEDGER, &ledger);
            unconfirmed(root, &id, FOUND, &second(ONE));
            if !one_file {
                put(root, other, TIMED);
                settles(root, &id, FOUND).unwrap();
                fs::remove_file(root.join(other)).unwrap();
            }
        }
        fs::remove_file(root.join(LEDGER)).unwrap();
        put(root, ONE, &linked(TIMED, PLAIN));
        unconfirmed(root, &id, FOUND, "note now points at another event");
        settles(root, &id, PLAIN).unwrap();
    }

    // A drain follows the event of a waiting receipt to a note that moved. A new
    // confirmation waits until the note is back.
    #[test]
    fn a_change_is_confirmed_only_while_its_note_is_at_its_path() {
        for (op, remote) in [("calendar insert", FOUND), ("calendar patch", ODD)] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            save(root, &record_path(&id), &record);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            fs::remove_file(root.join(ONE)).unwrap();
            let bound = if op.ends_with("insert") {
                linked(TIMED, remote)
            } else {
                note.clone()
            };
            put(root, MOVED, &bound);
            let why = format!("the note of this change is not at {ONE:?}, and [{MOVED:?}] links");
            unconfirmed(root, &id, remote, &why);
            fs::remove_file(root.join(MOVED)).unwrap();
            put(root, ONE, &note);
            settles(root, &id, remote).unwrap();
        }
    }

    // Nothing shows which event a call with a damaged ID changed, also where the
    // ledger and the note have the same one.
    #[test]
    fn a_calendar_change_with_a_damaged_event_id_is_not_confirmed() {
        const QUOTED: &str = "\"evt-odd\"";
        for op in ["calendar patch", "calendar delete"] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            record["googleTaskId"] = json!(QUOTED);
            save(root, &record_path(&id), &record);
            let mut ledger = get(root, LEDGER);
            let entry = ledger["events"][ODD].clone();
            ledger["events"] = json!({ (QUOTED): entry });
            save(root, LEDGER, &ledger);
            if op == "calendar patch" {
                put(root, ONE, &linked(TIMED, &format!("'{QUOTED}'")));
            }
            unconfirmed(root, &id, QUOTED, "the record holds \"\\\"evt-odd");
            if op == "calendar delete" {
                record["googleTaskId"] = json!("");
                for error in [MARKERS[0], GONE] {
                    record["status"] = json!("authBlocked");
                    record["lastError"] = json!(error);
                    save(root, &record_path(&id), &record);
                    unconfirmed(root, &id, "", UNTRACKED);
                }
            }
        }
    }

    // The receipt of another change can still move what a confirmation reads, so
    // it is settled first, whatever its ID or its note is.
    #[test]
    fn a_waiting_receipt_comes_before_a_confirmation() {
        for op in ["calendar patch", "calendar insert", "calendar delete"] {
            for (other, path) in [("0", ONE), ("0", TWO), ("zz", ONE), ("zz", TWO)] {
                let at = format!("{op}, {other}, {path}");
                let stub = Stub::new();
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                put(root, TWO, TIMED);
                let mut record = get(root, &record_path(&id));
                record["status"] = json!("syncing");
                record["attempts"] = json!(1);
                save(root, &record_path(&id), &record);
                let remote = if op == "calendar insert" { FOUND } else { ODD };
                settles(root, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                save(root, &record_path(other), &insert_record(true, other, path));
                leave_receipt(root, other, PLAIN);
                let hold = calendar_hold(root, &id, true);
                for drain in [DRAIN, SETTLE_ONLY] {
                    let report = viewed(root, drain, &[&name_of(root, &id)]);
                    let why = report["held"][&id].as_str().unwrap();
                    assert_eq!(why, hold, "{at}: {report}");
                }
                unconfirmed(root, &id, remote, &format!("record {other} has a receipt"));
                let (_outer, after) = copy(root);
                let settled = viewed(&after, SETTLE_ONLY, &[&name_of(&after, other)]);
                if path == TWO {
                    assert_eq!(settled["synced"], json!([other]), "{at}: {settled}");
                    settles(&after, &id, remote).unwrap_or_else(|e| panic!("{at}: {e}"));
                }
                // Either way one of the two can be given up.
                ends(&after, &id, true);
            }
        }
    }

    // The reason of each waiting delete is looked up beside the other one, also
    // while a claim can replace it.
    #[test]
    fn two_waiting_deletes_and_a_claim_refuse_a_confirmation() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(root, &record_path(&id), &record);
        put(
            root,
            TWO,
            "---\ntitle: T\nstatus: active\ntaskId: t2\n---\n",
        );
        let claim = json!({"taskId":"t2","taskPath":TWO,"lifecycle":"active"});
        save(root, ".maru/task-execution/t2.json", &claim);
        for (other, event) in [("0", "evt-0"), ("1", "evt-1")] {
            let mut delete = insert_record(true, other, "tasks/active/gone.md");
            delete["op"] = json!("calendarDelete");
            delete["googleTaskId"] = json!(event);
            delete["status"] = json!("authBlocked");
            delete["attempts"] = json!(1);
            delete["lastError"] = json!(GONE);
            save(root, &record_path(other), &delete);
        }
        for (other, event) in [("0", "evt-0"), ("1", "evt-1")] {
            leave_receipt(root, other, event);
        }
        unconfirmed(root, &id, ODD, "record 0 has a receipt");
        for (other, event) in [("0", "evt-0"), ("1", "evt-1")] {
            assert!(confirm(root, other, event).is_err());
        }
        viewed(
            root,
            SETTLE_ONLY,
            &[&name_of(root, "0"), &name_of(root, "1")],
        );
        settles(root, &id, ODD).unwrap();
    }

    // Of a task the command is offered only where it takes the record. The hold of
    // a calendar change leaves that to the command.
    #[test]
    fn a_confirmation_is_offered_only_after_all_its_checks() {
        type Change = fn(&Path, &mut Value);
        fn edit(root: &Path, from: &str, to: &str) {
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            assert!(note.contains(from), "{note}");
            put(root, ONE, &note.replacen(from, to, 1));
        }
        fn twin(root: &Path) {
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            put(root, TWO, &note);
        }
        let cases: &[(&str, &str, bool, Change)] = &[
            ("calendar patch", "as it is", true, |_, _| {}),
            (
                "calendar patch",
                "entry of another note",
                false,
                |root, _| {
                    let mut ledger = get(root, LEDGER);
                    ledger["events"][ODD]["relPath"] = json!(TWO);
                    save(root, LEDGER, &ledger);
                },
            ),
            ("calendar patch", "link removed", false, |root, _| {
                put(root, ONE, TIMED);
            }),
            ("calendar patch", "note missing", false, |root, _| {
                fs::remove_file(root.join(ONE)).unwrap();
            }),
            (
                "calendar patch",
                "second event of the note",
                false,
                |root, _| {
                    let mut ledger = get(root, LEDGER);
                    ledger["events"]["evt-2"] = ledger["events"][ODD].clone();
                    save(root, LEDGER, &ledger);
                },
            ),
            (
                "calendar patch",
                "event of the note on another calendar",
                false,
                |root, _| {
                    let mut ledger = get(root, LEDGER);
                    let mut entry = ledger["events"][ODD].clone();
                    entry["calendarId"] = json!("elsewhere@example.com");
                    ledger["events"]["evt-2"] = entry;
                    save(root, LEDGER, &ledger);
                },
            ),
            (
                "calendar patch",
                "calendar named by its key",
                false,
                |_, r| {
                    r["calendarId"] = json!("team");
                },
            ),
            (
                "calendar patch",
                "calendar ID is the key of another one now",
                false,
                |root, _| {
                    let settings = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
                    put(root, "workspace.config.yaml", &renamed(&settings));
                },
            ),
            ("calendar insert", "as it is", true, |_, _| {}),
            ("calendar insert", "note missing", false, |root, _| {
                fs::remove_file(root.join(ONE)).unwrap();
            }),
            ("calendar insert", "note linked", true, |root, _| {
                put(root, ONE, &linked(TIMED, "evt-1"));
            }),
            ("calendar insert", "impossible link", false, |root, _| {
                put(root, ONE, &linked(TIMED, "'\"evt-1\"'"));
            }),
            ("calendar insert", "other values", true, |root, _| {
                edit(root, "title: ", "title: Later ");
            }),
            ("calendar insert", "cancelled", true, |root, _| {
                edit(root, "title: ", "status: cancelled\ntitle: ");
            }),
            ("calendar patch", "other values", true, |root, _| {
                edit(root, "title: ", "title: Later ");
            }),
            ("calendar patch", "cancelled", true, |root, _| {
                edit(root, "title: ", "status: cancelled\ntitle: ");
            }),
            ("calendar unbound", "as it is", false, |_, _| {}),
            ("calendar unbound", "no link", false, |root, _| {
                put(root, ONE, TIMED);
            }),
            ("calendar unbound", "moved note", false, |root, _| {
                fs::rename(root.join(ONE), root.join(TWO)).unwrap();
            }),
            ("calendar unbound", "linked twice", false, |root, _| {
                twin(root)
            }),
            ("task insert", "as it is", true, |_, _| {}),
            ("task insert", "note linked", true, |root, _| {
                edit(root, "---\n", "---\ngoogleTaskId: evt-1\n");
            }),
            ("task insert", "item in another note", true, |root, _| {
                put(root, TWO, "---\ngoogleTaskId: evt-2\n---\n");
            }),
            ("task insert", "unreadable note", false, |root, _| {
                fs::write(root.join(TWO), b"\xff").unwrap();
            }),
            ("calendar insert", "unreadable note", false, |root, _| {
                fs::write(root.join(TWO), b"\xff").unwrap();
            }),
            ("task insert", "impossible link", false, |root, _| {
                edit(root, "---\n", "---\ngoogleTaskId: '\"evt-1\"'\n");
            }),
            ("task insert", "linked on another list", false, |root, _| {
                edit(
                    root,
                    "---\n",
                    "---\ngoogleTaskId: evt-1\ngoogleTaskListId: other\n",
                );
            }),
            ("task patch", "as it is", true, |_, _| {}),
            ("task patch", "no title", false, |_, r| {
                r["payload"].as_object_mut().unwrap().remove("title");
            }),
            ("task patch", "list is no text", false, |_, r| {
                r["googleTaskListId"] = json!(["L"]);
            }),
            ("task patch", "note names no list", true, |root, _| {
                edit(root, "googleTaskListId: resolved\n", "");
            }),
            ("task patch", "linked to another task", false, |root, _| {
                edit(root, "googleTaskId: ", "googleTaskId: other");
            }),
            ("task patch", "path outside", false, |_, r| {
                r["taskPath"] = json!("../one.md");
            }),
            ("task complete", "as it is", true, |_, _| {}),
            ("task complete", "two notes", false, |root, _| twin(root)),
            ("task reopen", "two notes", false, |root, _| twin(root)),
            ("task complete", "unreadable note", false, |root, _| {
                fs::write(root.join(TWO), b"\xff").unwrap();
            }),
            (
                "task complete",
                "merge in another note",
                false,
                |root, _| {
                    put(root, TWO, "---\nbase: &b {x: 1}\n<<: *b\n---\n");
                },
            ),
            ("calendar delete", "as it is", true, |_, _| {}),
            (
                "calendar delete",
                "second event of the note",
                true,
                |root, _| {
                    rival(root);
                },
            ),
            ("calendar delete", "linked again", false, |root, _| {
                edit(root, "status: cancelled\n", "");
            }),
            ("calendar delete", "linked all day", false, |root, _| {
                edit(root, "status: cancelled\n", "");
                edit(root, "2026-07-21T10:00:00Z", "2026-07-21");
            }),
            ("calendar delete", "linked twice", false, |root, _| {
                edit(root, "status: cancelled\n", "");
                twin(root);
            }),
            ("task delete", "as it is", true, |_, _| {}),
            ("task delete", "saved ID empty", false, |_, r| {
                r["googleTaskId"] = json!("");
            }),
            ("task delete", "saved ID quoted", false, |_, r| {
                r["googleTaskId"] = json!("\"x\"");
            }),
        ];
        let stub = Stub::new();
        let both = cases.iter().flat_map(|case| [(case, false), (case, true)]);
        for ((op, change, fits, edit), used) in both {
            let at = format!("{op}, {change}, used approval: {used}");
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            if !used {
                record["status"] = json!("authBlocked");
                record["attempts"] = json!(1);
                record["lastError"] = json!(MARKERS[0]);
            }
            edit(root, &mut record);
            save(root, &record_path(&id), &record);
            if used {
                put_used_approval(root, &id);
            }
            let before = snapshot(root);
            // Some of these records no command reads at all.
            let readable = shipped_cli(root, STATUS).output().unwrap().status.success();
            let offered = if readable {
                offers(
                    root,
                    &id,
                    ["unreadable note", "merge in another note"].contains(change),
                )
            } else {
                [false; 5]
            };
            // The hold of a calendar change always offers the command, which
            // says why if it does not take the record. The refusal to end one
            // has asked it.
            let calendar = op.starts_with("calendar");
            let shown = *fits || (calendar && readable);
            let expected = [shown, false, shown, *fits, shown];
            assert_eq!(offered, expected, "{at}");
            if *fits {
                let why = if op.ends_with("insert") {
                    "which nothing can do before the ID is known"
                } else {
                    "confirm the record instead"
                };
                end_refused(root, &id, false, why);
            }
            assert_eq!(snapshot(root), before, "{at}");
            if !readable {
                continue;
            }
            let saved = record["googleTaskId"].as_str().unwrap();
            let remote = if saved.is_empty() { "evt-1" } else { saved };
            claims_come_first(root, &id, remote, *change == "unreadable note", &at);
            let accepted = confirm(root, &id, remote);
            assert_eq!(accepted.is_ok(), *fits, "{at}: {accepted:?}");
            assert_eq!(snapshot(root) == before, !fits, "{at}");
        }
    }

    // A text offers the command only for a record that the command accepts.
    #[test]
    fn a_confirmation_is_offered_only_where_it_is_accepted() {
        let stub = Stub::new();
        for op in [
            "task delete",
            "task complete",
            "calendar delete",
            "calendar patch",
        ] {
            let (template, id) = pending(op, &stub);
            let calendar = op.starts_with("calendar");
            for (status, error) in [
                ("syncing", None),
                ("authBlocked", Some(MARKERS[0])),
                ("authBlocked", Some(GONE)),
                ("ready", None),
                // An empty text says nothing about the call.
                ("ready", Some("")),
                ("authBlocked", Some("")),
            ] {
                for bound in [
                    "here",
                    "by key",
                    "elsewhere",
                    "nowhere",
                    "without a calendar",
                ] {
                    if !calendar && bound != "here" {
                        continue;
                    }
                    let at = format!("{op}, {status}, {error:?}, {bound}");
                    let (_outer, root) = copy(template.path());
                    let root = root.as_path();
                    let mut record = get(root, &record_path(&id));
                    record["status"] = json!(status);
                    record["attempts"] = json!(usize::from(status != "ready"));
                    if let Some(error) = error {
                        record["lastError"] = json!(error);
                    }
                    let mut ledger = json!({"schema":1,"events":{}});
                    if calendar {
                        ledger = get(root, LEDGER);
                    }
                    match bound {
                        "by key" => record["calendarId"] = json!("team"),
                        "elsewhere" => {
                            ledger["events"][ODD]["calendarId"] =
                                json!("other@calendar.example.invalid");
                        }
                        "nowhere" => ledger["events"] = json!({}),
                        "without a calendar" => {
                            record.as_object_mut().unwrap().remove("calendarId");
                        }
                        _ => {}
                    }
                    if calendar {
                        save(root, LEDGER, &ledger);
                    }
                    save(root, &record_path(&id), &record);

                    let before = snapshot(root);
                    let offers = offers(root, &id, false);
                    let (_outer, copied) = copy(root);
                    let accepted = confirm(&copied, &id, ODD);
                    let open = status == "syncing"
                        || matches!(error, Some(e) if e.is_empty() || e == MARKERS[0])
                        || (error == Some(GONE) && op.ends_with("delete"));
                    let fits = open && bound == "here";
                    assert_eq!(accepted.is_ok(), fits, "{at}: {accepted:?}");
                    // Only the command reads the ledger for a calendar change.
                    assert_eq!(offers, [open, false, open, fits, open], "{at}");
                    assert_eq!(snapshot(root), before, "{at}");
                    // What cannot be confirmed can be given up.
                    if calendar {
                        end_refused(root, &id, false, NEEDS);
                        ends(root, &id, true);
                    }
                }
            }
        }
    }

    // The damaged receipt of another record does not hide that this one's own
    // call can be confirmed. A receipt on a prepared record leaves no command.
    #[test]
    fn a_receipt_does_not_hide_or_invent_a_way_out() {
        let stub = Stub::new();
        let (tmp, id) = pending("task complete", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        put(root, TWO, "---\ntitle: Other\nstatus: active\n---\n");
        save(root, &record_path("a"), &insert_record(false, "a", TWO));
        let receipts =
            json!({"schema":"atask.gws-receipts.v1","receipts":{"a":{"intent":"0","result":"x"}}});
        save(root, RECEIPTS, &receipts);
        for (status, attempts, error, open) in [
            ("syncing", 1, None, true),
            ("authBlocked", 1, Some(MARKERS[0]), true),
            ("retryNeeded", 1, Some(MARKERS[2]), true),
            ("ready", 0, Some(UNRECOGNIZED), true),
            ("authBlocked", 1, Some("simulated failure"), false),
            ("ready", 0, None, false),
        ] {
            for web in [false, true] {
                let at = format!("{status}, {error:?}, {web}");
                let (_outer, root) = copy(tmp.path());
                let root = root.as_path();
                record["status"] = json!(status);
                record["attempts"] = json!(attempts);
                record["lastError"] = json!(error);
                save(root, &record_path(&id), &record);
                if web {
                    let mut other = get(root, &record_path("a"));
                    other["webActionId"] = json!("w");
                    save(root, &record_path("a"), &other);
                }
                let name = name_of(root, &id);
                let report = viewed_drain(root, &[&name]);
                let why = report["held"][&id].as_str().unwrap();
                assert!(
                    why.contains(if web {
                        "record a has a receipt"
                    } else {
                        "record a no longer matches its receipt"
                    }),
                    "{at}: {why}"
                );
                // A record of a web action leaves no step to anything behind it.
                let offered = why.contains("google confirm --intent");
                assert_eq!(offered, open && !web, "{at}: {why}");
                if !web {
                    assert_eq!(confirm(root, &id, ODD).is_ok(), open, "{at}");
                }
            }
        }

        let mut other = get(root, &record_path("a"));
        other["status"] = json!("prepared");
        save(root, &record_path("a"), &other);
        let report = held(root, "a", "a receipt exists");
        let why = report["held"]["a"].as_str().unwrap();
        assert!(why.contains("no command settles or ends"), "{why}");
        assert!(!why.contains("Ending a record"), "{why}");
        end_refused(root, "a", true, "a receipt exists");
    }

    // The delete of a gone event needs its links removed, so the entry of the
    // event does not tell the person to keep them. A claim comes before both.
    #[test]
    fn a_linked_event_leaves_the_step_to_its_waiting_delete() {
        let stub = Stub::new();
        for twice in [false, true] {
            let at = format!("{twice}");
            let (tmp, id) = pending("calendar delete", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("authBlocked");
            record["attempts"] = json!(1);
            record["lastError"] = json!(GONE);
            save(root, &record_path(&id), &record);
            leave_receipt(root, &id, ODD);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let mut active = note.replace("status: cancelled\n", "");
            if !twice {
                active = active.replace("2026-07-21T10:00:00Z", "2026-07-21");
            }
            put(root, ONE, &active);
            if twice {
                put(root, TWO, &active);
            }
            let key = format!("calendarEvent:{ODD}");
            let report = ok(root, PREVIEW);
            let why = held_reason(&report, &key).unwrap();
            assert!(
                why.contains(&format!("waits as record {id}")),
                "{at}: {why}"
            );
            for step in [RECONCILE, "Restore a time in calendarStart"] {
                assert!(!why.contains(step), "{at}: {why}");
            }
            let own = held_reason(&run(root, VIEW), &id).unwrap();
            assert_eq!(report["held"][&id], planned(root, &id, &json!(own)), "{at}");
            assert!(own.contains(ONE), "{at}: {own}");
            claims_come_first(root, &id, ODD, false, &at);
            // As the hold of the record says.
            put(root, ONE, TIMED);
            let _ = fs::remove_file(root.join(TWO));
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]), "{at}");
        }
    }

    // A path that no scan accepts does not hide the claim of another note.
    #[test]
    fn a_claim_is_found_when_the_scan_fails_elsewhere() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        let payload = record["payload"].as_object_mut().unwrap();
        assert!(payload.remove("title").is_some());
        save(root, &record_path(&id), &record);
        put(root, "tasks/a:b.md", "");
        // This check refuses before any reads the note.
        let error = confirm(root, &id, ODD).unwrap_err();
        assert!(!error.contains("execution claim"), "{error}");
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        put(root, ONE, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
        let claim = json!({"taskId":"t1","taskPath":ONE,"lifecycle":"active"});
        save(root, ".maru/task-execution/t1.json", &claim);
        let error = confirm(root, &id, ODD).unwrap_err();
        assert!(error.contains("execution claim"), "{error}");
    }

    const LINK_STAYS: &str = "Leave the link of the note and the ledger as they are";

    // The views show the note and the ledger as a waiting receipt will leave
    // them. On disk the note still links the other event.
    #[test]
    fn a_waiting_receipt_does_not_invent_a_note_without_a_link() {
        let tmp = queued_delete();
        let root = tmp.path();
        // Interrupted after the receipt of the delete was saved.
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        let files = [ONE.into(), LEDGER.into(), record_path(&id)];
        let before = files.map(|file: String| (fs::read(root.join(&file)).unwrap(), file));
        assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
        for (bytes, file) in before {
            fs::write(root.join(file), bytes).unwrap();
        }
        let mut ledger = get(root, LEDGER);
        ledger["events"]["evt-b"] = ledger["events"]["evt-a"].clone();
        save(root, LEDGER, &ledger);
        save(root, &record_path("new"), &insert_record(true, "new", ONE));
        for view in [VIEW, PREVIEW] {
            let why = held_reason(&run(root, view), "new").unwrap();
            assert!(why.contains("evt-b") && why.contains(LINK_STAYS), "{why}");
            for claim in ["Restore the backref", "has no link", "The note links"] {
                assert!(!why.contains(claim), "{why}");
            }
        }
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        assert!(note.contains("evt-a"), "{note}");
    }

    // The note moved to a path of another event and lost its link. Which event it
    // belongs to is open, so the receipt does not ask for the link.
    #[test]
    fn a_receipt_never_asks_for_the_link_of_a_moved_note() {
        let tmp = queued_delete();
        let root = tmp.path();
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        fs::remove_file(root.join(record_path(&id))).unwrap();
        save(root, LEDGER, &json!({"schema":1,"events":{}}));
        put(root, ONE, TIMED);
        save(root, &record_path("new"), &insert_record(true, "new", ONE));
        let queued = fs::read(root.join(record_path("new"))).unwrap();
        assert_eq!(ok(root, DRAIN)["synced"], json!(["new"]));
        // Interrupted after the receipt was saved, then moved without the link.
        fs::write(root.join(record_path("new")), queued).unwrap();
        fs::remove_file(root.join(ONE)).unwrap();
        put(root, TWO, TIMED);
        let mut ledger = get(root, LEDGER);
        let entry = ledger["events"].as_object().unwrap().values().next();
        let mut other = entry.unwrap().clone();
        other["relPath"] = json!(TWO);
        ledger["events"]["evt-b"] = other;
        save(root, LEDGER, &ledger);
        for view in [VIEW, PREVIEW] {
            let why = held_reason(&run(root, view), "new").unwrap();
            assert!(why.contains("no live backref for"), "{why}");
            assert!(!why.contains("event link before replay"), "{why}");
        }
    }

    // As `google approve` writes it, also where that command would refuse.
    fn put_approval(root: &Path, id: &str) {
        let intent = name_of(root, id).split_once('=').unwrap().1.to_owned();
        let mut record = get(root, &record_path(id));
        record["sendApproval"] =
            json!({"intent":intent,"approvedAt":chrono::Utc::now().to_rfc3339()});
        save(root, &record_path(id), &record);
    }

    // The approval that the publication of a plan gives the records it queues.
    fn put_plan_approval(root: &Path, id: &str) {
        put_approval(root, id);
        let mut record = get(root, &record_path(id));
        record["sendApproval"]["plan"] = json!("f".repeat(64));
        save(root, &record_path(id), &record);
    }

    // As if the hour of its approval had passed, which is never older than one
    // that an earlier call used.
    fn expire(root: &Path, id: &str) {
        let mut record = get(root, &record_path(id));
        record["sendApproval"]["approvedAt"] = json!("2026-01-01T00:00:00Z");
        save(root, &record_path(id), &record);
        let mut receipts = get(root, RECEIPTS);
        receipts["usedApprovals"][id] = json!("2025-12-31T00:00:00Z");
        save(root, RECEIPTS, &receipts);
    }

    // The file of a record from before the call that used its approval.
    fn put_used_approval(root: &Path, id: &str) {
        let now = chrono::Utc::now().to_rfc3339();
        let mut record = get(root, &record_path(id));
        record["sendApproval"] = json!({"intent":"","approvedAt":now});
        save(root, &record_path(id), &record);
        let mut receipts = if root.join(RECEIPTS).exists() {
            get(root, RECEIPTS)
        } else {
            json!({"schema":"atask.gws-receipts.v1","receipts":{}})
        };
        receipts["usedApprovals"] = json!({(id):now});
        save(root, RECEIPTS, &receipts);
    }

    // Any of the events may be right, also when the note has no link and the
    // ledger has one event. So no text says which link the note should have.
    #[test]
    fn a_new_insert_never_replaces_the_link_of_its_note() {
        const OTHER: &str = "other@calendar.example.invalid";
        let notes = [
            "",
            "calendarEventId: ''\n",
            "calendarEventId: null\n",
            "calendarId: team\n",
            "calendarId: other\n",
            "calendarId: team\ncalendar_id: other\n",
            "calendarEventId: evt-a\n",
            "calendar_event_id: evt-a\n",
            "calendarEventId: evt-b\n",
            "calendarEventId: evt-a\ncalendarId: other\n",
            "calendarEventId: evt-a\ncalendar_event_id: evt-b\n",
            "calendarEventId: [evt-a]\n",
            "calendarEventId: \"evt-a\\nRun this\"\n",
            "base: &b {calendarEventId: evt-b}\n<<: *b\n",
        ];
        let ledgers = [
            &[("evt-a", DEFAULT)][..],
            &[("evt-a", DEFAULT), ("evt-b", DEFAULT)],
            &[("evt-a", DEFAULT), ("evt-b", OTHER)],
            &[("evt-a", DEFAULT), ("evt\nRun this", DEFAULT)],
        ];
        let stub = Stub::new();
        for status in ["ready", "syncing"] {
            let (tmp, id) = pending("calendar insert", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!(status);
            save(root, &record_path(&id), &record);
            put_approval(root, &id);
            for fields in notes {
                let note = TIMED.replacen("---\n", &format!("---\n{fields}"), 1);
                put(root, ONE, &note);
                for events in ledgers {
                    let at = format!("{fields:?}, {events:?}, {status}");
                    let mut ledger = json!({"schema":1,"events":{}});
                    for (event, calendar) in events {
                        ledger["events"][event] = json!({"calendarId":calendar,"relPath":ONE,"payload":record["calendar"]});
                    }
                    save(root, LEDGER, &ledger);
                    let held = held_reason(&run(root, VIEW), &id).unwrap();
                    let preview = cli(root, PREVIEW).output().unwrap();
                    let texts = [
                        held.clone(),
                        String::from_utf8(preview.stdout).unwrap(),
                        String::from_utf8(preview.stderr).unwrap(),
                    ];
                    for text in &texts {
                        assert!(!text.contains("Restore the backref"), "{at}: {text}");
                        assert!(!text.contains("\nRun this"), "{at}: {text}");
                    }
                    // An interrupted insert names its own recovery first.
                    if status == "ready" {
                        assert!(held.contains(UNSENT), "{at}: {held}");
                    }
                }
            }
        }
        assert_eq!(stub.calls().len(), 0);
    }

    // Settings in which the ID of each calendar is also the key of another one.
    // One read-only ID is a key of the default.
    fn collide(root: &Path) {
        let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
        let archive = "{ id: archive@calendar.example.invalid }";
        let writable = format!(
            "      calendars:\n        team@calendar.example.invalid: {archive}\n        shared@calendar.example.invalid: {archive}\n        person@example.invalid: {{ id: {DEFAULT} }}\n"
        );
        let read_only =
            format!("      read_only:\n        other@calendar.example.invalid: {archive}\n");
        let changed = config
            .replacen("      calendars:\n", &writable, 1)
            .replacen("      read_only:\n", &read_only, 1);
        assert_eq!(changed.matches("archive@").count(), 3);
        put(root, "workspace.config.yaml", &changed);
    }

    // The same ID in another calendar is another event, whether or not a drain
    // could send to that calendar.
    #[test]
    fn a_claim_on_a_foreign_event_does_not_hide_the_reason() {
        const OTHER: &str = "other@calendar.example.invalid";
        const SHARED: &str = "shared@calendar.example.invalid";
        const MISSING: &str = "missing";
        let stub = Stub::new();
        let (tmp, id) = pending("calendar delete", &stub);
        let root = tmp.path();
        let mut ledger = get(root, LEDGER);
        ledger["events"] = json!({});
        save(root, LEDGER, &ledger);
        let claim = json!({"taskId":"t2","taskPath":TWO,"lifecycle":"active"});
        save(root, ".maru/task-execution/t2.json", &claim);
        let notes = [
            ("", DEFAULT),
            ("calendarId: team\n", DEFAULT),
            ("calendarId: team@calendar.example.invalid\n", DEFAULT),
            ("calendarId: other\n", OTHER),
            ("calendarId: other@calendar.example.invalid\n", OTHER),
            ("calendarId: shared\n", SHARED),
            ("calendarId: nowhere\n", "nowhere"),
            ("calendarId: person@example.invalid\n", "primary"),
        ];
        let records = [
            (DEFAULT, DEFAULT),
            ("team", DEFAULT),
            (OTHER, OTHER),
            ("other", OTHER),
            (SHARED, SHARED),
            ("shared", SHARED),
            // A record without a calendar names no event for certain.
            (MISSING, MISSING),
        ];
        for collided in [false, true] {
            if collided {
                collide(root);
            }
            for (saved, target) in records {
                let mut record = get(root, &record_path(&id));
                record["status"] = json!("authBlocked");
                record["attempts"] = json!(1);
                record["lastError"] = json!(GONE);
                record["calendarId"] = json!(saved);
                if saved == MISSING {
                    record.as_object_mut().unwrap().remove("calendarId");
                }
                save(root, &record_path(&id), &record);
                for (field, calendar) in notes {
                    let at = format!("{saved}, {field:?}, {collided}");
                    // A note names a calendar by key first, a record by ID.
                    let keyed = collided && field.contains("other@");
                    let calendar = if keyed { "archive" } else { calendar };
                    let note = format!(
                        "---\ntaskId: t2\ncalendarEventId: {}\n{field}calendarStart: '2026-07-21T10:00:00Z'\n---\n",
                        json!(ODD)
                    );
                    put(root, TWO, &note);
                    let same = calendar == target;
                    let view = held_reason(&run(root, VIEW), &id).unwrap();
                    let shown = planned(root, &id, &json!(view));
                    assert_eq!(run(root, PREVIEW)["held"][&id], shown, "{at}");
                    assert_eq!(view.contains("execution claim"), same, "{at}: {view}");
                    let hold = calendar_hold(root, &id, false);
                    assert_eq!(view == hold, !same, "{at}: {view}");
                    let error = settles(root, &id, ODD).unwrap_err();
                    let cause = if same {
                        "execution claim"
                    } else if saved == MISSING {
                        "missing calendarId"
                    } else if target != DEFAULT {
                        "calendar_destination_"
                    } else if saved != target {
                        KEYED
                    } else {
                        UNTRACKED
                    };
                    assert!(error.contains(cause), "{at}: {error}");
                }
            }
        }
    }

    // A preview that holds an event names only the delete of that event, and asks
    // for one link only where every link names it.
    #[test]
    fn a_held_event_is_compared_with_its_calendar() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar delete", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(GONE);
        let linked = |calendar: &str| {
            let fields = format!("---\ncalendarEventId: {}\n{calendar}", json!(ODD));
            TIMED.replacen("---\n", &fields, 1)
        };
        put(root, ONE, &linked(""));
        let decide = "until the person has decided which event belongs to each note";
        let needs = "until the person has decided what the event needs";
        for collided in [false, true] {
            if collided {
                collide(root);
            }
            for (saved, calendar, says, never) in [
                (DEFAULT, "", "waits as record", decide),
                ("team", "calendarId: other\n", "waits as record", decide),
                (
                    "other",
                    "",
                    "until the person has decided",
                    "waits as record",
                ),
                (
                    "missing",
                    "",
                    "until the person has decided",
                    "waits as record",
                ),
                ("", "", needs, "waits as record"),
                ("", "calendarId: other\n", needs, "waits as record"),
                (
                    "",
                    "calendarId: person@example.invalid\n",
                    needs,
                    "waits as record",
                ),
            ] {
                if saved.is_empty() {
                    fs::remove_file(root.join(record_path(&id))).unwrap_or_default();
                    fs::remove_file(root.join(RECEIPTS)).unwrap_or_default();
                } else {
                    record["calendarId"] = json!(saved);
                    if saved == "missing" {
                        record.as_object_mut().unwrap().remove("calendarId");
                    }
                    save(root, &record_path(&id), &record);
                    leave_receipt(root, &id, ODD);
                }
                put(root, TWO, &linked(calendar));
                let report = run(root, PREVIEW);
                let why = held_reason(&report, &format!("calendarEvent:{ODD}")).unwrap();
                assert!(
                    why.contains(says),
                    "{saved}, {calendar:?}, {collided}: {why}"
                );
                assert!(
                    !why.contains(never),
                    "{saved}, {calendar:?}, {collided}: {why}"
                );
            }
        }
        // An ignored note does not have to be valid, so its calendar may be unclear.
        put(root, ".maruignore", TWO);
        put(root, TWO, &linked("calendarId: team\ncalendar_id: other\n"));
        let why = held_reason(&run(root, PREVIEW), &format!("calendarEvent:{ODD}")).unwrap();
        assert!(why.contains(needs) && !why.contains("on one note"), "{why}");
        // Offline the notes are repaired, unless they may name different events.
        for (calendar, says) in [("", "on one note"), ("calendarId: other\n", decide)] {
            let tmp = fixture(&json!({"notes":{(ONE):linked(""),(TWO):linked(calendar)}}));
            let report = run(tmp.path(), PREVIEW);
            let why = held_reason(&report, &format!("calendarEvent:{ODD}")).unwrap();
            assert!(why.contains(says), "{calendar:?}: {why}");
        }
        // The delete says so when its note names another calendar.
        let entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        for (calendar, foreign) in [
            ("", false),
            ("team", false),
            (DEFAULT, false),
            ("other", true),
            ("person@example.invalid", true),
        ] {
            let named = match calendar {
                "" => String::new(),
                name => format!("calendarId: {name}\n"),
            };
            let note = format!("---\nstatus: cancelled\ncalendarEventId: evt-a\n{named}");
            let note = TIMED.replacen("---\n", &note, 1);
            let mut events = json!({"evt-a":entry});
            events["evt-a"]["relPath"] = json!(ONE);
            let ledger = json!({"schema":1,"events":events});
            let tmp = live(&json!({"notes":{(ONE):note},"ledger":ledger}), &stub);
            for collided in [false, true] {
                if collided {
                    collide(tmp.path());
                }
                let report = shipped(tmp.path(), PREVIEW);
                let why = held_reason(&report, "calendarDelete:evt-a").unwrap_or_default();
                let says = why.contains(&format!("names calendar {calendar:?}"));
                assert_eq!(says, foreign, "{calendar:?}, {collided}: {why}");
            }
        }
    }

    // Only the desktop app may change a claimed note, so the claim is named
    // before any advice to change its link.
    #[test]
    fn a_claim_comes_before_the_advice_to_change_a_link() {
        const CLAIM: &str = ".maru/task-execution/t1.json";
        let stub = Stub::new();
        const BOTH: &[&[&str]] = &[VIEW, PREVIEW];
        let check = |root: &Path, commands: &[&[&str]], key: &str, note: &str, advice: &str| {
            let text = fs::read_to_string(root.join(note)).unwrap();
            put(root, note, &text.replacen("---\n", "---\ntaskId: t1\n", 1));
            // Each command names the reason itself, or the error stops it.
            let reasons = || -> Vec<String> {
                let reason = |args: &&[&str]| {
                    let out = shipped_cli(root, args).output().unwrap();
                    if !out.status.success() {
                        return String::from_utf8(out.stderr).unwrap();
                    }
                    let report = serde_json::from_slice(&out.stdout).unwrap();
                    held_reason(&report, key).unwrap_or_else(|| panic!("{args:?}: {report}"))
                };
                commands.iter().map(reason).collect()
            };
            for (args, reason) in commands.iter().zip(reasons()) {
                let pointed = *args == PREVIEW && reason == pointer(key);
                assert!(reason.contains(advice) || pointed, "{reason}");
            }
            for lifecycle in ["active", "released"] {
                let claim = json!({"taskId":"t1","taskPath":note,"lifecycle":lifecycle});
                save(root, CLAIM, &claim);
                for reason in reasons() {
                    assert!(
                        reason.contains("execution claim") && !reason.contains(advice),
                        "{reason}"
                    );
                }
            }
        };

        // A calendar change, whose hold leads to its end.
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        check(root, BOTH, &id, ONE, "Ending a record");
        // Another note that links its event too.
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        put(root, TWO, &fs::read_to_string(root.join(ONE)).unwrap());
        check(root, BOTH, &id, TWO, "Ending a record");

        // A note that lost the link to its event in the ledger.
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        fs::remove_file(root.join(record_path(&id))).unwrap();
        put(root, ONE, TIMED);
        let key = format!("calendarInsert:{ONE}");
        check(root, &[PREVIEW], &key, ONE, LINK_STAYS);

        // Task checks that a live record only reaches after its own recovery:
        // a delete whose task is still linked, a note that lost its ID, and one
        // whose ID is no single value.
        for (op, status, link, advice) in [
            ("delete", "ready", "googleTaskId: T\n", "Reconcile the task"),
            ("upsert", "syncing", "", "put the ID back"),
            ("upsert", "ready", "googleTaskId: [T]\n", "remove the field"),
        ] {
            let tmp = pair();
            let root = tmp.path();
            let mut record = insert_record(false, "one", ONE);
            record["op"] = json!(op);
            record["status"] = json!(status);
            record["googleTaskId"] = json!("T");
            save(root, &record_path("one"), &record);
            put(root, ONE, &format!("---\ntitle: Initial\n{link}---\n"));
            check(root, &[VIEW], "one", ONE, advice);
        }
    }

    // The timed note with the link to an event ID that YAML has to quote.
    fn linked_to(event: &str) -> String {
        linked(TIMED, &json!(event).to_string())
    }
    fn id_of_event(record: &Value) -> String {
        record["googleTaskId"].as_str().unwrap().to_owned()
    }

    // A desktop execution claim stops a live record, settled by its receipt or
    // not, and no text sends the person into the app.
    #[test]
    fn a_claim_on_a_live_record_does_not_lead_into_the_app() {
        for receipt in [true, false] {
            let stub = Stub::new();
            let (tmp, id) = pending("calendar insert", &stub);
            let root = tmp.path();
            if receipt {
                let mut record = get(root, &record_path(&id));
                record["status"] = json!("syncing");
                record["attempts"] = json!(1);
                record["lastError"] = json!(MARKERS[0]);
                save(root, &record_path(&id), &record);
                leave_receipt(root, &id, "evt-1");
            }
            put(root, ONE, &TIMED.replacen("---\n", "---\ntaskId: t1\n", 1));
            let calls = stub.calls().len();
            for lifecycle in ["active", "released"] {
                let claim = json!({"taskId":"t1","taskPath":ONE,"lifecycle":lifecycle});
                save(root, ".maru/task-execution/t1.json", &claim);
                if !receipt {
                    not_approved(root, &id, &[], "execution claim");
                }
                let name = name_of(root, &id);
                let report = viewed(root, SETTLE_ONLY, &[&name]);
                let preview = ok(root, PREVIEW);
                for text in [&report["held"][&id], &preview["held"][&id]] {
                    let text = text.as_str().unwrap();
                    assert!(
                        text.contains("execution claim")
                            && text.contains("keep the app closed")
                            && text.contains("docs/live-run.md"),
                        "{text}"
                    );
                }
                refused(root, &publish_reviewed(&preview), "");
            }
            assert_eq!(stub.calls().len(), calls);
            // Without the claim the receipt settles, still without a call.
            fs::remove_file(root.join(".maru/task-execution/t1.json")).unwrap();
            let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
            assert_eq!(report["synced"] == json!([id]), receipt, "{report}");
            assert_eq!(stub.calls().len(), calls);
        }
    }

    // Issue #46: the queued fields of an unbound event may be older than the
    // event. Live it stays held whatever the notes link to, also when it is
    // due, and no text asks for a change of the links.
    #[test]
    fn an_unbound_event_waiting_for_a_retry_stays_held() {
        const MOVED: &str = "tasks/active/three.md";
        const TIME: &str = "'2026-07-21T10:00:00Z'";
        let stub = Stub::new();
        let (tmp, id) = pending("calendar unbound", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("retryNeeded");
        record["attempts"] = json!(1);
        let event = id_of_event(&record);
        let entry =
            |path: &str| json!({"calendarId":DEFAULT,"relPath":path,"payload":record["calendar"]});
        // A note that moved, whose new path a publication would save.
        put(root, MOVED, &linked(TIMED, "evt-moved"));
        let ledger = json!({"schema":1,"events":{"evt-moved":entry("tasks/active/old.md")}});
        let mut taken = ledger.clone();
        taken["events"]["evt-other"] = entry(ONE);
        let own = linked_to(&event);
        let inactive = own.replacen("---\n", "---\nstatus: cancelled\n", 1);
        let foreign = own.replacen("---\n", "---\ncalendarId: readonly\n", 1);
        let calls = stub.calls().len();
        let all_day = linked_to(&event).replace(TIME, "'2026-07-21'");
        assert_ne!(all_day, own);
        for (one, two, ledger) in [
            (TIMED, None, &ledger),
            (&own, None, &ledger),
            (&linked(TIMED, "evt-new"), None, &ledger),
            (&own, Some(&own), &ledger),
            (&inactive, None, &ledger),
            (&foreign, None, &ledger),
            (&all_day, None, &ledger),
            (&own, None, &taken),
        ] {
            put(root, ONE, one);
            let _ = fs::remove_file(root.join(TWO));
            if let Some(two) = two {
                put(root, TWO, two);
            }
            save(root, LEDGER, ledger);
            for (error, due) in [
                (Value::Null, Value::Null),
                (Value::Null, json!("2999-01-01T00:00:00Z")),
                (json!(MARKERS[2]), Value::Null),
                (json!(MARKERS[2]), json!("2999-01-01T00:00:00Z")),
            ] {
                let at = format!("{one}, {two:?}, {error}, {due}");
                record["lastError"] = error.clone();
                record["nextRetryAt"] = due;
                save(root, &record_path(&id), &record);
                let before = snapshot(root);
                let report = held(root, &id, UNSENT);
                let why = report["held"][&id].as_str().unwrap();
                assert_eq!(why, calendar_hold(root, &id, !error.is_null()), "{at}");
                // No state of the notes changes that it stays held.
                for cause in ["duplicate backref", "is inactive", "all-day", "local time"] {
                    assert!(!why.contains(cause), "{at}: {why}");
                }
                let settle = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
                assert_eq!(settle["held"][&id], why, "{at}");
                let plan = ok(root, PREVIEW);
                assert_eq!(plan["held"][&id], pointer(&id), "{at}");
                let shared = plan["held"][&format!("calendarEvent:{event}")].as_str();
                assert_eq!(shared.is_some(), two.is_some(), "{at}: {plan}");
                refused(root, &publish_reviewed(&plan), WAITS);
                let args = ["google", "retry", "--", &id];
                shipped_refused(root, &args, UNSENT);
                let retry = shipped_cli(root, &args).output().unwrap().stderr;
                let retry = String::from_utf8(retry).unwrap();
                assert_eq!(snapshot(root), before, "{at}");
                for text in [why, &retry] {
                    assert!(text.contains(UNSENT), "{at}: {text}");
                    let unknown = text.contains("may or may not have been applied");
                    assert_eq!(unknown, !error.is_null(), "{at}: {text}");
                    assert_eq!(text.contains("google confirm"), unknown, "{at}: {text}");
                    for step in [APPROVE, "link it", SHOW_NEXT, NO_APPROVAL] {
                        assert!(!text.contains(step), "{step}, {at}: {text}");
                    }
                }
                // It ends only with the statement. The plan after it goes by the
                // notes alone.
                let (_outer, copied) = copy(root);
                end_refused(&copied, &id, false, NEEDS);
                ends(&copied, &id, true);
                let plan = ok(&copied, PREVIEW);
                // Google cannot have this event ID, so the event is not adopted.
                let of = |a: &Value| {
                    a["eventId"] == event && (a["action"] == "adopt" || a["action"] == "patch")
                };
                assert!(
                    !plan["actions"].as_array().unwrap().iter().any(of),
                    "{at}: {plan}"
                );
                let kept = plan["held"][&format!("calendarEvent:{event}")].as_str();
                assert_eq!(kept.is_some(), one == own, "{at}: {plan}");
                // Two notes that share the event do not lead to a send either.
                if let Some(text) = shared {
                    assert!(
                        text.contains("until the person has decided"),
                        "{at}: {text}"
                    );
                    assert!(!text.contains("Sending one record"), "{at}: {text}");
                }
                for text in [why, &retry, shared.unwrap_or_default()] {
                    for step in [
                        "on one note",
                        "on exactly one",
                        "Reconcile the",
                        "Restore the backref",
                        "unlinked",
                    ] {
                        assert!(!text.contains(step), "{at}: {step}: {text}");
                    }
                }
            }
        }
        assert_eq!(stub.calls().len(), calls);
    }

    // A reader that keeps only the last of two equal fields would miss the
    // first, which may be a server error or another result.
    #[test]
    fn a_repeated_outcome_field_settles_nothing() {
        for printed in [
            r#"{"error":{"code":500,"code":429}}"#,
            r#"{"error":{"code":500},"error":{"code":429}}"#,
            r#"{"error":{"code":500},"error":null,"id":"task-1"}"#,
            r#"{"id":"task-1","id":"task-2"}"#,
            r#"{"error":{"code":403,"errors":[{"reason":"x","reason":"rateLimitExceeded"}]}}"#,
            r#"{"error":{"code":400,"message":"backend error","message":"Invalid argument"}}"#,
        ] {
            for exit in ["say", "refuse"] {
                let stub = Stub::new();
                let (tmp, id) = pending("task insert", &stub);
                let root = tmp.path();
                approved(root, &id, &[]);
                fs::write(stub.dir.path().join("say"), printed).unwrap();
                fs::write(stub.dir.path().join("tell"), "").unwrap();
                stub.mode(exit);
                let report = run(root, DRAIN);
                let at = format!("{exit} {printed}");
                let why = report["held"][&id].as_str().unwrap();
                assert!(why.starts_with("provider_outcome_unknown:"), "{at}: {why}");
                assert!(why.contains("repeats a field"), "{at}: {why}");
                assert_eq!(get(root, &record_path(&id))["googleTaskId"], "", "{at}");
                assert_eq!(get(root, RECEIPTS)["receipts"], json!({}), "{at}");
            }
        }
        // Any other field says nothing about the outcome.
        let stub = Stub::new();
        let (tmp, id) = pending("task insert", &stub);
        approved(tmp.path(), &id, &[]);
        let printed = r#"{"id":"task-1","summary":"a","summary":"b"}"#;
        fs::write(stub.dir.path().join("say"), printed).unwrap();
        stub.mode("say");
        assert_eq!(ok(tmp.path(), DRAIN)["synced"], json!([id]));
    }

    // A note that already carries the ID of a waiting receipt is not adopted by
    // a new publication: the drain settles it, also after a move.
    #[test]
    fn a_moved_note_with_a_waiting_receipt_is_pending() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar insert", &stub);
        let root = tmp.path();
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        put(root, ONE, &linked(&note, PLAIN));
        leave_receipt(root, &id, PLAIN);
        fs::rename(root.join(ONE), root.join(TWO)).unwrap();
        let plan = ok(root, PREVIEW);
        assert_eq!(plan["counts"]["adopted"], 0, "{plan}");
        assert_eq!(plan["counts"]["pending"], 1, "{plan}");
        let calls = stub.calls().len();
        assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
        assert_eq!(stub.calls().len(), calls);
        let ledger = get(root, LEDGER);
        assert_eq!(ledger["events"][PLAIN]["relPath"], TWO);
    }

    // The hold of a calendar change says the same without its note. That of a web
    // action says what google status does.
    #[test]
    fn a_missing_note_of_an_unbound_update_asks_for_no_note() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar unbound", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        record["lastError"] = json!(MARKERS[0]);
        save(root, &record_path(&id), &record);
        fs::remove_file(root.join(ONE)).unwrap();
        let hold = calendar_hold(root, &id, true);
        assert_eq!(held(root, &id, &hold)["held"][&id], hold);
        unconfirmed(root, &id, ODD, UNTRACKED);
        let record = web(record);
        save(root, &record_path(&id), &record);
        let report = held(root, &id, LEAVE);
        let rows = ok(root, STATUS);
        let row = rows.as_array().unwrap().iter().find(|r| r["id"] == *id);
        assert_eq!(row.unwrap()["webHold"], report["held"][&id]);
    }

    // The ID becomes a note's link and part of a call, so an invisible
    // character in it is never accepted.
    #[test]
    fn a_saved_id_with_a_control_character_is_not_confirmed() {
        for saved in [
            "e\u{0}vt",
            "e\nvt",
            "e\u{7f}vt",
            "e\u{9b}vt",
            "e\u{2028}vt",
            "e\u{2029}vt",
        ] {
            let stub = Stub::new();
            let (tmp, id) = pending("task delete", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("authBlocked");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            record["googleTaskId"] = json!(saved);
            save(root, &record_path(&id), &record);
            let before = snapshot(root);
            let intent = intent(root);
            let args = ["google", "confirm", "--intent", &intent, "--remote-id"];
            let error = refusal(root, &[&args[..], &["evt", "--", &id]].concat());
            assert!(
                error.contains("cannot be a Google ID"),
                "{saved:?}: {error}"
            );
            assert_eq!(snapshot(root), before, "{saved:?}");
        }
    }

    // `--remote-id -- ID` would otherwise save the separator as the ID, even
    // for a malformed record that already holds it. A saved ID in quotes is
    // malformed as well.
    #[test]
    fn a_separator_or_quoted_text_is_not_a_remote_id() {
        for (op, saved) in [
            ("task insert", "--"),
            ("task delete", "--"),
            ("task delete", "\"evt\""),
            ("task delete", "'evt'"),
            ("task delete", " \"evt\" "),
            ("task delete", "evt "),
        ] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("authBlocked");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            if op == "task delete" {
                record["googleTaskId"] = json!(saved);
            }
            save(root, &record_path(&id), &record);
            let before = snapshot(root);
            let error = if op == "task delete" {
                confirm(root, &id, saved).unwrap_err()
            } else {
                let command = format!(
                    "atask --workspace . google confirm --intent {} --remote-id -- {id}",
                    intent(root)
                );
                shell(root, &command, "").unwrap_err()
            };
            let reason = if op == "task delete" {
                "cannot be a Google ID, so no remote ID can confirm it"
            } else {
                "remote ID for"
            };
            assert!(error.contains(reason), "{op} {saved}: {error}");
            assert_eq!(snapshot(root), before, "{op} {saved}");
        }
    }

    // An inserted task is on the list its record names. A note on another list
    // cannot take its ID, at the confirmation or in a later drain.
    #[test]
    fn a_confirmed_insert_does_not_link_a_note_on_another_list() {
        for (recorded, noted, fits) in [
            (Some("resolved"), Some("resolved"), true),
            (Some("resolved"), None, true),
            (Some("@default"), None, true),
            (None, Some("@default"), true),
            (None, None, true),
            (Some("resolved"), Some("other"), false),
            (Some("resolved"), Some("@default"), false),
            (None, Some("other"), false),
            (Some("@default"), Some("other"), false),
        ] {
            let at = format!("{recorded:?}, {noted:?}");
            let stub = Stub::new();
            let (tmp, id) = pending("task insert", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("authBlocked");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            let fields = record.as_object_mut().unwrap();
            fields.remove("googleTaskListId");
            if let Some(list) = recorded {
                record["googleTaskListId"] = json!(list);
            }
            save(root, &record_path(&id), &record);
            let plain = fs::read_to_string(root.join(ONE)).unwrap();
            let listed = noted.map_or(plain.clone(), |list| {
                plain.replace("title:", &format!("googleTaskListId: '{list}'\ntitle:"))
            });
            put(root, ONE, &listed);
            let before = snapshot(root);
            let confirmed = confirm(root, &id, "task-1");
            assert_eq!(confirmed.is_ok(), fits, "{at}: {confirmed:?}");
            let named = |text: &str| {
                let list = recorded.unwrap_or("@default");
                text.contains(&format!("but the call was made on {list:?}"))
                    && text.contains(&format!("names task list {:?}", noted.unwrap()))
                    && text.contains("set the note's googleTaskListId to that list")
            };
            if let Err(error) = confirmed {
                assert!(named(&error), "{at}: {error}");
                assert_eq!(snapshot(root), before, "{at}");
                // The list changes after the confirmation instead.
                put(root, ONE, &plain);
                confirm(root, &id, "task-1").unwrap();
                put(root, ONE, &listed);
                let report = viewed_drain(root, &[&name_of(root, &id)]);
                let why = report["held"][&id].as_str().unwrap();
                assert!(named(why), "{at}: {why}");
                assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), listed, "{at}");
                // The printed step, with the task still on the record's list.
                let list = recorded.unwrap_or("@default");
                put(root, ONE, &listed.replace(noted.unwrap(), list));
            }
            let report = viewed_drain(root, &[&name_of(root, &id)]);
            assert_eq!(report["synced"], json!([id]), "{at}");
            let text = fs::read_to_string(root.join(ONE)).unwrap();
            assert!(
                text.contains("googleTaskId: \"task-1\"") || text.contains("googleTaskId: task-1"),
                "{at}: {text}"
            );
            assert_eq!(stub.calls().len(), 0, "{at}");
        }
    }

    // The queued path and the note spell one file in two ways. The note already
    // has the returned ID, so it is not another note with the same task.
    #[test]
    fn an_insert_settles_when_its_note_is_spelled_another_way() {
        let stub = Stub::new();
        let (tmp, id) = pending("task insert", &stub);
        let root = tmp.path();
        let queued = ONE.replace(".md", ".MD");
        if !root.join(&queued).exists() {
            return; // Only a volume that ignores case has two spellings.
        }
        let mut record = get(root, &record_path(&id));
        record["taskPath"] = json!(queued);
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(MARKERS[0]);
        save(root, &record_path(&id), &record);
        let plain = fs::read_to_string(root.join(ONE)).unwrap();
        put(
            root,
            ONE,
            &plain.replace("title:", "googleTaskId: task-1\ntitle:"),
        );
        confirm(root, &id, "task-1").unwrap();
        let report = viewed_drain(root, &[&name_of(root, &id)]);
        assert_eq!(report["synced"], json!([id]), "{report}");
        assert!(stub.calls().is_empty());
    }

    // Two preparations of one missing note that never landed hold nothing: a
    // drain drops both, and the calendar plan says the same.
    #[test]
    fn preparations_that_never_landed_hold_no_calendar_plan() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        for id in ["first", "second"] {
            let mut record = insert_record(true, id, "tasks/active/gone.md");
            record["status"] = json!("prepared");
            save(root, &record_path(id), &record);
        }
        let plan = ok(root, PREVIEW);
        assert_eq!(plan["held"], json!({}), "{plan}");
        let report = viewed_drain(root, &[]);
        assert_eq!(report["discarded"], json!(["first", "second"]), "{report}");
        assert_eq!(ok(root, STATUS), json!([]));
        assert!(stub.calls().is_empty());
    }

    // Help stays a flag where the ID is missing, and an ID that starts with a
    // hyphen needs the equals sign.
    #[test]
    fn help_is_not_a_remote_id() {
        let stub = Stub::new();
        let (tmp, id) = pending("task insert", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(MARKERS[0]);
        save(root, &record_path(&id), &record);
        let intent = intent(root);
        let before = snapshot(root);
        let run = |tail: &[&str]| {
            let head = ["google", "confirm", "--intent", &intent];
            let out = cli(root, &[&head, tail].concat()).output().unwrap();
            let text = [out.stdout, out.stderr].concat();
            (out.status.success(), String::from_utf8(text).unwrap())
        };
        for flag in ["--help", "-h"] {
            for tail in [
                &["--remote-id", flag][..],
                &["--remote-id", flag, "--", &id],
            ] {
                let (done, text) = run(tail);
                assert!(
                    done && text.contains("Usage: atask google confirm"),
                    "{text}"
                );
            }
        }
        for (tail, why) in [
            (&["--remote-id", "--", &id][..], "remote ID for"),
            (&["--remote-id=", "--", &id], "remote ID for"),
            (&["--remote-id", "-evt", "--", &id], "unexpected argument"),
            (&["--", &id], "--remote-id"),
        ] {
            let (done, text) = run(tail);
            assert!(!done && text.contains(why), "{tail:?}: {text}");
        }
        assert_eq!(snapshot(root), before);
        let (done, text) = run(&["--remote-id=-evt", "--", &id]);
        assert!(done, "{text}");
        assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], "-evt");

        // The refusal of a second one prints the drain that settles it, whole.
        let (done, text) = run(&["--remote-id=-evt", "--", &id]);
        assert!(!done);
        for (mark, outcome) in [("Run ", "settle"), ("shows settle, run ", "")] {
            let (_, step) = text.split_once(&format!("{mark}google drain")).unwrap();
            let step = step.split(',').next().unwrap();
            let step = format!("atask --workspace . google drain{step}");
            let bin = Path::new(env!("CARGO_BIN_EXE_atask")).parent().unwrap();
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            let out = Command::new("sh")
                .args(["-c", &step])
                .current_dir(root)
                .env("HOME", root)
                .env("PATH", path)
                .env(LIVE_SEND, "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "{step}");
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            if outcome.is_empty() {
                assert_eq!(report["synced"], json!([id]), "{step}: {report}");
            } else {
                assert_eq!(report["records"][0]["outcome"], outcome, "{step}: {report}");
            }
        }
        assert_eq!(stub.calls().len(), 0);
    }

    // A missing list and `@default` name the same list for a transition, in
    // confirmation and in replay. A named list stays distinct from both.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_missing_list_is_the_default_list() {
        let list = |value: Option<&str>| match value {
            Some(v) => format!("googleTaskListId: '{v}'\n"),
            None => String::new(),
        };
        for (recorded, noted) in [
            (None, Some("@default")),
            (Some("@default"), None),
            (None, None),
        ] {
            let stub = Stub::new();
            let (template, id) = pending("task complete", &stub);
            let note = |value| {
                format!(
                    "---\ntitle: Initial\nstatus: done\ngoogleTaskId: {}\n{}---\n",
                    json!(ODD),
                    list(value)
                )
            };
            let prepare = |error: Option<&str>| {
                let (outer, root) = copy(template.path());
                put(&root, ONE, &note(noted));
                let mut record = get(&root, &record_path(&id));
                record["status"] = json!(if error.is_some() {
                    "authBlocked"
                } else {
                    "ready"
                });
                let fields = record.as_object_mut().unwrap();
                fields.remove("googleTaskListId");
                fields.remove("lastError");
                if let Some(v) = recorded {
                    record["googleTaskListId"] = json!(v);
                }
                if let Some(error) = error {
                    record["attempts"] = json!(1);
                    record["lastError"] = json!(error);
                }
                save(&root, &record_path(&id), &record);
                (outer, root)
            };
            let at = format!("{recorded:?}, {noted:?}");
            // One note settles the confirmation, and one replays the call.
            let (_outer, root) = prepare(Some(MARKERS[0]));
            confirm(&root, &id, ODD).unwrap_or_else(|e| panic!("{at}: {e}"));
            assert_eq!(run(&root, VIEW)["records"][0]["outcome"], "settle", "{at}");
            assert_eq!(ok(&root, DRAIN)["synced"], json!([id]), "{at}");
            assert_eq!(stub.calls().len(), 0, "{at}");
            let (_outer, root) = prepare(None);
            assert_eq!(ok(&root, DRAIN)["synced"], json!([id]), "{at}");
            assert_eq!(stub.calls().len(), 1, "{at}");

            // A preparation whose note landed is promoted the same way.
            let (_outer, root) = prepare(None);
            let mut record = get(&root, &record_path(&id));
            record["status"] = json!("prepared");
            save(&root, &record_path(&id), &record);
            assert_eq!(run(&root, VIEW)["records"][0]["outcome"], "send", "{at}");
            assert_eq!(ok(&root, DRAIN)["synced"], json!([id]), "{at}");
            assert_eq!(stub.calls().len(), 2, "{at}");

            // A second note under either spelling is ambiguous. One on a
            // named list is another task.
            for (second, clash) in [
                (None, true),
                (Some("@default"), true),
                (Some("named"), false),
            ] {
                let at = format!("{at}, second {second:?}");
                let (_outer, root) = prepare(Some(MARKERS[0]));
                put(&root, TWO, &note(second));
                let confirmed = confirm(&root, &id, ODD);
                assert_eq!(confirmed.is_err(), clash, "{at}: {confirmed:?}");
                if let Err(error) = confirmed {
                    assert!(error.contains("2 notes carry"), "{at}: {error}");
                }
                // A preparation decides the same way as a ready record.
                for (state, reason) in [("ready", "ambiguous task"), ("prepared", "is linked at")] {
                    let (_outer, root) = prepare(None);
                    let mut record = get(&root, &record_path(&id));
                    record["status"] = json!(state);
                    save(&root, &record_path(&id), &record);
                    put(&root, TWO, &note(second));
                    let before = stub.calls().len();
                    if clash {
                        held(&root, &id, reason);
                    } else {
                        assert_eq!(ok(&root, DRAIN)["synced"], json!([id]), "{at}, {state}");
                    }
                    let sent = stub.calls().len() - before;
                    assert_eq!(sent, usize::from(!clash), "{at}, {state}");
                }
            }
        }
    }

    // One test per operation, so they run side by side.
    macro_rules! tables {
        ($($name:ident: $op:literal,)*) => {
            $(#[test]
            #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
            fn $name() {
                table($op);
            })*
        };
    }
    tables! {
        calendar_insert: "calendar insert",
        calendar_patch: "calendar patch",
        calendar_delete: "calendar delete",
        calendar_unbound: "calendar unbound",
        task_insert: "task insert",
        task_patch: "task patch",
        task_unlinked: "task unlinked",
        task_complete: "task complete",
        task_reopen: "task reopen",
        task_delete: "task delete",
    }

    // `google approve` with the intent the record has now, as people run it.
    fn approve_args(root: &Path, id: &str, options: &[&str]) -> Vec<String> {
        let name = name_of(root, id);
        let intent = name.split_once('=').unwrap().1.to_owned();
        let mut args = vec!["google".to_owned(), "approve".into(), "--intent".into()];
        args.push(intent);
        args.extend(options.iter().map(|o| (*o).to_owned()));
        args.extend(["--".into(), id.to_owned()]);
        args
    }
    fn not_approved(root: &Path, id: &str, options: &[&str], why: &str) {
        let args = approve_args(root, id, options);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        shipped_refused(root, &args, why);
    }
    // Only the approval is written, and with `--new-item` the task ID cleared.
    // Returns the name for the drain, which the view must then send.
    fn approved(root: &Path, id: &str, options: &[&str]) -> String {
        let file = record_path(id);
        let (before, calls) = (snapshot(root), call_count(root));
        let mut record = get(root, &file);
        let args = approve_args(root, id, options);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let report = shipped(root, &args);
        assert_eq!(report["approved"], json!(id));
        let name = report["name"].as_str().unwrap().to_owned();
        assert_eq!(name, name_of(root, id));

        let after = get(root, &file);
        if options.contains(&"--new-item") {
            record["googleTaskId"] = json!("");
        }
        record["sendApproval"] = after["sendApproval"].clone();
        assert_eq!(after, record);
        let approval = after["sendApproval"].as_object().unwrap();
        assert_eq!(approval["intent"], name.split_once('=').unwrap().1);
        let stated = options.contains(&"--not-applied");
        assert_eq!(approval.get("notApplied"), stated.then_some(&json!(true)));
        let mut others = snapshot(root);
        others.insert(root.join(&file), before[&root.join(&file)].clone());
        assert_eq!(others, before);
        assert_eq!(call_count(root), calls);

        let view = shipped(root, &[VIEW, &["--", &name]].concat());
        assert_eq!(view["records"][0]["outcome"], "send", "{view}");
        name
    }
    // One call, and none for the same command after it.
    fn sends_once(root: &Path, id: &str, name: &str) {
        let calls = call_count(root);
        let drain = [DRAIN, &["--", name]].concat();
        let report = shipped(root, &drain);
        assert_eq!(report["synced"], json!([id]), "{report}");
        assert_eq!(call_count(root), calls + 1);
        let record = get(root, &record_path(id));
        assert_eq!(record["status"], "synced");
        assert!(record["sendApproval"].is_null(), "{record}");
        // An insert has another name once its item is known, which stops the drain.
        if name_of(root, id) == name {
            let nothing = json!({"synced":[],"discarded":[],"failed":[],"held":{}});
            assert_eq!(shipped(root, &drain), nothing);
        } else {
            shipped_refused(root, &drain, "changed since its name was shown");
        }
        assert_eq!(call_count(root), calls + 1);
    }
    // Held in the view and the drain, for the same reason, without a change.
    fn stays(root: &Path, id: &str, why: &str) {
        let (before, calls) = (snapshot(root), call_count(root));
        let name = name_of(root, id);
        let view = shipped(root, &[VIEW, &["--", &name]].concat());
        assert_eq!(call_count(root), calls, "the view called the provider");
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(call_count(root), calls, "{report}");
        assert_eq!(view["records"].as_array().unwrap().len(), 1, "{view}");
        let row = &view["records"][0];
        assert_eq!(row["id"], id);
        let saved = root.join(RECEIPTS).exists().then(|| get(root, RECEIPTS));
        let receipt = saved.is_some_and(|s| s["receipts"].get(id).is_some());
        assert_eq!(row["receipt"], receipt, "{row}");
        assert_eq!(row["outcome"], "hold", "{row}");
        assert_eq!(row["reason"], report["held"][id], "{report}");
        assert!(row["reason"].as_str().unwrap().contains(why), "{row}");
        assert_eq!(snapshot(root), before);
    }
    const RECOVER: &str = "\"Recovering an uncertain live call\" in docs/live-run.md";
    // `google approve` takes no delete of an event.
    const KINDS: [&str; 5] = [
        "task insert",
        "task patch",
        "task complete",
        "task reopen",
        "task delete",
    ];

    #[test]
    fn an_approval_sends_each_kind_of_record_once() {
        for op in KINDS {
            // Never sent, refused by Google, and with an unknown outcome.
            for earlier in ["", "rate", "server"] {
                let stub = Stub::new();
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                stays(root, &id, APPROVE);
                if !earlier.is_empty() {
                    let name = approved(root, &id, &[]);
                    stub.mode(earlier);
                    let calls = call_count(root);
                    let report = shipped(root, &[DRAIN, &["--", &name]].concat());
                    assert_eq!(report["synced"], json!([]), "{op}: {report}");
                    assert_eq!(call_count(root), calls + 1);
                    stub.mode("ok");
                    let unknown = earlier == "server";
                    stays(root, &id, if unknown { RECOVER } else { APPROVE });
                }
                let mut options: &[&str] = &[];
                if earlier == "server" {
                    // What became of the earlier call comes first.
                    not_approved(root, &id, options, "was not approved");
                    options = &["--not-applied"];
                }
                let name = approved(root, &id, options);
                sends_once(root, &id, &name);
                if op.ends_with("insert") {
                    let done = get(root, &record_path(&id));
                    let note = fs::read_to_string(root.join(ONE)).unwrap();
                    assert!(note.contains(&id_of_event(&done)), "{op}: {note}");
                }
            }
        }
    }

    #[test]
    fn an_approval_is_refused_for_what_a_drain_would_not_send() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let file = record_path(&id);
        let record = get(root, &file);
        let with = |edit: &dyn Fn(&mut Value)| {
            let mut changed = record.clone();
            edit(&mut changed);
            save(root, &file, &changed);
        };
        for wrong in ["0".repeat(64), String::new()] {
            let args = ["google", "approve", "--intent", &wrong, "--", &id];
            shipped_refused(root, &args, "changed since its intent was shown");
        }
        let args = ["google", "approve", "--intent", "x", "--", "nobody"];
        shipped_refused(root, &args, "unknown outbox id");
        with(&|r| *r = web(r.clone()));
        not_approved(root, &id, &["--not-applied"], LEAVE);
        with(&|r| r["status"] = json!("synced"));
        not_approved(root, &id, &[], "already synced");

        // --new-item is for a saved task that no note carries.
        with(&|_| ());
        not_approved(root, &id, &["--new-item"], "a note still carries");
        // Without the option the last one is refused too: a call may have run.
        const NONE: &str =
            "is none. Nothing was changed. google drain --dry-run shows its next step";
        with(&|r| r["op"] = json!("complete"));
        not_approved(root, &id, &["--new-item"], NONE);
        with(&|r| r["googleTaskId"] = json!(""));
        not_approved(root, &id, &["--new-item"], NONE);
        with(&|r| {
            r["googleTaskId"] = json!("");
            r["status"] = json!("syncing");
        });
        not_approved(root, &id, &["--new-item"], NONE);
        not_approved(root, &id, &[], "Recovering an uncertain live call");

        // A receipt settles the record, so there is nothing left to send.
        with(&|_| ());
        save(
            root,
            RECEIPTS,
            &json!({"schema":"atask.gws-receipts.v1","receipts":{(id.as_str()):{"intent":intent(root),"result":ODD}}}),
        );
        not_approved(root, &id, &[], "already has a receipt");

        // A change that never landed in its note is dropped, never sent.
        let stub = Stub::new();
        let (tmp, id) = pending("task complete", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("prepared");
        save(root, &record_path(&id), &record);
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        put(root, ONE, &note.replace("status: done", "status: active"));
        not_approved(root, &id, &[], "never landed in the note");

        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        ok(root, PUBLISH);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        not_approved(root, &id, &[], "applies only to provider gws");
    }

    // The saved task is gone for good. Its note loses the ID first, then the
    // approval turns the record into a new task.
    #[test]
    fn a_saved_task_that_is_gone_is_sent_as_a_new_one() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        stub.mode("gone");
        shipped(root, &[DRAIN, &["--", &name]].concat());
        stub.mode("ok");
        not_approved(root, &id, &["--new-item"], "a note still carries");
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        let claimed = note.replacen("---\n", "---\ntaskId: t1\n", 1);
        put(root, ONE, &claimed);
        let claim = json!({"taskId":"t1","taskPath":ONE,"lifecycle":"active"});
        const CLAIM: &str = ".maru/task-execution/t1.json";
        save(root, CLAIM, &claim);
        not_approved(root, &id, &["--new-item"], "execution claim");
        fs::remove_file(root.join(CLAIM)).unwrap();
        // The record's own note holds it also when that names another list. The
        // same ID on another note and list is another task.
        let elsewhere = format!(
            "---\ntitle: Initial\nstatus: active\ngoogleTaskId: {}\ngoogleTaskListId: other\n---\n",
            json!(id_of_event(&get(root, &record_path(&id))))
        );
        put(root, ONE, &elsewhere);
        not_approved(root, &id, &["--not-applied", "--new-item"], "not approved");
        put(root, TWO, &elsewhere);
        put(root, ONE, "---\ntitle: Initial\nstatus: active\n---\n");
        // Another note with the ID is named, so a claim on it comes first.
        let other = "tasks/2026/2026-07/a-first.md";
        let linked = elsewhere.replace("googleTaskListId: other", "googleTaskListId: resolved");
        put(root, other, &linked);
        not_approved(root, &id, &["--not-applied", "--new-item"], other);
        put(
            root,
            other,
            &linked.replacen("---\n", "---\ntaskId: t1\n", 1),
        );
        let claim = json!({"taskId":"t1","taskPath":other,"lifecycle":"active"});
        save(root, CLAIM, &claim);
        not_approved(
            root,
            &id,
            &["--not-applied", "--new-item"],
            "execution claim",
        );
        fs::remove_file(root.join(CLAIM)).unwrap();
        fs::remove_file(root.join(other)).unwrap();
        let sent = approved(root, &id, &["--not-applied", "--new-item"]);
        assert_ne!(sent, name);
        sends_once(root, &id, &sent);
        assert!(stub.calls().last().unwrap().contains(" insert "));
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        assert!(note.contains(&id_of_event(&get(root, &record_path(&id)))));
    }

    // What `google approve` would refuse is the step to name first.
    #[test]
    fn an_approval_is_offered_only_after_the_receipts_before_it() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TASK,(TWO):TASK}}), &stub);
        let root = tmp.path();
        for (id, path) in [("x-call", ONE), ("y-receipt", TWO)] {
            save(root, &record_path(id), &insert_record(false, id, path));
        }
        let y = name_of(root, "y-receipt");
        let intent = y.split_once('=').unwrap().1;
        save(
            root,
            RECEIPTS,
            &json!({"schema":"atask.gws-receipts.v1","receipts":{"y-receipt":{"intent":intent,"result":"task-y"}}}),
        );
        let settle = format!("google drain --settle-only -- {y}");
        let x = name_of(root, "x-call");
        // Named with the receipt, the insert comes after its settlement, which
        // only the drain saves.
        for (names, says) in [(vec![&x], ""), (vec![&x, &y], NO_APPROVAL)] {
            let names: Vec<_> = names.into_iter().map(String::as_str).collect();
            let view = shipped(root, &[VIEW, &["--"], &names].concat());
            let reason = held_reason(&view, "x-call").unwrap();
            assert!(reason.contains(says), "{reason}");
            assert!(reason.contains(&settle), "{reason}");
            assert!(!reason.contains(APPROVE), "{reason}");
        }
        not_approved(root, "x-call", &[], &settle);

        shipped(root, &["google", "drain", "--settle-only", "--", &y]);
        stays(root, "x-call", APPROVE);
        let name = approved(root, "x-call", &[]);
        sends_once(root, "x-call", &name);
    }

    // The view takes an approved call as made. `google approve` runs before it.
    #[test]
    fn an_approval_is_offered_beside_an_approved_call() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TASK,(TWO):TASK}}), &stub);
        let root = tmp.path();
        for (id, path) in [("x-call", ONE), ("y-call", TWO)] {
            save(root, &record_path(id), &insert_record(false, id, path));
        }
        let x = approved(root, "x-call", &[]);
        let view = shipped(root, VIEW);
        assert_eq!(view["records"][0]["id"], "x-call", "{view}");
        assert_eq!(view["records"][0]["outcome"], "send", "{view}");
        let reason = held_reason(&view, "y-call").unwrap();
        assert!(reason.contains(&needs_approval("y-call")), "{reason}");
        let named = shipped(root, &[VIEW, &["--", &name_of(root, "y-call")]].concat());
        assert_eq!(held_reason(&named, "y-call").unwrap(), reason);

        let y = approved(root, "y-call", &[]);
        sends_once(root, "x-call", &x);
        sends_once(root, "y-call", &y);
    }

    // An update gives its ID to a note without one, so it needs the same list.
    #[test]
    fn an_update_of_an_unlinked_note_needs_the_list_of_its_task() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let named = |list: &str| {
            format!("---\ngoogleTaskListId: {list}\ntitle: Initial\nstatus: active\n---\n")
        };
        put(root, ONE, &named("resolved"));
        let name = approved(root, &id, &[]);
        put(root, ONE, &named("elsewhere"));
        stays(root, &id, "names task list \"elsewhere\"");
        not_approved(root, &id, &[], "names task list \"elsewhere\"");
        put(root, ONE, &named("resolved"));
        sends_once(root, &id, &name);
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        assert!(note.contains(&id_of_event(&get(root, &record_path(&id)))));
    }

    // The task may have moved with its note. The call would still go to the
    // record's list, so a note that has the ID needs the same list as well.
    #[test]
    fn an_update_of_a_linked_note_needs_the_list_of_its_task() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let task = id_of_event(&get(root, &record_path(&id)));
        let named = |list: &str| {
            format!(
                "---\ngoogleTaskId: {task}\ngoogleTaskListId: {list}\ntitle: Initial\nstatus: active\n---\n"
            )
        };
        put(root, ONE, &named("resolved"));
        let name = approved(root, &id, &[]);
        put(root, ONE, &named("elsewhere"));
        stays(root, &id, "names task list \"elsewhere\"");
        not_approved(root, &id, &[], "names task list \"elsewhere\"");
        // Without a list the note has its task on the default one.
        put(
            root,
            ONE,
            &named("resolved").replace("googleTaskListId: resolved\n", ""),
        );
        stays(root, &id, "names no task list, which means \"@default\"");
        not_approved(root, &id, &[], "names no task list");
        put(root, ONE, &named("resolved"));
        sends_once(root, &id, &name);
    }

    // A record of the default list may name it or leave it out, as its note may.
    #[test]
    fn a_missing_list_is_the_default_one() {
        for list in [None, Some("@default")] {
            let stub = Stub::new();
            let (tmp, id) = pending("task patch", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            let task = id_of_event(&record);
            record.as_object_mut().unwrap().remove("googleTaskListId");
            if let Some(list) = list {
                record["googleTaskListId"] = json!(list);
            }
            save(root, &record_path(&id), &record);
            let note = format!("---\ngoogleTaskId: {task}\ntitle: Initial\nstatus: active\n---\n");
            put(root, ONE, &note);
            let name = approved(root, &id, &[]);
            sends_once(root, &id, &name);
        }
    }

    // A receipt does not say which calendar its call went to. Only the ID that the
    // record holds does, as long as it is the one of the default calendar.
    #[test]
    fn a_receipt_waits_while_its_record_names_its_calendar_by_a_key() {
        const SETTINGS: &str = "workspace.config.yaml";
        let stub = Stub::new();
        for op in ["calendar insert", "calendar patch", "calendar delete"] {
            for by_settings in [true, false] {
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                let before = fs::read_to_string(root.join(SETTINGS)).unwrap();
                if by_settings {
                    put(root, SETTINGS, &renamed(&before));
                } else {
                    let mut record = get(root, &record_path(&id));
                    record["calendarId"] = json!("team");
                    save(root, &record_path(&id), &record);
                }
                let event = if op.ends_with("insert") { FOUND } else { ODD };
                leave_receipt(root, &id, event);
                let (calls, ledger) = (call_count(root), root.join(LEDGER));
                let ledger = || fs::read(&ledger).ok();
                let saved = ledger();
                // The view, the drain and the preview say the same.
                held(root, &id, KEYED);
                let settle = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
                assert!(settle["held"][&id].as_str().unwrap().contains(KEYED));
                assert_eq!(ledger(), saved, "{op}");
                end_refused(root, &id, true, "receipt");

                let (_outer, claimed) = copy(root);
                let note = fs::read_to_string(claimed.join(ONE)).unwrap();
                let note = note.replacen("---\n", "---\ntaskId: t1\n", 1);
                put(&claimed, ONE, &note);
                let claim = json!({"taskId":"t1","taskPath":ONE,"lifecycle":"active"});
                save(&claimed, ".maru/task-execution/t1.json", &claim);
                held(&claimed, &id, "execution claim");

                put(root, SETTINGS, &before);
                if by_settings {
                    let settle = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
                    assert_eq!(settle["synced"], json!([id]), "{op}");
                } else {
                    held(root, &id, KEYED);
                }
                assert_eq!(call_count(root), calls);
            }
        }
    }

    // The way out that the refusal and the guide name.
    #[test]
    fn a_change_is_confirmed_after_its_settings_are_restored() {
        const SETTINGS: &str = "workspace.config.yaml";
        let stub = Stub::new();
        for op in ["calendar insert", "calendar patch", "calendar delete"] {
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("authBlocked");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            save(root, &record_path(&id), &record);
            let before = fs::read_to_string(root.join(SETTINGS)).unwrap();
            let remote = if op.ends_with("insert") { FOUND } else { ODD };
            put(root, SETTINGS, &renamed(&before));
            unconfirmed(root, &id, remote, KEYED);
            put(root, SETTINGS, &before);
            settles(root, &id, remote).unwrap();
        }
    }

    #[test]
    fn a_receipt_of_another_note_settles_beside_one_that_names_a_key() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        for (id, note, calendar) in [("a", ONE, "team"), ("b", TWO, DEFAULT)] {
            let mut record = insert_record(true, id, note);
            record["calendarId"] = json!(calendar);
            save(root, &record_path(id), &record);
            leave_receipt(root, id, &format!("evt-{id}"));
        }
        let report = ok(root, DRAIN);
        assert_eq!(report["synced"], json!(["b"]), "{report}");
        assert!(report["held"]["a"].as_str().unwrap().contains(KEYED));
        assert_eq!(call_count(root), 0);
    }

    // Google knows no key of the settings, and `primary` is another calendar
    // there. A call would go to the configured ID, so none is made.
    #[test]
    fn a_calendar_named_by_its_key_gets_no_call() {
        for key in ["team", "primary"] {
            for op in ["calendar insert", "calendar patch"] {
                let stub = Stub::new();
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
                let config = config
                    .replace(
                        "default_calendar: team",
                        &format!("default_calendar: {key}"),
                    )
                    .replace("        primary:", "        personal:")
                    .replace("        team:", &format!("        {key}:"));
                assert!(config.contains(&format!("        {key}:")), "{config}");
                put(root, "workspace.config.yaml", &config);
                let mut record = get(root, &record_path(&id));
                record["calendarId"] = json!(key);
                save(root, &record_path(&id), &record);
                let calls = call_count(root);
                stays(root, &id, UNSENT);
                let why = if op == "calendar insert" {
                    PLANNED
                } else {
                    "the ledger has its event"
                };
                not_approved(root, &id, &[], why);
                // Also one that has an approval, such as that of its plan.
                put_approval(root, &id);
                stays(root, &id, UNSENT);
                let preview = shipped(root, PREVIEW);
                assert_eq!(preview["held"][&id], pointer(&id), "{op}: {preview}");
                record["status"] = json!("syncing");
                record["attempts"] = json!(1);
                save(root, &record_path(&id), &record);
                let remote = if op == "calendar insert" { FOUND } else { ODD };
                unconfirmed(root, &id, remote, KEYED);
                assert_eq!(call_count(root), calls);
                ends(root, &id, true);
            }
        }
    }

    // A call can change what the records before and after it need. So the report
    // only points to the view, whose offer the next command accepts.
    #[test]
    fn a_drain_that_made_a_call_only_points_to_the_view() {
        for op in ["task insert"] {
            for mode in ["ok", "rate", "server"] {
                // The drain comes to the second one before the call or after it.
                for (second, again) in [
                    ("--a-second", false),
                    ("--a-second", true),
                    ("zz-second", true),
                ] {
                    let at = format!("{op}, {mode}, {second}, {again}");
                    let stub = Stub::new();
                    let (tmp, first) = pending(op, &stub);
                    assert_eq!(second < first.as_str(), second == "--a-second");
                    let root = tmp.path();
                    if again {
                        let mut record = get(root, &record_path(&first));
                        record["status"] = json!("syncing");
                        record["attempts"] = json!(1);
                        record["lastError"] = json!("provider_outcome_unknown: test");
                        save(root, &record_path(&first), &record);
                    }
                    let stated: &[&str] = if again { &["--not-applied"] } else { &[] };
                    let name = approved(root, &first, stated);
                    put(root, TWO, &fs::read_to_string(root.join(ONE)).unwrap());
                    let waiting = insert_record(false, second, TWO);
                    save(root, &record_path(second), &waiting);
                    stub.mode(mode);
                    let other = name_of(root, second);
                    let report = shipped(root, &[DRAIN, &["--", &name, &other]].concat());
                    assert_eq!(call_count(root), 1, "{at}: {report}");
                    let points = |id: &str, called| {
                        assert!(
                            points_to_view(&report["held"][id], &json!(id), called),
                            "{at}: {report}"
                        );
                    };
                    points(second, false);
                    stub.mode("ok");
                    if mode == "server" {
                        points(&first, true);
                        stays(root, &first, RECOVER);
                        stays(root, second, RECOVER);
                        not_approved(root, second, &[], "was not approved");
                    } else {
                        let list = if mode == "ok" { "synced" } else { "failed" };
                        assert_eq!(report[list], json!([first]), "{at}: {report}");
                        stays(root, second, APPROVE);
                        let name = approved(root, second, &[]);
                        sends_once(root, second, &name);
                    }
                }
            }
        }
    }

    // A client that never started made no call, so the other record keeps the
    // step that its view shows.
    #[test]
    fn a_client_that_did_not_start_leaves_the_other_steps() {
        for op in ["task insert"] {
            for second in ["--a-second", "zz-second"] {
                let stub = Stub::new();
                let (tmp, first) = pending(op, &stub);
                let root = tmp.path();
                let name = approved(root, &first, &[]);
                put(root, TWO, &fs::read_to_string(root.join(ONE)).unwrap());
                let waiting = insert_record(false, second, TWO);
                save(root, &record_path(second), &waiting);
                let other = name_of(root, second);
                let allow = |mode| {
                    let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
                    fs::set_permissions(stub.bin(), mode).unwrap();
                };
                allow(0o644);
                let report = shipped(root, &[DRAIN, &["--", &name, &other]].concat());
                allow(0o755);
                assert_eq!(call_count(root), 0, "{report}");
                assert_eq!(report["failed"], json!([first]), "{report}");
                let why = report["held"][second].as_str().unwrap();
                assert!(why.contains(APPROVE), "{op}, {second}: {why}");
                stays(root, second, why);
                // The approval is used up all the same.
                stays(root, &first, APPROVE);
            }
        }
    }

    // What stopped the settlement can name a repair. That is for the view.
    #[test]
    fn a_result_that_cannot_settle_names_no_repair() {
        let op = "task insert";
        let stub = Stub::new();
        let (tmp, id) = pending(op, &stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        let open = note.rsplit_once("\n---").unwrap().0;
        put(root, "open.md", open);
        let script = fs::read_to_string(stub.bin()).unwrap();
        let copies = format!(
            "cp '{}' '{}'\ncase \"$mode\" in",
            root.join("open.md").display(),
            root.join(ONE).display()
        );
        fs::write(stub.bin(), script.replacen("case \"$mode\" in", &copies, 1)).unwrap();
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(call_count(root), 1, "{op}: {report}");
        assert!(
            points_to_view(&report["held"][&id], &json!(id), true),
            "{op}: {report}"
        );
        let why = report["held"][&id].as_str().unwrap();
        let known = "receipt saved but local settlement failed. This drain ";
        assert!(why.starts_with(known), "{op}: {why}");
        put(root, ONE, &note);
        let settled = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(settled["synced"], json!([id]), "{op}: {settled}");
        assert_eq!(call_count(root), 1, "{op}: {settled}");
    }

    // Also where the later call is the delete of the same event, and where the
    // record that was called is held itself.
    #[test]
    fn a_later_call_leaves_no_step_for_an_earlier_record() {
        let stub = Stub::new();
        let (tmp, later) = pending("task insert", &stub);
        let root = tmp.path();
        // The insert links its note to the task that waits to be deleted.
        let first = "--a-first";
        assert!(first < later.as_str());
        let mut delete = super::task_delete(first, "task-1");
        delete["googleTaskListId"] = json!("resolved");
        save(root, &record_path(first), &delete);
        fs::write(stub.dir.path().join("say"), r#"{"id":"task-1"}"#).unwrap();
        stub.mode("say");
        let names = [name_of(root, first), approved(root, &later, &[])];
        let drain = [DRAIN, &["--", &names[0], &names[1]]].concat();
        let report = shipped(root, &drain);
        assert_eq!(report["synced"], json!([later]), "{report}");
        let held = &report["held"][first];
        assert!(points_to_view(held, &json!(first), false), "{report}");
        let view = shipped(root, &[VIEW, &["--", &names[0]]].concat());
        assert!(!view.to_string().contains("google approve"), "{view}");
        not_approved(root, first, &[], "was not approved");

        let stub = Stub::new();
        let (tmp, first) = pending("task insert", &stub);
        let root = tmp.path();
        save(
            root,
            &record_path("zz-later"),
            &super::task_delete("zz-later", "task-z"),
        );
        let names = [approved(root, &first, &[]), approved(root, "zz-later", &[])];
        stub.mode("server");
        let report = shipped(root, &[DRAIN, &["--", &names[0], &names[1]]].concat());
        assert_eq!(call_count(root), 2, "{report}");
        for id in [first.as_str(), "zz-later"] {
            let held = &report["held"][id];
            assert!(points_to_view(held, &json!(id), true), "{report}");
        }
    }

    // The approval of an insert is used up although its client never started, so
    // the insert that waits for it is not told that it is approved.
    #[test]
    fn an_approval_used_up_without_a_call_is_not_called_approved() {
        for op in ["task insert"] {
            for second in ["--a-second", "zz-second"] {
                let stub = Stub::new();
                let (tmp, first) = pending(op, &stub);
                let root = tmp.path();
                let mut record = get(root, &record_path(&first));
                record["status"] = json!("syncing");
                record["attempts"] = json!(1);
                record["lastError"] = json!(MARKERS[0]);
                save(root, &record_path(&first), &record);
                let name = approved(root, &first, &["--not-applied"]);
                put(root, TWO, &fs::read_to_string(root.join(ONE)).unwrap());
                let waiting = insert_record(false, second, TWO);
                save(root, &record_path(second), &waiting);
                let waits = held_reason(&shipped(root, VIEW), second).unwrap();
                assert!(waits.contains("is approved"), "{waits}");
                let other = name_of(root, second);
                let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
                fs::set_permissions(stub.bin(), mode).unwrap();
                let report = shipped(root, &[DRAIN, &["--", &name, &other]].concat());
                assert_eq!(call_count(root), 0, "{report}");
                let why = report["held"][second].as_str().unwrap();
                assert!(!why.contains("is approved"), "{op}, {second}: {why}");
                assert!(why.contains("google drain --dry-run"), "{why}");
                let view = held_reason(&shipped(root, VIEW), second).unwrap();
                assert!(!view.contains("is approved"), "{view}");
            }
        }
    }

    const NOTE_A: &str = "tasks/active/a.md";

    // A queued delete of `event`, which the ledger gives to NOTE_A.
    fn queue_delete(root: &Path, id: &str, event: &str) {
        let calendar = &parse(TRACKED)["ledger"]["events"]["evt-a"]["calendarId"];
        let record = json!({"id":id,"op":"calendarDelete","taskPath":NOTE_A,
            "googleTaskId":event,"calendarId":calendar,"status":"ready","attempts":0});
        save(root, &record_path(id), &record);
    }

    fn save_receipts(root: &Path, all: &[(&str, &str)]) {
        let mut receipts = json!({"schema":"atask.gws-receipts.v1","receipts":{}});
        for (id, result) in all {
            let name = name_of(root, id);
            let intent = name.split_once('=').unwrap().1;
            receipts["receipts"][id] = json!({"intent":intent,"result":result});
        }
        save(root, RECEIPTS, &receipts);
    }

    // The same with the real client, where that hold says to leave the record.
    #[test]
    fn a_change_behind_a_prepared_receipt_is_sent_to_its_hold() {
        let stub = Stub::new();
        let note = "---\ntitle: Initial\nstatus: active\ngoogleTaskId: t1\ngoogleTaskListId: resolved\n---\n";
        let tmp = live(&json!({"notes":{(ONE):note}}), &stub);
        let root = tmp.path();
        let mut second = task_upsert("t1");
        second["id"] = json!("b");
        second["taskPath"] = json!(ONE);
        second["attempts"] = json!(0);
        save(root, &record_path("b"), &second);
        let mut first = insert_record(false, "a", ONE);
        first["status"] = json!("prepared");
        save(root, &record_path("a"), &first);
        save_receipts(root, &[("a", "made-1")]);
        const WHY: &str = "No command settles or ends";
        const OWN: &str = "Leave the record as it is: no command settles or ends";
        let view = shipped(root, VIEW);
        sent_to_its_hold(&held_reason(&view, "b").unwrap(), "a");
        assert!(held_reason(&view, "a").unwrap().contains(OWN), "{view}");
        not_approved(root, "b", &[], WHY);

        // Restored values would not get it settled either, so no record that
        // waits for it is told to restore them, whatever its note or kind.
        let mut other = insert_record(false, "c", TWO);
        other["attempts"] = json!(0);
        save(root, &record_path("c"), &other);
        put(root, TWO, TIMED);
        let mut event = insert_record(true, "d", TWO);
        event["attempts"] = json!(0);
        save(root, &record_path("d"), &event);
        first["payload"]["title"] = json!("Edited since");
        save(root, &record_path("a"), &first);
        let view = viewed_drain(root, &[]);
        // A calendar change is held as one without an approval before that.
        let why = held_reason(&view, "d").unwrap();
        assert!(why.contains(UNSENT), "{why}");
        for id in ["b", "c"] {
            let why = held_reason(&view, id).unwrap();
            assert!(why.contains("no longer matches"), "{id}: {why}");
            sent_to_its_hold(&why, "a");
            not_approved(root, id, &[], WHY);
        }
        assert!(held_reason(&view, "a").unwrap().contains(OWN), "{view}");
        let plan = shipped(root, PREVIEW).to_string();
        assert!(plan.contains("google drain --dry-run"), "{plan}");
        assert!(!plan.contains("estore"), "{plan}");
        assert!(stub.calls().is_empty());
    }

    // A saved ID or list that cannot be one of Google names no task, so its
    // change is not approved or sent. The receipt of a call still settles it.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_change_with_an_impossible_saved_id_is_never_sent() {
        const WHY: &str = "cannot be a Google ID, so no remote ID can confirm it and no drain";
        for op in ["task patch", "task complete", "task reopen", "task delete"] {
            for key in ["googleTaskId", "googleTaskListId"] {
                for wrong in ["\"evt\"", "'evt'", " evt", "e\nvt", "--"] {
                    let at = format!("{op}, {key} {wrong:?}");
                    // An older check refuses a padded list.
                    let why = if key == "googleTaskListId" && wrong.trim() != wrong {
                        "invalid ready task list"
                    } else {
                        WHY
                    };
                    let stub = Stub::new();
                    let (tmp, id) = pending(op, &stub);
                    let root = tmp.path();
                    let mut record = get(root, &record_path(&id));
                    // The note agrees, so nothing else holds the record.
                    let note = fs::read_to_string(root.join(ONE)).unwrap();
                    let old = record[key].as_str().unwrap().to_owned();
                    let old = if key == "googleTaskId" {
                        json!(old).to_string()
                    } else {
                        old
                    };
                    let (from, to) = (
                        format!("{key}: {old}\n"),
                        format!("{key}: {}\n", json!(wrong)),
                    );
                    assert_eq!(note.contains(&from), op != "task delete", "{at}: {note}");
                    put(root, ONE, &note.replace(&from, &to));
                    record[key] = json!(wrong);
                    save(root, &record_path(&id), &record);
                    not_approved(root, &id, &[], why);
                    stays(root, &id, why);
                    // Nor does an approval that someone wrote into the file.
                    let list = (op != "task delete").then(|| record["googleTaskListId"].clone());
                    let intent = name_of(root, &id).split_once('=').unwrap().1.to_owned();
                    let mut approved = record.clone();
                    approved["sendApproval"] = json!({"intent":intent,"noteList":list,
                        "approvedAt":chrono::Utc::now().to_rfc3339()});
                    save(root, &record_path(&id), &approved);
                    let view = viewed_drain(root, &[&name_of(root, &id)]);
                    let held = held_reason(&view, &id).unwrap_or_else(|| panic!("{at}: {view}"));
                    assert!(held.contains(why), "{at}: {held}");
                    assert!(stub.calls().is_empty(), "{at}");
                }
            }
            // The default list is no ID, but a valid name.
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["googleTaskListId"] = json!("@default");
            save(root, &record_path(&id), &record);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            put(root, ONE, &note.replace(": resolved\n", ": \"@default\"\n"));
            approved(root, &id, &[]);

            // The call was made, so the receipt counts.
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            put(
                root,
                ONE,
                &note.replace(&json!(ODD).to_string(), "\"'evt'\""),
            );
            record["googleTaskId"] = json!("'evt'");
            save(root, &record_path(&id), &record);
            leave_receipt(root, &id, "'evt'");
            let name = name_of(root, &id);
            let settled = shipped(root, &[SETTLE_ONLY, &["--", &name]].concat());
            assert_eq!(settled["synced"], json!([id]), "{op}: {settled}");
            assert!(stub.calls().is_empty(), "{op}");
        }
    }

    // The same ID on another list is another task, so a note that links it does
    // not show that this change has landed.
    #[test]
    fn a_link_to_another_list_finishes_no_change() {
        let stub = Stub::new();
        let two = "---\ngoogleTaskId: t1\ngoogleTaskListId: other\n---\n";
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):two}}), &stub);
        let root = tmp.path();
        let mut first = task_upsert("t1");
        first["id"] = json!("a");
        first["taskPath"] = json!(ONE);
        first["status"] = json!("syncing");
        first["attempts"] = json!(1);
        save(root, &record_path("a"), &first);
        save(root, &record_path("b"), &insert_record(false, "b", ONE));
        not_approved(root, "b", &[], "");
        // No list is the default one, and a blank one is no name.
        for list in [
            "",
            "googleTaskListId: \"\"\n",
            "googleTaskListId: \"@default\"\n",
        ] {
            put(root, TWO, &two.replace("googleTaskListId: other\n", list));
            not_approved(root, "b", &[], "insert a");
        }
        // On the list of the change it is the same task.
        put(root, TWO, &two.replace("other", "resolved"));
        approved(root, "b", &[]);
        // A change without a list is for the default one.
        first["googleTaskListId"] = Value::Null;
        save(root, &record_path("a"), &first);
        not_approved(root, "b", &[], "insert a");
        put(root, TWO, &two.replace("googleTaskListId: other\n", ""));
        approved(root, "b", &[]);
    }

    // A list or calendar that is no text must not pass for a missing one, so no
    // command judges any record until it is repaired.
    #[test]
    fn a_list_or_calendar_that_is_no_text_stops_every_command() {
        let stub = Stub::new();
        let linked = "---\ngoogleTaskId: t1\n---\n";
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):linked}}), &stub);
        let root = tmp.path();
        let mut task = task_upsert("t1");
        task["id"] = json!("a");
        task["taskPath"] = json!(ONE);
        task["status"] = json!("syncing");
        task["attempts"] = json!(1);
        save(root, &record_path("b"), &insert_record(false, "b", ONE));
        let approve = approve_args(root, "b", &[]);
        let approve: Vec<_> = approve.iter().map(String::as_str).collect();
        let event = insert_record(true, "a", ONE);
        for (saved, key) in [(task, "googleTaskListId"), (event, "calendarId")] {
            for wrong in [
                json!(5),
                json!(true),
                json!(["@default"]),
                json!({"id":"L"}),
            ] {
                let mut record = saved.clone();
                record[key] = wrong;
                for done in [false, true] {
                    if done {
                        record["status"] = json!("synced");
                    }
                    save(root, &record_path("a"), &record);
                    let why = format!("invalid {key} in outbox record a.");
                    for args in [&approve[..], STATUS, VIEW, PREVIEW] {
                        shipped_refused(root, args, &why);
                    }
                    let name = format!("b={}", approve[3]);
                    shipped_refused(root, &[DRAIN, &["--", &name]].concat(), &why);
                }
            }
            // None at all is no damage.
            let mut record = saved;
            for missing in [true, false] {
                if missing {
                    record.as_object_mut().unwrap().remove(key);
                } else {
                    record[key] = Value::Null;
                }
                save(root, &record_path("a"), &record);
                shipped(root, STATUS);
            }
        }
        assert!(stub.calls().is_empty());
    }

    // An approved insert waits for each saved ID that no note links, whatever
    // the order of the records, and so does a drain that names both.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_approved_insert_waits_for_every_unlinked_saved_id() {
        for (insert, others) in [("a", ["b", "c"]), ("b", ["a", "c"]), ("c", ["a", "b"])] {
            let stub = Stub::new();
            let three = "tasks/active/three.md";
            let notes = json!({"notes":{(ONE):TASK,(TWO):TASK,(three):TASK}});
            let tmp = live(&notes, &stub);
            let root = tmp.path();
            let mut new = insert_record(false, insert, ONE);
            new["status"] = json!("syncing");
            new["attempts"] = json!(1);
            new["lastError"] = json!(MARKERS[0]);
            save(root, &record_path(insert), &new);
            let name = approved(root, insert, &["--not-applied"]);
            for (id, path) in others.iter().zip([TWO, three]) {
                let mut saved = insert_record(false, id, path);
                saved["googleTaskId"] = json!(format!("task-{id}"));
                save(root, &record_path(id), &saved);
            }
            for left in [&others[..], &others[1..]] {
                for id in left {
                    approved(root, id, &[]);
                }
                let report = viewed_drain(root, &[&name]);
                let why = held_reason(&report, insert);
                let why = why.unwrap_or_default();
                assert!(why.contains(&format!("insert {}", left[0])), "{report}");
                assert_eq!(report["synced"], json!([]), "{report}");
                ends(root, left[0], true);
            }
            sends_once(root, insert, &name);
        }
    }

    // Two inserts that a person found not applied do not wait for each other
    // forever: the first one goes, and then the other.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn of_two_approved_inserts_the_first_one_goes() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TASK,(TWO):TASK}}), &stub);
        let root = tmp.path();
        let mut names = Vec::new();
        for (id, path) in [("a", ONE), ("b", TWO)] {
            let mut record = insert_record(false, id, path);
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            save(root, &record_path(id), &record);
            names.push(approved(root, id, &["--not-applied"]));
            fs::rename(root.join(record_path(id)), root.join(id)).unwrap();
        }
        for id in ["a", "b"] {
            fs::rename(root.join(id), root.join(record_path(id))).unwrap();
        }
        let report = viewed_drain(root, &[&names[1]]);
        let why = held_reason(&report, "b").unwrap_or_default();
        assert!(why.contains("insert a"), "{report}");
        sends_once(root, "a", &names[0]);
        sends_once(root, "b", &names[1]);
    }

    // Google refused these calls, so nothing was applied. Neither insert waits
    // for the other, but the drain that made the call sends no further one.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn refused_inserts_do_not_wait_for_each_other() {
        for (mode, refusal) in [
            ("denied", "provider_permission_denied:"),
            ("gone", "provider_rejected_not_found:"),
        ] {
            let stub = Stub::new();
            let three = "tasks/active/three.md";
            let notes = json!({"notes":{(ONE):TASK,(TWO):TASK,(three):TASK}});
            let tmp = live(&notes, &stub);
            let root = tmp.path();
            for (id, path) in [("a", ONE), ("b", TWO), ("c", three)] {
                save(root, &record_path(id), &insert_record(false, id, path));
            }
            let names = ["a", "b", "c"].map(|id| approved(root, id, &[]));
            stub.mode(mode);
            for id in ["a", "b"] {
                let calls = call_count(root);
                let named: Vec<_> = (["a", "b", "c"].iter().zip(&names))
                    .filter(|(name, _)| **name >= id)
                    .map(|(_, name)| name.as_str())
                    .collect();
                let report = shipped(root, &[DRAIN, &["--"], &named].concat());
                assert_eq!(call_count(root), calls + 1, "{report}");
                assert_eq!(report["synced"], json!([]), "{report}");
                let why = held_reason(&report, id).unwrap_or_default();
                assert!(why.contains(refusal), "{id}: {report}");
                assert!(held_reason(&report, "c").is_some(), "{report}");
            }
            stub.mode("ok");
            // Each still needs its own approval.
            for id in ["a", "b"] {
                let error = get(root, &record_path(id))["lastError"].clone();
                assert!(error.as_str().unwrap().starts_with(refusal), "{error}");
                stays(root, id, APPROVE);
            }
            let first = approved(root, "a", &[]);
            let second = approved(root, "b", &[]);
            // One whose outcome is not known still blocks both.
            let mut unknown = get(root, &record_path("c"));
            unknown["status"] = json!("authBlocked");
            unknown["attempts"] = json!(1);
            unknown["lastError"] = json!(MARKERS[0]);
            save(root, &record_path("c"), &unknown);
            let report = viewed_drain(root, &[&first, &second]);
            for id in ["a", "b"] {
                let why = held_reason(&report, id).unwrap_or_default();
                assert!(why.contains("insert c"), "{report}");
            }
            ends(root, "c", true);
            sends_once(root, "b", &second);
            sends_once(root, "a", &first);
        }
    }

    // The ledger can have a path that no step here needs. What is said of a
    // calendar change without a receipt does not depend on it.
    #[test]
    fn a_broken_ledger_hides_no_calendar_refusal() {
        for op in ["calendar delete", "calendar patch", "calendar insert"] {
            for earlier in [Value::Null, json!(MARKERS[0]), json!(GONE)] {
                let stub = Stub::new();
                let (tmp, id) = pending(op, &stub);
                let root = tmp.path();
                let mut record = get(root, &record_path(&id));
                if !earlier.is_null() {
                    let unknown = earlier == MARKERS[0];
                    record["status"] = json!(if unknown { "syncing" } else { "authBlocked" });
                    record["attempts"] = json!(1);
                    record["lastError"] = earlier.clone();
                    save(root, &record_path(&id), &record);
                }
                put(root, "calendar/file", "no folder");
                let entry =
                    json!({"relPath":"calendar/file/note.md","calendarId":DEFAULT,"payload":{}});
                let mut ledger = json!({"schema":1,"events":{}});
                if root.join(LEDGER).exists() {
                    ledger = get(root, LEDGER);
                }
                ledger["events"]["unrelated"] = entry;
                save(root, LEDGER, &ledger);
                refused(root, PREVIEW, "calendar");
                let hold = calendar_hold(root, &id, earlier == MARKERS[0]);
                for options in [&[][..], &["--not-applied"], &["--new-item"]] {
                    // Whether the event has an entry is in that ledger.
                    let cause = format!("Cause: {hold}");
                    let why = match op {
                        "calendar patch" => "cannot inspect",
                        _ => &cause,
                    };
                    not_approved(root, &id, options, why);
                }
                let intent = name_of(root, &id);
                let intent = intent.split_once('=').unwrap().1;
                let confirm = ["google", "confirm", "--intent", intent, "--remote-id=item"];
                let why = if hold.contains("google confirm") {
                    "nothing was changed. Keep it held".to_owned()
                } else {
                    format!("nothing was changed. {hold}")
                };
                shipped_refused(root, &[&confirm[..], &[id.as_str()]].concat(), &why);
                // A settled one is answered as such, also without a receipt.
                let saved = get(root, &record_path(&id));
                record["status"] = json!("synced");
                save(root, &record_path(&id), &record);
                const DONE: &str = "already synced";
                not_approved(root, &id, &[], DONE);
                let intent = name_of(root, &id);
                let intent = intent.split_once('=').unwrap().1;
                let confirm = ["google", "confirm", "--intent", intent, "--remote-id=item"];
                shipped_refused(root, &[&confirm[..], &[id.as_str()]].concat(), DONE);
                let end = end_args(&id, intent, true);
                shipped_refused(root, &end, DONE);
                save(root, &record_path(&id), &saved);
                ends(root, &id, true);
            }
        }
    }

    // The receipt of an insert links the note in the view only, so the text on
    // the delete does not say that the file has the link.
    #[test]
    fn a_delete_behind_the_receipt_of_an_insert_does_not_presume_the_link() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        save(root, &record_path("a"), &insert_record(true, "a", ONE));
        let mut second = insert_record(true, "b", ONE);
        second["op"] = json!("calendarDelete");
        second["googleTaskId"] = json!("made-1");
        second.as_object_mut().unwrap().remove("calendar");
        save(root, &record_path("b"), &second);
        save_receipts(root, &[("a", "made-1"), ("b", "made-1")]);
        let why = held_reason(&shipped(root, VIEW), "b").unwrap();
        assert!(why.contains("If the file does not carry it yet"), "{why}");
    }

    // A changed record does not show which event its receipt was for.
    #[test]
    fn a_changed_delete_is_not_named_for_an_all_day_note() {
        let stub = Stub::new();
        let tmp = live(&parse(TRACKED), &stub);
        let root = tmp.path();
        let note = fs::read_to_string(root.join(NOTE_A)).unwrap();
        let note = note.replace("T10:00:00+09:00", "");
        put(root, NOTE_A, &note.replace("T11:00:00+09:00", ""));
        for (event, waits) in [("evt-a", true), ("evt-b", false)] {
            queue_delete(root, "gone", event);
            save_receipts(root, &[("gone", event)]);
            queue_delete(root, "gone", "evt-a");
            let plan = shipped(root, PREVIEW).to_string();
            assert!(plan.contains("all-day note"), "{plan}");
            assert_eq!(
                plan.contains("Its delete waits as record gone"),
                waits,
                "{plan}"
            );
        }
    }

    // A view settles the receipt of the other event only in memory. On disk the
    // ledger still gives the note to two events, so its link stays.
    #[test]
    fn a_waiting_receipt_of_another_event_keeps_the_link() {
        let stub = Stub::new();
        let tmp = live(&parse(TRACKED), &stub);
        let root = tmp.path();
        let note = fs::read_to_string(root.join(NOTE_A)).unwrap();
        let note = note.replace("T10:00:00+09:00", "");
        put(root, NOTE_A, &note.replace("T11:00:00+09:00", ""));
        let texts = || {
            let plan = shipped(root, PREVIEW);
            let texts: Vec<_> = (plan["held"].as_object().unwrap().iter())
                .filter(|(key, _)| key.ends_with(":evt-a"))
                .map(|(_, why)| why.as_str().unwrap().to_owned())
                .collect();
            assert_eq!(texts.len(), 1, "{plan}");
            texts
        };
        assert!(texts()[0].contains(STAY), "{:?}", texts());
        let mut ledger = get(root, LEDGER);
        ledger["events"]["evt-rival"] = ledger["events"]["evt-a"].clone();
        save(root, LEDGER, &ledger);
        queue_delete(root, "rival", "evt-rival");
        let name = name_of(root, "rival");
        let intent = name.split_once('=').unwrap().1;
        let receipt = json!({"intent":intent,"result":"evt-rival"});
        let receipts = json!({"schema":"atask.gws-receipts.v1","receipts":{"rival":receipt}});
        save(root, RECEIPTS, &receipts);
        for why in texts() {
            assert!(!why.contains("take "), "{why}");
            assert!(why.contains(STAY), "{why}");
        }
        let settle = [SETTLE_ONLY, &["--", &name]].concat();
        assert_eq!(shipped(root, &settle)["synced"], json!(["rival"]));
        assert!(texts()[0].contains(STAY), "{:?}", texts());
    }

    // "A note with two events" in docs/live-run.md: only the entry of the other
    // event goes, and with it only its row or hold. A hold of the event that
    // stays, which named both, goes too, and its change is listed again.
    #[test]
    fn the_guide_repairs_a_note_with_two_events() {
        for calendar in [DEFAULT, "earlier@example.com"] {
            for title in ["title: Same", "title: Changed"] {
                let stub = Stub::new();
                let tmp = live(&parse(TRACKED), &stub);
                let root = tmp.path();
                let note = fs::read_to_string(root.join(NOTE_A)).unwrap();
                let note = note.replace("title: Same", title);
                put(root, NOTE_A, &note);
                let mut ledger = get(root, LEDGER);
                let mut rival = ledger["events"]["evt-a"].clone();
                rival["calendarId"] = json!(calendar);
                ledger["events"]["evt-rival"] = rival;
                save(root, LEDGER, &ledger);
                let changed = title == "title: Changed";
                let mut before = shipped(root, PREVIEW);
                let actions = before["actions"].as_array_mut().unwrap();
                let row = json!({"relPath":NOTE_A,"action":"skipForeign","eventId":"evt-rival"});
                let foreign = actions.contains(&row);
                assert_eq!(foreign, calendar != DEFAULT, "{actions:?}");
                actions.retain(|action| *action != row);
                let held = before["held"].as_object_mut().unwrap();
                let rival = held.shift_remove("calendarDelete:evt-rival");
                assert_eq!(rival.is_some(), !foreign, "{held:?}");
                let kept = held.shift_remove("calendarEvent:evt-a");
                assert_eq!(kept.is_some(), changed, "{held:?}");
                if let Some(why) = kept {
                    let why = why.as_str().unwrap();
                    assert!(
                        why.contains("\"evt-rival\"") && why.contains("one event at most"),
                        "{why}"
                    );
                }

                let events = ledger["events"].as_object_mut().unwrap();
                events.shift_remove("evt-rival");
                save(root, LEDGER, &ledger);
                let after = shipped(root, PREVIEW);
                assert_eq!(after["held"], before["held"], "{calendar} {title}");
                // The guide stops at any other row of the kept event, or a hold.
                let (kept, others): (Vec<_>, Vec<_>) = (after["actions"].as_array().unwrap())
                    .iter()
                    .partition(|row| row["eventId"] == "evt-a");
                assert_eq!(json!(others), before["actions"], "{calendar} {title}");
                let kept: Vec<_> = kept.iter().map(|row| &row["action"]).collect();
                assert_eq!(kept, vec!["patch"; changed.into()], "{calendar} {title}");
                assert_eq!(fs::read_to_string(root.join(NOTE_A)).unwrap(), note);
                assert!(stub.calls().is_empty());
            }
        }
    }

    const WEB_ERROR: &str =
        "an error is recorded for this web action. Its text is in the record file";

    // No command approves an event change that a plan queued, whatever stopped it.
    #[test]
    fn the_status_of_an_event_change_offers_no_other_call() {
        let stub = Stub::new();
        let tmp = live(&parse(TRACKED), &stub);
        let root = tmp.path();
        queue_delete(root, "gone", "evt-a");
        let mut record = get(root, &record_path("gone"));
        for op in ["calendarDelete", "calendarUpsert"] {
            record["op"] = json!(op);
            for error in [
                "provider rejected the request as invalid. Nothing was applied. Inspect the queued payload in the record file",
                "provider rate limited. Nothing was applied. Wait for the limit to reset",
                "provider API disabled. Nothing was applied. Enable the Google Calendar or Tasks API for the gws project and wait a few minutes",
                "provider login expired. Nothing was applied. Sign in to gws again with the same account",
                "gws could not be started. Nothing was applied. Check task_management.gws_binary",
            ] {
                record["lastError"] = json!(format!(
                    "{error}. Then follow \"Sending one record\" in docs/live-run.md to send it again"
                ));
                save(root, &record_path("gone"), &record);
                let status = shipped(root, STATUS);
                let said = status[0]["lastError"].as_str().unwrap();
                assert!(
                    said.starts_with(error.split_once(". ").unwrap().0),
                    "{said}"
                );
                let sends = match op {
                    "calendarUpsert" => SAVED_EVENT,
                    _ => PLANNED_DELETE,
                };
                assert!(said.contains(sends), "{op}: {said}");
                assert!(!said.contains("send it again"), "{op}: {said}");
                assert_eq!(said.matches("Nothing was applied").count(), 1, "{said}");
            }
        }
        // Of a web action not even the cause is shown, whatever was saved.
        record["webActionId"] = json!("action");
        for op in ["calendarDelete", "calendarUpsert", "upsert", "complete"] {
            record["op"] = json!(op);
            for error in [
                "provider rate limited. Nothing was applied. Wait for the limit to reset. Then follow \"Sending one record\" in docs/live-run.md to send it again",
                GONE,
                MARKERS[0],
                "interrupted Google call. Check the item and retry",
                "",
            ] {
                record["lastError"] = json!(error);
                save(root, &record_path("gone"), &record);
                let status = shipped(root, STATUS);
                assert_eq!(status[0]["lastError"], WEB_ERROR, "{op}: {error}");
                assert!(status[0]["webHold"].is_string(), "{status}");
                assert_eq!(get(root, &record_path("gone")), record);
            }
            // An error that is no text can hold the same advice.
            let retry = "check the item and retry";
            for error in [
                json!({"message":retry}),
                json!([retry]),
                json!(7),
                json!(false),
            ] {
                record["lastError"] = error;
                save(root, &record_path("gone"), &record);
                let status = shipped(root, STATUS);
                assert_eq!(status[0]["lastError"], WEB_ERROR, "{op}: {status}");
                assert_eq!(get(root, &record_path("gone")), record);
            }
            record["lastError"] = Value::Null;
            save(root, &record_path("gone"), &record);
            assert!(shipped(root, STATUS)[0]["lastError"].is_null());
        }
    }

    // What another program writes to a record during an earlier call is kept,
    // and the approval that was read before it sends nothing.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_record_that_changed_during_an_earlier_call_is_not_sent() {
        let stub = Stub::new();
        let (tmp, first, name) = approved_insert("task insert", &stub);
        let root = tmp.path();
        put(root, TWO, "---\ntitle: Second\nstatus: active\n---\n");
        let second = "second";
        let file = record_path(second);
        save(root, &file, &insert_record(false, second, TWO));
        let other = approved(root, second, &[]);
        let mut newer = get(root, &file);
        newer["status"] = json!("retryNeeded");
        newer["lastError"] = json!("written by another program");
        newer["attempts"] = json!(1);
        let newer = serde_json::to_string_pretty(&newer).unwrap();
        for (name, text) in [
            ("say", r#"{"id":"made-1"}"#),
            ("note", newer.as_str()),
            ("path", root.join(&file).to_str().unwrap()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        stub.mode("meanwhile");
        let calls = call_count(root);
        let report = shipped(root, &[DRAIN, &["--", &name, &other]].concat());
        assert_eq!(call_count(root), calls + 1, "{report}");
        assert_eq!(report["synced"], json!([first]), "{report}");
        let why = report["held"][second].as_str().unwrap();
        assert!(why.contains("google drain --dry-run"), "{why}");
        assert_eq!(fs::read_to_string(root.join(&file)).unwrap(), newer);
        stays(root, second, "");
    }

    // It is kept as it is, and what was approved and did not change is sent.
    #[test]
    fn a_record_that_changed_during_an_earlier_call_holds_no_other_one() {
        let stub = Stub::new();
        let (tmp, first, name) = approved_insert("task insert", &stub);
        let root = tmp.path();
        let mut names = vec![name];
        for (id, path) in [
            ("second", "tasks/active/two.md"),
            ("third", "tasks/active/three.md"),
        ] {
            let mut record = super::task_delete(id, id);
            record["op"] = json!("complete");
            record["taskPath"] = json!(path);
            put(
                root,
                path,
                &format!(
                    "---\ntitle: Later\nstatus: done\ngoogleTaskId: {id}\ngoogleTaskListId: list\n---\n"
                ),
            );
            save(root, &record_path(id), &record);
            names.push(approved(root, id, &[]));
        }
        let file = record_path("second");
        let mut newer = get(root, &file);
        newer["status"] = json!("syncing");
        newer["attempts"] = json!(1);
        newer["lastError"] = json!(MARKERS[0]);
        let newer = serde_json::to_string_pretty(&newer).unwrap();
        for (name, text) in [
            ("say", r#"{"id":"made-1"}"#),
            ("note", newer.as_str()),
            ("path", root.join(&file).to_str().unwrap()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        stub.mode("meanwhile");
        let calls = call_count(root);
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let report = shipped(root, &[DRAIN, &["--"], &names].concat());
        assert_eq!(call_count(root), calls + 2, "{report}");
        assert_eq!(report["synced"], json!([first]), "{report}");
        // The stub gives every call the same answer, which is not for this one.
        let third = report["held"]["third"].as_str().unwrap();
        assert!(third.contains("named another item"), "{third}");
        let why = report["held"]["second"].as_str().unwrap();
        assert!(why.contains("google drain --dry-run"), "{why}");
        assert_eq!(fs::read_to_string(root.join(&file)).unwrap(), newer);
    }

    // A task record that no longer matches its receipt holds every other one.
    // The preview works out nothing for a calendar change that is never sent.
    #[test]
    fn the_preview_only_points_to_the_view_beside_a_changed_task_receipt() {
        let stub = Stub::new();
        for op in ["insert", "patch", "delete", "unbound"] {
            let (tmp, id) = pending(&format!("calendar {op}"), &stub);
            let root = tmp.path();
            let mut task = super::task_delete("a-task", "gone");
            save(root, &record_path("a-task"), &task);
            leave_receipt(root, "a-task", "gone");
            task["googleTaskId"] = json!("changed");
            save(root, &record_path("a-task"), &task);
            for (status, error) in [
                ("ready", Value::Null),
                ("retryNeeded", Value::Null),
                ("retryNeeded", json!(MARKERS[2])),
            ] {
                let mut record = get(root, &record_path(&id));
                record["status"] = json!(status);
                record["lastError"] = error.clone();
                save(root, &record_path(&id), &record);
                let plan = ok(root, PREVIEW);
                let at = format!("{op}, {status}, {error}: {plan}");
                assert_eq!(plan["held"][&id], pointer(&id), "{at}");
                let why = held_reason(&run(root, VIEW), &id).unwrap();
                assert_ne!(why, pointer(&id), "{at}");
            }
        }
    }

    // A delete that settles first takes the event out of the ledger. The reason
    // of an update beside it is the same with and without that delete.
    #[test]
    fn an_update_has_one_reason_whatever_settles_before_it() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar patch", &stub);
        let root = tmp.path();
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        let cancelled = note.replacen("---\n", "---\nstatus: cancelled\n", 1);
        put(root, ONE, &cancelled);
        let delete = leave_delete(root, ODD);
        leave_receipt(root, &delete, ODD);
        let template = get(root, &record_path(&id));
        let row = |report: &Value, id: &str| {
            let rows = report["records"].as_array().unwrap();
            rows.iter().find(|row| row["id"] == *id).unwrap().clone()
        };
        // One reason in the whole view, the view of the record and every refusal.
        // An event without an entry gets to the later checks of an approval.
        let one_reason = |at: &str, unbound: bool| {
            let whole = shipped(root, VIEW);
            assert_eq!(row(&whole, &delete)["outcome"], "settle", "{at}: {whole}");
            let alone = shipped(root, &[VIEW, &["--", &name_of(root, &id)]].concat());
            assert_eq!(row(&whole, &id), row(&alone, &id), "{at}");
            let hold = row(&whole, &id)["reason"].as_str().unwrap().to_owned();
            for options in [&[][..], &["--not-applied"], &["--new-item"]] {
                if unbound {
                    let new_item = options == ["--new-item"];
                    let odd = "which cannot be a Google ID";
                    let why = if new_item { "Only an upsert" } else { odd };
                    not_approved(root, &id, options, why);
                    continue;
                }
                not_approved(root, &id, options, &hold);
                // Another intent would not help, so none is asked for.
                let mut args = approve_args(root, &id, options);
                args[3] = "0".repeat(64);
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                shipped_refused(root, &args, &hold);
            }
            shipped_refused(root, &["google", "retry", "--", &id], &hold);
            hold
        };
        for (status, attempts, error) in [
            ("ready", 0, Value::Null),
            ("retryNeeded", 1, Value::Null),
            ("retryNeeded", 1, json!("simulated failure")),
            ("authBlocked", 1, json!("simulated auth failure")),
            ("authBlocked", 1, json!(GONE)),
            ("prepared", 0, Value::Null),
            ("prepared", 1, Value::Null),
        ] {
            let at = format!("{status}, {error}");
            let mut record = template.clone();
            record["status"] = json!(status);
            record["attempts"] = json!(attempts);
            record["lastError"] = error;
            save(root, &record_path(&id), &record);
            let hold = calendar_hold(root, &id, false);
            assert_eq!(one_reason(&at, false), hold, "{at}");
        }
        // Nor do these say more: the record names its calendar by a key, or its
        // event by what is no ID.
        for (op, status, error, field, value) in [
            (
                "calendarUpsert",
                "syncing",
                Value::Null,
                "calendarId",
                "team",
            ),
            (
                "calendarUpsert",
                "authBlocked",
                json!(MARKERS[0]),
                "calendarId",
                "team",
            ),
            (
                "calendarDelete",
                "syncing",
                Value::Null,
                "calendarId",
                "team",
            ),
            (
                "calendarDelete",
                "authBlocked",
                json!(GONE),
                "calendarId",
                "team",
            ),
            (
                "calendarUpsert",
                "syncing",
                Value::Null,
                "googleTaskId",
                "'x'",
            ),
        ] {
            let at = format!("{op}, {status}, {error}, {value}");
            let mut record = template.clone();
            record["op"] = json!(op);
            record["status"] = json!(status);
            record["attempts"] = json!(1);
            record["lastError"] = error.clone();
            record[field] = json!(value);
            save(root, &record_path(&id), &record);
            let hold = one_reason(&at, op == "calendarUpsert" && value != "team");
            assert_eq!(hold, calendar_hold(root, &id, error != json!(GONE)), "{at}");
            let old = "0".repeat(64);
            let item = format!("--remote-id={ODD}");
            let confirm = ["google", "confirm", "--intent", &old, &item, "--", &id];
            shipped_refused(root, &confirm, "changed since its intent was shown");
            // The delete that waits can change the ledger, so it comes first.
            let keyed = field == "calendarId";
            let remote = if keyed { ODD } else { value };
            unconfirmed(root, &id, remote, &format!("record {delete} has a receipt"));
            let (_outer, alone) = copy(root);
            fs::remove_file(alone.join(GWS_RECEIPTS)).unwrap();
            fs::remove_file(alone.join(record_path(&delete))).unwrap();
            unconfirmed(&alone, &id, remote, if keyed { KEYED } else { UNTRACKED });
        }
    }

    // Only an insert whose note is certainly gone is dropped. A path that cannot
    // be read says nothing about the note, and every hold is the same.
    #[test]
    fn a_prepared_change_that_no_drain_drops_reads_no_note() {
        for op in ["calendar patch", "calendar delete", "calendar insert"] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("prepared");
            record["taskPath"] = json!("calendar/file/note.md");
            save(root, &record_path(&id), &record);
            put(root, "calendar/file", "no folder");
            for attempts in [0, 1] {
                record["attempts"] = json!(attempts);
                save(root, &record_path(&id), &record);
                let report = viewed_drain(root, &[&name_of(root, &id)]);
                let hold = report["held"][&id].as_str().unwrap().to_owned();
                assert_eq!(hold, calendar_hold(root, &id, false), "{op}, {attempts}");
                let plan = run(root, PREVIEW);
                assert_eq!(plan["held"][&id], pointer(&id), "{op}: {plan}");
                not_approved(root, &id, &[], &format!("Cause: {hold}"));
            }
        }
    }

    // Its note is missing, but the record still has the ID of its task, so no
    // drain drops it, and the refusal says what the next dry run says.
    #[test]
    fn a_prepared_update_without_its_note_is_not_called_a_dropped_insert() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("prepared");
        save(root, &record_path(&id), &record);
        fs::remove_file(root.join(ONE)).unwrap();
        let report = viewed_drain(root, &[&name_of(root, &id)]);
        let hold = report["held"][&id].as_str().unwrap();
        for options in [&["--new-item"][..], &["--not-applied", "--new-item"]] {
            not_approved(root, &id, options, hold);
        }
        // With the note back and without the ID, a new task takes its place.
        put(root, ONE, "---\ntitle: Initial\nstatus: active\n---\n");
        let name = approved(root, &id, &["--new-item"]);
        sends_once(root, &id, &name);
    }

    // The note of a prepared insert never landed, so the record goes, whatever
    // the ledger has for the path and on whichever calendar.
    #[test]
    fn a_prepared_insert_that_never_landed_is_dropped_beside_another_event() {
        for calendar in [DEFAULT, "earlier@example.com"] {
            let stub = Stub::new();
            let (tmp, id) = pending("calendar insert", &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("prepared");
            save(root, &record_path(&id), &record);
            fs::remove_file(root.join(ONE)).unwrap();
            let entry = json!({"calendarId":calendar,"relPath":ONE,"payload":record["calendar"]});
            save(
                root,
                LEDGER,
                &json!({"schema":1,"events":{"evt-other":entry}}),
            );
            let (ledger, calls) = (get(root, LEDGER), call_count(root));
            assert_eq!(
                held_reason(&shipped(root, PREVIEW), &id),
                None,
                "{calendar}"
            );
            let report = viewed_drain(root, &[&name_of(root, &id)]);
            assert_eq!(report["discarded"], json!([id]), "{calendar}: {report}");
            assert!(!root.join(record_path(&id)).exists());
            assert_eq!(get(root, LEDGER), ledger);
            assert_eq!(call_count(root), calls);
        }
    }

    // While the call of an update runs, the person moves the link to another
    // note. The first note does not get it back, whether the result came at once
    // or was confirmed later. Without a link before the call it gets the ID only
    // if no other note has the task by then.
    #[test]
    fn a_task_update_does_not_bring_a_moved_link_back() {
        // The same if the file of the record goes back to its state before the call.
        for (linked, mode, stale) in [
            (true, "ok", false),
            (true, "ok", true),
            (true, "server", false),
            (true, "server", true),
            (false, "ok", false),
        ] {
            let stub = Stub::new();
            let (tmp, id) = pending("task patch", &stub);
            let root = tmp.path();
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let lines = note.lines().filter(|l| !l.starts_with("google"));
            let bare = lines.map(|l| format!("{l}\n")).collect::<String>();
            assert_ne!(bare, note);
            put(root, "bare.md", &bare);
            put(root, "linked.md", &note);
            if !linked {
                put(root, ONE, &bare);
            }
            let name = approved(root, &id, &[]);
            let script = fs::read_to_string(stub.bin()).unwrap();
            let at = |path: &str| root.join(path).display().to_string();
            let file = record_path(&id);
            fs::copy(root.join(&file), root.join("before.json")).unwrap();
            let back = if stale {
                format!("cp '{}' '{}'", at("before.json"), at(&file))
            } else {
                String::new()
            };
            let copies = format!(
                "{back}\ncp '{}' '{}'\ncp '{}' '{}'\ncase \"$mode\" in",
                at("linked.md"),
                at(TWO),
                at("bare.md"),
                at(ONE)
            );
            fs::write(stub.bin(), script.replacen("case \"$mode\" in", &copies, 1)).unwrap();
            stub.mode(mode);
            let report = shipped(root, &[DRAIN, &["--", &name]].concat());
            stub.mode("ok");
            let calls = stub.calls().len();
            if mode == "server" {
                assert!(report["held"][&id].is_string(), "{report}");
                assert_eq!(get(root, &record_path(&id))["noteLinked"], true);
                let task = get(root, &record_path(&id))["googleTaskId"].clone();
                confirm(root, &id, task.as_str().unwrap()).unwrap();
                let now = name_of(root, &id);
                let settle = [SETTLE_ONLY, &["--", &now]].concat();
                assert_eq!(shipped(root, &settle)["synced"], json!([id]));
            } else if linked {
                assert_eq!(report["synced"], json!([id]), "{report}");
            } else {
                let why = report["held"][&id].as_str().unwrap();
                assert!(!why.is_empty(), "{report}");
                let why = held_reason(&shipped(root, VIEW), &id).unwrap();
                assert!(why.contains(TWO), "{why}");
            }
            assert!(get(root, &record_path(&id))["noteLinked"].is_null());
            assert_eq!(stub.calls().len(), calls);
            assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), bare);
            assert_eq!(fs::read_to_string(root.join(TWO)).unwrap(), note);
            if !linked {
                // With one note again, the ID goes to it.
                fs::remove_file(root.join(TWO)).unwrap();
                let now = name_of(root, &id);
                let settle = [SETTLE_ONLY, &["--", &now]].concat();
                assert_eq!(shipped(root, &settle)["synced"], json!([id]));
                let after = fs::read_to_string(root.join(ONE)).unwrap();
                assert!(after.contains("googleTaskId"), "{after}");
            }
        }
    }

    // The person took the list out while the call ran, which is newer than the
    // record. A note that gets its ID from the record still gets the list.
    #[test]
    fn a_task_update_leaves_its_note_as_it_is() {
        for op in ["task patch", "task insert"] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["googleTaskListId"] = json!("list-b");
            save(root, &record_path(&id), &record);
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let lines = note.lines().filter(|l| !l.starts_with("googleTaskListId"));
            let bare = lines.map(|l| format!("{l}\n")).collect::<String>();
            let named = "---\ngoogleTaskListId: list-b\n";
            put(root, ONE, &bare.replacen("---\n", named, 1));
            put(root, "bare.md", &bare);
            let name = approved(root, &id, &[]);
            let script = fs::read_to_string(stub.bin()).unwrap();
            let copies = format!(
                "cp '{}' '{}'\ncase \"$mode\" in",
                root.join("bare.md").display(),
                root.join(ONE).display()
            );
            fs::write(stub.bin(), script.replacen("case \"$mode\" in", &copies, 1)).unwrap();
            sends_once(root, &id, &name);
            let after = fs::read_to_string(root.join(ONE)).unwrap();
            if op == "task patch" {
                assert_eq!(after, bare);
            } else {
                assert!(after.contains("googleTaskListId: list-b"), "{after}");
            }
        }
    }

    // While the note names another list no call is made, so the insert that waits
    // for this one is not told that it is approved.
    #[test]
    fn an_approved_insert_with_another_list_is_not_called_approved() {
        let stub = Stub::new();
        let (tmp, first) = pending("task insert", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&first));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        record["lastError"] = json!("provider_outcome_unknown: test");
        save(root, &record_path(&first), &record);
        let name = approved(root, &first, &["--not-applied"]);
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        let second = "zz-second";
        put(root, TWO, &note);
        save(
            root,
            &record_path(second),
            &insert_record(false, second, TWO),
        );
        let waits = || held_reason(&shipped(root, VIEW), second).unwrap();
        assert!(waits().contains("is approved"), "{}", waits());
        let named = "---\ngoogleTaskListId: elsewhere\n";
        put(root, ONE, &note.replacen("---\n", named, 1));
        assert!(!waits().contains("is approved"), "{}", waits());
        stays(root, &first, "elsewhere");
        stays(root, second, &first);
        // With its list back, the unused approval counts again.
        put(root, ONE, &note);
        sends_once(root, &first, &name);
    }

    // Both events may be right, so a delete that a call would send does not ask
    // to take the link out, and does not take it out itself.
    #[test]
    fn a_delete_with_two_events_for_the_note_keeps_its_link() {
        let stub = Stub::new();
        let (template, id) = callable("calendar delete", &stub);
        for (what, status, time) in [
            ("cancelled", "status: cancelled\n", "T10:00:00Z"),
            ("timed", "", "T10:00:00Z"),
            ("all day", "", ""),
        ] {
            let (_outer, root) = copy(template.path());
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let changed = note.replacen("status: cancelled\n", status, 1);
            let changed = changed.replace("T10:00:00Z", time);
            assert_eq!(changed == note, what == "cancelled", "{note}");
            put(&root, ONE, &changed);
            rival(&root);
            // An event on another calendar is one the link could name as well.
            for calendar in [None, Some("earlier@example.com")] {
                if let Some(calendar) = calendar {
                    let mut ledger = get(&root, LEDGER);
                    ledger["events"]["evt-rival"]["calendarId"] = json!(calendar);
                    save(&root, LEDGER, &ledger);
                }
                stays(&root, &id, PLANNED_DELETE);
                let plan = shipped(&root, PREVIEW);
                let texts = plan["held"].as_object().unwrap().values();
                for why in texts.clone().map(|why| why.as_str().unwrap()) {
                    for step in [
                        "take the calendar link",
                        "take its calendar link",
                        "Reconcile",
                    ] {
                        assert!(!why.contains(step), "{what}, {calendar:?}: {why}");
                    }
                }
                assert_eq!(plan["held"][&id], pointer(&id));
                not_approved(&root, &id, &[], PLANNED_DELETE);
                // The approval of a plan does not let it out either.
                put_plan_approval(&root, &id);
                stays(&root, &id, "one event at most");
                let mut record = get(&root, &record_path(&id));
                record.as_object_mut().unwrap().remove("sendApproval");
                save(&root, &record_path(&id), &record);
            }
        }
    }

    // A record whose approved call makes a new item, and its name for the drain.
    fn approved_insert(op: &str, stub: &Stub) -> (TempDir, String, String) {
        let new_item = op == "task as new";
        let (tmp, id) = pending(if new_item { "task patch" } else { op }, stub);
        let root = tmp.path();
        if new_item {
            put(root, ONE, "---\ntitle: Initial\nstatus: active\n---\n");
        }
        let options: &[&str] = if new_item { &["--new-item"] } else { &[] };
        let name = approved(root, &id, options);
        (tmp, id, name)
    }
    const INSERTS: [&str; 2] = ["task insert", "task as new"];

    // The ID a call returns is written only if no other note has it by then.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_new_item_that_another_note_got_during_the_call_is_not_linked_twice() {
        for op in INSERTS {
            let stub = Stub::new();
            let (tmp, id, name) = approved_insert(op, &stub);
            let root = tmp.path();
            let two = "---\ngoogleTaskId: made-1\ngoogleTaskListId: resolved\n---\n";
            for (file, text) in [
                ("say", r#"{"id":"made-1"}"#),
                ("note", two),
                ("path", root.join(TWO).to_str().unwrap()),
            ] {
                fs::write(stub.dir.path().join(file), text).unwrap();
            }
            stub.mode("meanwhile");
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let calls = call_count(root);
            let drain = [DRAIN, &["--", &name]].concat();
            let report = shipped(root, &drain);
            assert_eq!(call_count(root), calls + 1, "{op}");
            assert_eq!(report["synced"], json!([]), "{op}: {report}");
            let why = report["held"][&id].as_str().unwrap();
            assert!(why.contains("local settlement failed"), "{op}: {why}");
            assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), note, "{op}");
            assert_eq!(fs::read_to_string(root.join(TWO)).unwrap(), two, "{op}");

            stays(root, &id, &format!("{TWO:?}"));
            // The guide goes by the flag, because the reason does not name the receipt.
            let view = shipped(root, &[VIEW, &["--", &name_of(root, &id)]].concat());
            let row = &view["records"][0];
            assert_eq!(
                (&row["outcome"], &row["receipt"]),
                (&json!("hold"), &json!(true))
            );

            // The note itself can name the item by now, without its list.
            // That is not written either.
            let own = note.replacen("---\n", "---\ngoogleTaskId: made-1\n", 1);
            put(root, ONE, &own);
            stays(root, &id, &format!("{TWO:?}"));
            assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), own, "{op}");

            // Its receipt settles once only one note has the item.
            fs::remove_file(root.join(TWO)).unwrap();
            let name = name_of(root, &id);
            let settle = [SETTLE_ONLY, &["--", &name]].concat();
            assert_eq!(shipped(root, &settle)["synced"], json!([id]), "{op}");
            assert_eq!(call_count(root), calls + 1, "{op}");
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            assert!(note.contains("made-1"), "{op}: {note}");
        }
    }

    // After the call every note has to be read, so one that cannot be read
    // stops the insert before it.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_note_that_cannot_be_read_holds_a_new_item_before_its_call() {
        for op in INSERTS {
            let stub = Stub::new();
            let (tmp, id, _) = approved_insert(op, &stub);
            let root = tmp.path();
            let calls = call_count(root);
            put(root, TWO, "---\ngoogleTaskId: [a, b]\n---\n");
            stays(root, &id, "remove the field");
            not_approved(root, &id, &[], "remove the field");
            assert_eq!(call_count(root), calls, "{op}");
        }
    }

    // No state, ledger entry or note lets a call for an event out without the
    // approval of its kind. Every command gives one reason, and the record can be
    // ended.
    fn never_sent(op: &str) {
        type Break = (&'static str, fn(&Path));
        const BY_KEY: &str = "a calendar named by its key";
        let breaks: [Break; 7] = [
            ("nothing", |_| {}),
            ("no note", |root| {
                fs::remove_file(root.join(ONE)).unwrap();
            }),
            ("another state of the note", |root| {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let live = note.replace("status: cancelled\n", "");
                let cancelled = note.replacen("---\n", "---\nstatus: cancelled\n", 1);
                put(root, ONE, if live == note { &cancelled } else { &live });
            }),
            ("no link", |root| {
                put(root, ONE, TIMED);
            }),
            ("no ledger entry", |root| {
                save(root, LEDGER, &json!({"schema":1,"events":{}}));
            }),
            ("another event of the note", rival),
            (BY_KEY, |_| {}),
        ];
        let stub = Stub::new();
        let (template, id) = pending(op, &stub);
        let calls = stub.calls().len();
        // Whether a call can have applied it.
        for (status, attempts, error, unknown) in [
            ("ready", 0, "", false),
            ("retryNeeded", 1, "simulated failure", false),
            ("authBlocked", 1, "simulated auth failure", false),
            ("authBlocked", 1, GONE, false),
            ("prepared", 1, "", false),
            ("syncing", 1, "", true),
            ("authBlocked", 1, MARKERS[0], true),
            // Released by `google retry`.
            (
                "ready",
                1,
                "previous outcome not recorded. Check the fixture before replay",
                true,
            ),
        ] {
            for (what, damage) in breaks {
                let at = format!("{op}, {status}, {error}, {what}");
                let (_outer, root) = copy(template.path());
                let mut record = get(&root, &record_path(&id));
                record["status"] = json!(status);
                record["attempts"] = json!(attempts);
                if !error.is_empty() {
                    record["lastError"] = json!(error);
                }
                if what == BY_KEY {
                    record["calendarId"] = json!("team");
                }
                save(&root, &record_path(&id), &record);
                damage(&root);
                let unbound = op == "calendar unbound" || what == "no ledger entry";
                let sent = unbound && op != "calendar delete" && op != "calendar insert";
                let sent = sent && status != "prepared";
                let approvals: &[bool] = if sent { &[false] } else { &[false, true] };
                for &approval in approvals {
                    if approval {
                        put_approval(&root, &id);
                    }
                    // With and without the switch of these tests.
                    let report = viewed_drain(&root, &[&name_of(&root, &id)]);
                    let why = report["held"][&id].as_str().unwrap().to_owned();
                    // One reason for all of these, in every command.
                    assert_eq!(why, calendar_hold(&root, &id, unknown), "{at}");
                    let gone = op == "calendar delete" && error == GONE;
                    let remote = if op == "calendar insert" { FOUND } else { ODD };
                    // What was applied is confirmed, unless this part of the
                    // workspace no longer shows what it was.
                    let lost: &[&str] = match op {
                        "calendar insert" => &["no note"],
                        "calendar patch" => &["no note", "no link", "no ledger entry", breaks[5].0],
                        "calendar delete" => &["another state of the note", "no ledger entry"],
                        _ => &["nothing", what],
                    };
                    let fits = (unknown || gone) && what != BY_KEY && !lost.contains(&what);
                    let tried = settles(&root, &id, remote);
                    assert_eq!(tried.is_ok(), fits, "{at}: {tried:?}");
                    let old = "0".repeat(64);
                    let confirm = [
                        "google",
                        "confirm",
                        "--intent",
                        &old,
                        "--remote-id=x",
                        "--",
                        &id,
                    ];
                    let changed = "changed since its intent was shown";
                    shipped_refused(
                        &root,
                        &confirm,
                        if unknown || gone { changed } else { &why },
                    );
                    stays(&root, &id, &why);
                    let plan = shipped(&root, PREVIEW);
                    assert_eq!(plan["held"][&id], pointer(&id), "{at}: {plan}");
                    let but_the_condition = [SAVED_EVENT, PLANNED, PLANNED_DELETE]
                        .iter()
                        .fold(why.clone(), |text, sends| text.replace(sends, ""));
                    for text in [&but_the_condition, &plan["held"].to_string()] {
                        for step in ["google approve", "--simulate", "Sending one record"] {
                            assert!(!text.contains(step), "{at}: {text}");
                        }
                    }
                    if sent {
                        let why = "Only an upsert of a saved task can become a new one";
                        not_approved(&root, &id, &["--new-item"], why);
                        continue;
                    }
                    for options in [&[][..], &["--not-applied"], &["--new-item"]] {
                        not_approved(&root, &id, options, &why);
                    }
                }
                ends(&root, &id, true);
            }
        }
        assert_eq!(stub.calls().len(), calls);
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_insert_of_an_event_is_not_sent_without_its_plan_and_can_be_ended() {
        never_sent("calendar insert");
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_update_of_an_event_is_not_sent_without_its_plan_and_can_be_ended() {
        never_sent("calendar patch");
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_update_of_an_unbound_event_is_not_sent_unapproved_and_can_be_ended() {
        never_sent("calendar unbound");
    }

    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_delete_of_an_event_is_not_sent_without_its_plan_and_can_be_ended() {
        never_sent("calendar delete");
    }

    #[test]
    fn a_planned_change_of_an_event_is_sent_once() {
        for (op, left) in [
            ("calendar insert", 1),
            ("calendar patch", 1),
            ("calendar delete", 0),
        ] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            put_plan_approval(root, &id);
            let name = name_of(root, &id);
            let view = shipped(root, &[VIEW, &["--", &name]].concat());
            assert_eq!(view["records"][0]["outcome"], "send", "{op}: {view}");
            // The plan stands for it, so the person does not approve it again.
            not_approved(root, &id, &[], "the plan that queued it still approves it");
            sends_once(root, &id, &name);
            let events = get(root, LEDGER)["events"].clone();
            assert_eq!(events.as_object().unwrap().len(), left, "{op}: {events}");
            if op == "calendar delete" {
                let calls = stub.calls();
                let params = json!({"calendarId":DEFAULT,"eventId":SENT});
                assert_eq!(calls.len(), 1, "{calls:?}");
                assert!(calls[0].contains(" delete "), "{calls:?}");
                let (_, sent) = calls[0].split_once("--params ").unwrap();
                let mut sent = serde_json::Deserializer::from_str(sent).into_iter();
                let sent: Value = sent.next().unwrap().unwrap();
                assert_eq!(sent, params);
                // The note has lost its link, and nothing plans the event again.
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                assert!(note.contains("status: cancelled"), "{note}");
                for key in ["calendarEventId", "calendarId"] {
                    assert!(!note.contains(key), "{note}");
                }
                let plan = shipped(root, PREVIEW);
                assert_eq!(plan["counts"]["deletes"], 0, "{plan}");
                assert_eq!(plan["counts"]["inserts"], 0, "{plan}");
            }
        }
    }

    // A plan queued the delete, and after that the notes and the ledger became what
    // holds one. The approval of the plan does not let it out.
    #[test]
    fn the_last_look_holds_a_planned_delete_as_the_plan_does() {
        for (what, notes, events, why) in deletes() {
            let id = events.as_object().unwrap().keys().next().unwrap();
            if what == "no Google ID" {
                continue; // no plan queues it
            }
            let stub = Stub::new();
            // The note is gone at first, whatever its path is.
            let clean = json!({"schema":1,"events":{(id):events[id]}});
            let filler = json!({"tasks/active/filler.md":"---\ntitle: Filler\n---\n"});
            let tmp = live(&json!({"notes":filler,"ledger":clean}), &stub);
            let root = tmp.path();
            let folder = root.join("tasks/backlog");
            fs::create_dir_all(&folder).unwrap();
            let plan = shipped(root, PREVIEW);
            assert_eq!(plan["counts"]["deletes"], 1, "{what}: {plan}");
            shipped(root, &publish_reviewed(&plan));
            let status = shipped(root, STATUS);
            let record = status[0]["id"].as_str().unwrap().to_owned();
            fs::remove_dir_all(&folder).unwrap();
            if what.starts_with("ignored") {
                put(root, ".maruignore", TWO);
            }
            for (path, note) in notes.as_object().unwrap() {
                put(root, path, note.as_str().unwrap());
            }
            save(root, LEDGER, &json!({"schema":1,"events":events}));
            if why.is_empty() {
                // A claim on the note still holds it.
                if let Some((path, note)) = (notes.as_object().unwrap().iter())
                    .find(|(_, note)| note.as_str().unwrap().contains(id.as_str()))
                {
                    let note = note.as_str().unwrap();
                    put(root, path, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
                    let claim = json!({"taskId":"t1","taskPath":path,"lifecycle":"active"});
                    save(root, ".maru/task-execution/t1.json", &claim);
                    stays(root, &record, "execution claim");
                    fs::remove_file(root.join(".maru/task-execution/t1.json")).unwrap();
                }
                sends_once(root, &record, &name_of(root, &record));
                assert!(get(root, LEDGER)["events"][id].is_null(), "{what}");
                continue;
            }
            stays(root, &record, why);
            assert_eq!(get(root, LEDGER)["events"], events, "{what}");
            assert!(stub.calls().is_empty(), "{what}");
            ends(root, &record, true);
        }
    }

    // A cancelled note whose event a published plan deletes, the ID of the record
    // and its name for the drain.
    fn planned_delete(stub: &Stub) -> (TempDir, String, String) {
        let ledger = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        let mut ledger = json!({"schema":1,"events":{(SENT):ledger}});
        ledger["events"][SENT]["relPath"] = json!(ONE);
        let note = TIMED.replacen("---\n", "---\nstatus: cancelled\n", 1);
        let case = json!({"notes":{(ONE):linked(&note, SENT)},"ledger":ledger});
        let tmp = live(&case, stub);
        let (id, name) = publish_delete(tmp.path());
        (tmp, id, name)
    }
    fn publish_delete(root: &Path) -> (String, String) {
        let plan = shipped(root, PREVIEW);
        assert_eq!(plan["counts"]["deletes"], 1, "{plan}");
        assert_eq!(plan["held"], json!({}));
        shipped(root, &publish_reviewed(&plan));
        let id = shipped(root, STATUS)[0]["id"].as_str().unwrap().to_owned();
        let name = name_of(root, &id);
        (id, name)
    }

    // The receipt of one delete takes away the event that holds another one. The
    // drain that settles it still holds that one, and only the next one sends it.
    #[test]
    fn a_receipt_does_not_let_out_a_delete_that_was_held_before_it() {
        const UPPER: &str = "tasks/active/GRÖSSE.md";
        const LOWER: &str = "tasks/active/Größe.md";
        let stub = Stub::new();
        let note = TIMED.replacen("---\n", "---\nstatus: cancelled\n", 1);
        let entry = |path: &str| {
            let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
            entry["relPath"] = json!(path);
            entry
        };
        let events = json!({"evt-a": entry(UPPER), "evt-b": entry(LOWER)});
        let notes = json!({(UPPER): linked(&note, "evt-a"), (LOWER): linked(&note, "evt-b")});
        let case = json!({"notes":notes,"ledger":{"schema":1,"events":events}});
        let tmp = live(&case, &stub);
        let root = tmp.path();
        if fs::read_dir(root.join("tasks/active")).unwrap().count() < 2 {
            return; // This volume keeps both paths in one file.
        }
        let plan = shipped(root, PREVIEW);
        assert_eq!(plan["counts"]["deletes"], 2, "{plan}");
        shipped(root, &publish_reviewed(&plan));
        let status = shipped(root, STATUS);
        let id_of = |event: &str| {
            let row = (status.as_array().unwrap().iter()).find(|r| r["googleTaskId"] == event);
            row.unwrap()["id"].as_str().unwrap().to_owned()
        };
        let (gone, other) = (id_of("evt-a"), id_of("evt-b"));
        stub.mode("gone");
        shipped(root, &[DRAIN, &["--", &name_of(root, &gone)]].concat());
        stub.mode("ok");
        confirm(root, &gone, "evt-a").unwrap();
        fs::remove_file(root.join(UPPER)).unwrap();
        let calls = stub.calls().len();
        let names = [name_of(root, &gone), name_of(root, &other)];
        let report = viewed_drain(root, &[&names[0], &names[1]]);
        assert_eq!(report["synced"], json!([gone]), "{report}");
        let why = report["held"][&other].as_str().unwrap();
        // Its first reason is no longer true, and nothing is left to repair.
        assert!(why.contains("held when the drain began"), "{why}");
        assert!(!why.contains("one event at most"), "{why}");
        // The step that the reason names shows that the next drain sends it.
        assert!(why.contains("google drain --dry-run"), "{why}");
        let view = shipped(root, VIEW);
        let mut rows = view["records"].as_array().unwrap().iter();
        let row = rows.find(|r| r["id"] == other).unwrap();
        assert_eq!(row["outcome"], "send", "{view}");
        assert_eq!(stub.calls().len(), calls);
        sends_once(root, &other, &name_of(root, &other));
        assert_eq!(get(root, LEDGER)["events"], json!({}));
    }

    // One call is all that a plan approves, whatever it did. Until the record is
    // settled or ended nothing is published, and its entry stays.
    #[test]
    fn a_planned_delete_that_fails_is_not_sent_again() {
        // (the answer, whether the event may be gone, so that it can be confirmed)
        for (mode, gone) in [
            ("gone", true),
            ("server", true),
            ("rate", false),
            ("denied", false),
        ] {
            let stub = Stub::new();
            let (tmp, id, name) = planned_delete(&stub);
            let root = tmp.path();
            let events = get(root, LEDGER)["events"].clone();
            stub.mode(mode);
            let report = shipped(root, &[DRAIN, &["--", &name]].concat());
            assert_eq!(report["synced"], json!([]), "{mode}: {report}");
            stub.mode("ok");
            assert_eq!(stub.calls().len(), 1, "{mode}");
            assert!(get(root, &record_path(&id))["sendApproval"].is_null());
            assert_eq!(get(root, LEDGER)["events"], events, "{mode}");
            stays(root, &id, PLANNED_DELETE);
            not_approved(root, &id, &[], PLANNED_DELETE);
            let plan = shipped(root, PREVIEW);
            assert_eq!(plan["counts"]["deletes"], 0, "{mode}: {plan}");
            shipped_refused(root, &publish_reviewed(&plan), WAITS);
            shipped_refused(root, &["google", "retry", "--", &id], PLANNED_DELETE);
            {
                let (_outer, root) = copy(root);
                assert_eq!(settles(&root, &id, SENT).is_ok(), gone, "{mode}");
                if gone {
                    confirm(&root, &id, SENT).unwrap();
                    let status = shipped(&root, STATUS);
                    let said = status[0]["lastError"].as_str().unwrap();
                    assert!(!said.contains(ONLY_PREPARED), "{mode}: {said}");
                    if mode == "gone" {
                        assert!(said.contains("The record has a receipt"), "{said}");
                    }
                    let report = viewed(&root, SETTLE_ONLY, &[&name_of(&root, &id)]);
                    assert_eq!(report["synced"], json!([id]), "{report}");
                    assert_eq!(get(&root, LEDGER)["events"], json!({}), "{mode}");
                    let plan = shipped(&root, PREVIEW);
                    for key in ["inserts", "deletes", "adopted"] {
                        assert_eq!(plan["counts"][key], 0, "{mode}: {plan}");
                    }
                }
            }
            // The note asks for an event again. Its link names the one that is gone.
            if gone {
                let (_outer, root) = copy(root);
                put(&root, ONE, &linked(TIMED, SENT));
                let said = confirm(&root, &id, SENT).unwrap_err();
                assert!(said.contains("has a live note at"), "{mode}: {said}");
                assert!(said.contains("remove that link first"), "{mode}: {said}");
                put(&root, ONE, TIMED);
                confirm(&root, &id, SENT).unwrap();
                let report = viewed(&root, SETTLE_ONLY, &[&name_of(&root, &id)]);
                assert_eq!(report["synced"], json!([id]), "{report}");
                let plan = shipped(&root, PREVIEW);
                assert_eq!(plan["counts"]["inserts"], 1, "{mode}: {plan}");
                assert_eq!(plan["held"], json!({}), "{mode}");
            }
            // Given up, it is planned again, and its next plan sends it.
            ends(root, &id, true);
            assert_eq!(get(root, LEDGER)["events"], events, "{mode}");
            let (id, name) = publish_delete(root);
            sends_once(root, &id, &name);
            assert_eq!(get(root, LEDGER)["events"], json!({}), "{mode}");
        }
    }

    // Nothing was sent, whatever is the reason. The record can be ended, and the
    // next plan has the delete again.
    #[test]
    fn a_planned_delete_that_was_never_called_is_planned_again() {
        for what in ["expired", "unrecognized"] {
            let stub = Stub::new();
            let (tmp, id, _) = planned_delete(&stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            if what == "expired" {
                let then = chrono::Utc::now() - chrono::Duration::minutes(61);
                record["sendApproval"]["approvedAt"] = json!(then.to_rfc3339());
            } else {
                record["lastError"] = json!(UNRECOGNIZED);
            }
            save(root, &record_path(&id), &record);
            stays(root, &id, PLANNED_DELETE);
            ends(root, &id, true);
            let (id, name) = publish_delete(root);
            sends_once(root, &id, &name);
            assert_eq!(stub.calls().len(), 1, "{what}");
        }
    }

    // No plan queues such a delete, so an older record has no way but its end.
    #[test]
    fn a_delete_without_a_ledger_entry_can_only_be_ended() {
        let stub = Stub::new();
        let (tmp, id, _) = planned_delete(&stub);
        let root = tmp.path();
        save(root, LEDGER, &json!({"schema":1,"events":{}}));
        stays(root, &id, "the ledger has no entry for event");
        stays(root, &id, "\"Ending a record\" in docs/live-run.md");
        ends(root, &id, true);
        assert!(stub.calls().is_empty());
        // The same for one that names its calendar by the key.
        let (tmp, id, _) = planned_delete(&stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["calendarId"] = json!("team");
        record.as_object_mut().unwrap().remove("sendApproval");
        save(root, &record_path(&id), &record);
        put_plan_approval(root, &id);
        stays(root, &id, "names its calendar by the key");
        ends(root, &id, true);
        assert!(stub.calls().is_empty());
    }

    // Two inserts of one plan, and the first may or may not have landed. No
    // other insert is sent and no plan is published until a person settled it.
    #[test]
    fn a_plan_stops_at_an_insert_with_an_unknown_outcome() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
        let root = tmp.path();
        let plan = shipped(root, PREVIEW);
        shipped(root, &publish_reviewed(&plan));
        let names = || -> Vec<String> {
            let status = shipped(root, STATUS);
            let ids = status.as_array().unwrap().iter();
            ids.map(|r| name_of(root, r["id"].as_str().unwrap()))
                .collect()
        };
        let drain = |names: &[String]| {
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            shipped(root, &[DRAIN, &["--"], names.as_slice()].concat())
        };
        assert_eq!(names().len(), 2);
        let queued = names();
        stub.mode("server");
        assert_eq!(drain(&names())["synced"], json!([]));
        assert_eq!(stub.calls().len(), 1);
        stub.mode("ok");
        assert_eq!(drain(&names())["synced"], json!([]));
        assert_eq!(stub.calls().len(), 1);
        shipped_refused(root, &publish_reviewed(&plan), WAITS);
        let again = shipped(root, PREVIEW);
        assert_eq!(again["counts"]["inserts"], 0, "{again}");
        shipped_refused(root, &publish_reviewed(&again), WAITS);

        // Once the person has ended the first, the second goes as approved.
        let status = shipped(root, STATUS);
        let mut rows = status.as_array().unwrap().iter();
        let row = rows.find(|r| !r["lastError"].is_null()).unwrap();
        let id = row["id"].as_str().unwrap();
        end_refused(root, id, false, NEEDS);
        ends(root, id, true);
        // What step 5 of the guide compares then: each name is there as it was,
        // or its record is among the ended ones.
        for name in queued {
            let (ended, _) = name.split_once('=').unwrap();
            let file = root.join(format!(".maru/today/outbox-ended/{ended}.json"));
            assert!(names().contains(&name) != file.exists(), "{name}");
        }
        assert_eq!(drain(&names())["synced"].as_array().unwrap().len(), 1);
        assert_eq!(stub.calls().len(), 2);
    }

    // atask is killed while gws runs. The approval was used up before the call,
    // so nothing sends the change again until the person has looked for it.
    #[test]
    fn a_planned_insert_whose_run_was_killed_is_not_sent_again() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        let plan = shipped(root, PREVIEW);
        shipped(root, &publish_reviewed(&plan));
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        let name = name_of(root, &id);
        fs::write(stub.dir.path().join("say"), r#"{"id":"evt-landed"}"#).unwrap();
        fs::write(stub.dir.path().join("path"), "").unwrap();
        // `during` runs under the stub, whose parent is atask.
        let kill = "kill -9 $(ps -o ppid= -p $PPID)";
        fs::write(stub.dir.path().join("during"), kill).unwrap();
        stub.mode("during");
        let drain = [DRAIN, &["--", &name]].concat();
        let out = shipped_cli(root, &drain).output().unwrap();
        assert_eq!(out.status.code(), None, "{out:?}");
        let left = get(root, &record_path(&id));
        assert_eq!(left["status"], "syncing");
        assert!(left["sendApproval"].is_null(), "{left}");

        stub.mode("ok");
        assert_eq!(shipped(root, &drain)["synced"], json!([]));
        assert_eq!(stub.calls().len(), 1);
        shipped_refused(root, &publish_reviewed(&plan), WAITS);
        not_approved(root, &id, &["--not-applied"], PLANNED);
        // Found in Google it is confirmed, and no later plan inserts it again.
        let (_outer, found) = copy(root);
        confirm(&found, &id, "evt-landed").unwrap();
        let settled = shipped(
            &found,
            &[SETTLE_ONLY, &["--", &name_of(&found, &id)]].concat(),
        );
        assert_eq!(settled["synced"], json!([id]), "{settled}");
        let after = shipped(&found, PREVIEW);
        assert_eq!(
            (&after["actions"], &after["held"]),
            (&json!([]), &json!({}))
        );
        // Not found it is ended, and a new plan lists the insert again.
        end_refused(root, &id, false, NEEDS);
        ends(root, &id, true);
        let again = shipped(root, PREVIEW);
        assert_eq!(again["fingerprint"], plan["fingerprint"]);
        assert_eq!(stub.calls().len(), 1);
    }

    // A publication that stopped half way left the ledger and a part of its
    // records. They stay approved, and the rest comes only with a new plan.
    #[test]
    fn a_publication_that_stopped_half_way_goes_on_with_its_records() {
        let stub = Stub::new();
        let adopted = linked(TIMED, "evt-adopted");
        let tmp = live(
            &json!({"notes":{(ONE):TIMED,(TWO):TIMED,"tasks/active/adopted.md":adopted}}),
            &stub,
        );
        let root = tmp.path();
        let plan = shipped(root, PREVIEW);
        shipped(root, &publish_reviewed(&plan));
        let id = |note| pending_for(root, note)["id"].as_str().unwrap().to_owned();
        let (kept, lost) = (id(ONE), id(TWO));
        fs::remove_file(root.join(record_path(&lost))).unwrap();
        shipped_refused(root, &publish_reviewed(&plan), WAITS);
        sends_once(root, &kept, &name_of(root, &kept));
        shipped_refused(root, &publish_reviewed(&plan), CHANGED);
        let rest = shipped(root, PREVIEW);
        assert_eq!(rest["counts"]["inserts"], 1, "{rest}");
        assert_eq!(rest["counts"]["adopted"], 0, "{rest}");
        assert_eq!(rest["actions"][0]["relPath"], TWO);
        shipped(root, &publish_reviewed(&rest));
        let second = id(TWO);
        sends_once(root, &second, &name_of(root, &second));
        let done = shipped(root, PREVIEW);
        assert_eq!((&done["actions"], &done["held"]), (&json!([]), &json!({})));
    }

    // Each kind of calendar change has one kind of approval, for one call.
    #[test]
    fn only_the_approval_of_its_plan_sends_a_calendar_change() {
        type Break = (&'static str, fn(&Path, &str));
        fn edit(root: &Path, id: &str, change: impl FnOnce(&mut Value)) {
            let mut record = get(root, &record_path(id));
            change(&mut record);
            save(root, &record_path(id), &record);
        }
        const INSERT: &str = "calendar insert";
        const PATCH: &str = "calendar patch";
        const DELETE: &str = "calendar delete";
        let breaks: [(&[&str], Break); 13] = [
            (
                &[INSERT, PATCH, DELETE],
                ("no approval", |root, id| {
                    edit(root, id, |r| {
                        r.as_object_mut().unwrap().remove("sendApproval");
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("an old approval", |root, id| {
                    let then = chrono::Utc::now() - chrono::Duration::minutes(61);
                    edit(root, id, |r| {
                        r["sendApproval"]["approvedAt"] = json!(then.to_rfc3339())
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("another intent", |root, id| {
                    edit(root, id, |r| {
                        r["sendApproval"]["intent"] = json!("0".repeat(64))
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("the approval of a person", |root, id| {
                    edit(root, id, |r| {
                        r["sendApproval"].as_object_mut().unwrap().remove("plan");
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("an empty plan", |root, id| {
                    edit(root, id, |r| r["sendApproval"]["plan"] = json!(""));
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("no fingerprint", |root, id| {
                    edit(root, id, |r| {
                        r["sendApproval"]["plan"] = json!("F".repeat(64))
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("an interrupted call", |root, id| {
                    edit(root, id, |r| {
                        r["status"] = json!("syncing");
                        r["attempts"] = json!(1);
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("an unknown outcome", |root, id| {
                    edit(root, id, |r| {
                        r["status"] = json!("syncing");
                        r["attempts"] = json!(1);
                        r["lastError"] = json!(UNRECOGNIZED);
                    });
                }),
            ),
            (
                &[INSERT, PATCH, DELETE],
                ("a refused call", |root, id| {
                    edit(root, id, |r| {
                        r["status"] = json!("retryNeeded");
                        r["attempts"] = json!(1);
                        r["lastError"] = json!("simulated failure");
                    });
                }),
            ),
            (
                &[INSERT],
                ("prepared", |root, id| {
                    edit(root, id, |r| {
                        r["status"] = json!("prepared");
                        r["attempts"] = json!(1);
                    });
                }),
            ),
            (
                &[PATCH],
                ("no entry any more", |root, _| {
                    save(root, LEDGER, &json!({"schema":1,"events":{}}));
                }),
            ),
            // The plan that gave this an approval had no such change.
            (&["calendar unbound"], ("nothing", |_, _| {})),
            (
                &[INSERT, PATCH, "calendar unbound", DELETE],
                ("the desktop app", |root, id| {
                    edit(root, id, |r| r["webActionId"] = json!(WEB));
                }),
            ),
        ];
        for op in [INSERT, PATCH, "calendar unbound", DELETE] {
            let stub = Stub::new();
            let (template, id) = callable(op, &stub);
            for (_, (what, damage)) in breaks.iter().filter(|(ops, _)| ops.contains(&op)) {
                let (_outer, root) = copy(template.path());
                put_plan_approval(&root, &id);
                damage(&root, &id);
                let record = get(&root, &record_path(&id));
                let unknown = record["status"] == "syncing";
                let why = if record["webActionId"].is_null() {
                    calendar_hold(&root, &id, unknown)
                } else {
                    "webActionId".into()
                };
                stays(&root, &id, &why);
                let plan = shipped(&root, PREVIEW);
                assert!(plan["held"][&id].is_string(), "{op}, {what}: {plan}");
                if !record["webActionId"].is_null() {
                    continue;
                }
                // No approval of a person takes the place of the one of a plan.
                if *what == "no entry any more" {
                    let args = approve_args(&root, &id, &[]);
                    let args: Vec<_> = args.iter().map(String::as_str).collect();
                    shipped_refused(&root, &args, "a reviewed plan queued it");
                }
                // What the call may have done is confirmed or given up.
                if unknown {
                    let remote = if op == INSERT { FOUND } else { SENT };
                    let (_outer, root) = copy(&root);
                    settles(&root, &id, remote).unwrap();
                }
                ends(&root, &id, true);
            }
        }
    }

    // No call was made yet, so nothing is held and there is nothing to confirm.
    #[test]
    fn an_approved_calendar_change_is_not_called_held() {
        for op in ["calendar insert", "calendar patch", "calendar unbound"] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            if op == "calendar unbound" {
                put_approval(root, &id);
            } else {
                put_plan_approval(root, &id);
            }
            let name = name_of(root, &id);
            let intent = name.split_once('=').unwrap().1;
            let confirm = ["google", "confirm", "--intent", intent, "--remote-id=item"];
            let confirm = [&confirm[..], &[id.as_str()]].concat();
            let retry: &[&str] = &["google", "retry", &id];
            for (args, what) in [
                (&confirm[..], "cannot be confirmed"),
                (retry, "was not released"),
            ] {
                let why = format!(
                    "atask: record {id} {what}, because it has an approval that no call has used yet, so nothing was changed. google drain --dry-run -- {name} shows"
                );
                shipped_refused(root, args, &why);
            }
            sends_once(root, &id, &name);
        }
    }

    // While the ledger gives a note to two events, a receipt moves neither away.
    #[test]
    fn a_receipt_takes_no_event_from_a_note_with_two() {
        let stub = Stub::new();
        let (tmp, id) = callable("calendar patch", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(root, &record_path(&id), &record);
        confirm(root, &id, SENT).unwrap();
        fs::rename(root.join(ONE), root.join(TWO)).unwrap();
        // The event alone follows its note.
        let (_outer, alone) = copy(root);
        let name = name_of(root, &id);
        let settle = [SETTLE_ONLY, &["--", &name]].concat();
        assert_eq!(shipped(&alone, &settle)["synced"], json!([id]));
        assert_eq!(get(&alone, LEDGER)["events"][SENT]["relPath"], TWO);
        let mut ledger = get(root, LEDGER);
        ledger["events"]["evt-rival"] = ledger["events"][SENT].clone();
        save(root, LEDGER, &ledger);
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
        let why = report["held"][&id].as_str().unwrap();
        assert!(why.contains("one event at most"), "{why}");
        assert_eq!(get(root, LEDGER), ledger);
        // Back at its path it takes nothing away.
        fs::rename(root.join(TWO), root.join(ONE)).unwrap();
        let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
        assert_eq!(report["synced"], json!([id]), "{report}");
    }

    // A person reviewed values, so a call sends those of the note as it is only
    // while they are the same.
    #[test]
    fn a_planned_change_goes_only_with_the_reviewed_values() {
        const OTHER: &str = "no longer gives the values that were reviewed";
        for op in ["calendar insert", "calendar patch"] {
            let stub = Stub::new();
            let (template, id) = callable(op, &stub);
            put_plan_approval(template.path(), &id);
            for (from, to, why) in [
                ("title: ", "title: Later ", OTHER),
                ("T10:00:00Z", "T11:00:00Z", OTHER),
                (
                    "calendarStart: ",
                    "calendarEnd: '2026-07-21T12:30:00Z'\ncalendarStart: ",
                    OTHER,
                ),
                ("'2026-07-21T10:00:00Z'", "'2026-07-21'", OTHER),
                ("calendarStart: '2026-07-21T10:00:00Z'\n", "", OTHER),
                ("title: ", "status: cancelled\ntitle: ", "is cancelled"),
                // What the event does not show is no other value.
                ("title: ", "owner: someone\ntitle: ", ""),
            ] {
                let (_outer, root) = copy(template.path());
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                assert!(note.contains(from), "{note}");
                put(&root, ONE, &note.replacen(from, to, 1));
                if why.is_empty() {
                    sends_once(&root, &id, &name_of(&root, &id));
                    continue;
                }
                stays(&root, &id, why);
                let held = shipped(&root, VIEW)["records"][0]["reason"].clone();
                assert!(held.as_str().unwrap().contains("Ending a record"), "{held}");
                ends(&root, &id, op == "calendar patch");
            }
        }
    }

    // Its receipt would wait for every note, so its call does too.
    #[test]
    fn a_planned_change_waits_until_every_note_can_be_read() {
        for op in ["calendar insert", "calendar patch"] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            put_plan_approval(root, &id);
            put(root, ".maruignore", TWO);
            put(root, TWO, "---\ntitle: [\n---\n");
            stays(root, &id, "Repair the frontmatter in");
            let name = name_of(root, &id);
            let report = viewed_drain(root, &[&name]);
            assert!(report["held"][&id].is_string(), "{op}: {report}");
            put(root, TWO, TIMED);
            sends_once(root, &id, &name);
        }
    }

    // The ID that the record saved is the key of another calendar by now, and the
    // ledger was replaced by one that has the event there.
    #[test]
    fn a_planned_update_goes_only_to_the_calendar_that_was_reviewed() {
        let stub = Stub::new();
        let (tmp, id) = callable("calendar patch", &stub);
        let root = tmp.path();
        put_plan_approval(root, &id);
        let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
        put(root, "workspace.config.yaml", &renamed(&config));
        let mut ledger = get(root, LEDGER);
        for entry in ledger["events"].as_object_mut().unwrap().values_mut() {
            entry["calendarId"] = json!("other@calendar.example.invalid");
        }
        save(root, LEDGER, &ledger);
        stays(root, &id, "names its calendar by the key");
        ends(root, &id, true);
    }

    // No plan queues such an update, but the file can be from an older version or
    // can have changed since. Its receipt says what the call did.
    #[test]
    fn a_planned_update_goes_only_to_an_id_that_google_can_have() {
        const SPACED: &str = "evt with a space";
        let stub = Stub::new();
        let (tmp, id) = callable("calendar patch", &stub);
        let root = tmp.path();
        for file in [ONE, LEDGER, RECEIPTS, &record_path(&id)] {
            let text = fs::read_to_string(root.join(file)).unwrap();
            put(root, file, &text.replace(SENT, SPACED));
        }
        assert_eq!(get(root, LEDGER)["events"][SPACED]["relPath"], ONE);
        put_plan_approval(root, &id);
        let (_outer, settled) = copy(root);
        const WHY: &str = "cannot be a Google ID";
        stays(root, &id, WHY);
        let calls = call_count(root);
        let report = viewed_drain(root, &[&name_of(root, &id)]);
        let why = report["held"][&id].as_str().unwrap();
        assert!(why.contains(WHY), "{report}");
        for done in ["synced", "failed"] {
            assert!(!report[done].to_string().contains(&id), "{report}");
        }
        assert_eq!(call_count(root), calls);
        ends(root, &id, true);

        let mut record = get(&settled, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(&settled, &record_path(&id), &record);
        leave_receipt(&settled, &id, SPACED);
        let calls = call_count(&settled);
        let named = name_of(&settled, &id);
        let settle = [SETTLE_ONLY, &["--", &named]].concat();
        assert_eq!(shipped(&settled, &settle)["synced"], json!([id]));
        assert_eq!(call_count(&settled), calls);
    }

    // Issue #59: the one calendar change that `google approve` takes. The ledger
    // has its event only from the receipt of the call.
    #[test]
    fn an_approved_update_without_a_ledger_entry_is_sent_once() {
        let stub = Stub::new();
        let (template, id) = unbound(&stub);
        for (status, attempts, error) in [
            ("ready", 0, Value::Null),
            ("retryNeeded", 1, Value::Null),
            ("retryNeeded", 1, json!(MARKERS[2])),
            ("authBlocked", 1, json!(GONE)),
            ("authBlocked", 1, json!(MARKERS[0])),
            ("authBlocked", 1, json!(UNRECOGNIZED)),
            ("syncing", 1, Value::Null),
        ] {
            for by_key in [false, true] {
                let at = format!("{status}, {error}, {by_key}");
                let (_outer, root) = copy(template.path());
                let root = root.as_path();
                if by_key {
                    // The saved ID is a key of another calendar by now.
                    let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
                    put(root, "workspace.config.yaml", &renamed(&config));
                }
                let mut record = get(root, &record_path(&id));
                record["status"] = json!(status);
                record["attempts"] = json!(attempts);
                record["lastError"] = error.clone();
                save(root, &record_path(&id), &record);
                stays(root, &id, SAVED_EVENT);
                if by_key {
                    for options in [&[][..], &["--not-applied"]] {
                        not_approved(root, &id, options, "names its calendar by the key");
                    }
                    continue;
                }
                let note = fs::read(root.join(ONE)).unwrap();
                let ledger = fs::read(root.join(LEDGER)).unwrap();

                let why = "only a task change takes a word";
                not_approved(root, &id, &["--not-applied"], why);
                assert_eq!(get(root, &record_path(&id)), record, "{at}");
                let name = approved(root, &id, &[]);
                assert_eq!(fs::read(root.join(LEDGER)).unwrap(), ledger, "{at}");
                let view = shipped(root, &[VIEW, &["--", &name]].concat());
                assert_eq!(view["records"][0]["outcome"], "send", "{at}: {view}");
                sends_once(root, &id, &name);
                let call = stub.calls().pop().unwrap();
                let calendar = format!("\"calendarId\":\"{DEFAULT}\"");
                assert!(call.contains(&calendar), "{at}: {call}");
                assert!(call.contains(&json!(SENT).to_string()), "{at}: {call}");
                let entry = &get(root, LEDGER)["events"][SENT];
                assert_eq!(entry["calendarId"], DEFAULT, "{at}");
                assert_eq!(entry["relPath"], ONE, "{at}");
                assert_eq!(entry["payload"], record["calendar"], "{at}");
                assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT, "{at}");
                assert_eq!(fs::read(root.join(ONE)).unwrap(), note, "{at}");
            }
        }
    }

    // The usual origin of such a record: the program that made the event could
    // not write the link into the note. The person adds it after the comparison.
    #[test]
    fn an_update_whose_note_has_no_link_yet_is_sent_after_the_person_added_it() {
        let stub = Stub::new();
        let (template, id) = unbound(&stub);
        let template = template.path();
        let note = fs::read_to_string(template.join(ONE)).unwrap();
        let bare: String = (note.split_inclusive('\n'))
            .filter(|line| !line.starts_with("calendarEventId:"))
            .collect();
        assert_ne!(bare, note);
        put(template, ONE, &bare);
        let mut record = get(template, &record_path(&id));
        record["status"] = json!("retryNeeded");
        record["attempts"] = json!(1);
        record["lastError"] = json!("write_back_failed: interrupted binding");
        save(template, &record_path(&id), &record);
        for rival in [false, true] {
            let (_outer, root) = copy(template);
            let root = root.as_path();
            let why = if rival {
                let entry =
                    json!({"calendarId":DEFAULT,"relPath":ONE,"payload":record["calendar"]});
                save(
                    root,
                    LEDGER,
                    &json!({"schema":1,"events":{"evt-rival":entry}}),
                );
                "already has event \"evt-rival\""
            } else {
                "no live backref"
            };
            // No text asks for the link: atask cannot know whose event it is.
            let refused = |options: &[&str]| {
                let args = approve_args(root, &id, options);
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                let text = refusal(root, &args);
                assert!(text.contains(why), "{text}");
                assert_eq!(text.contains("no live backref"), !rival, "{text}");
                for step in [
                    "Restore",
                    "add the",
                    "Add the",
                    "link it",
                    "calendarEventId",
                ] {
                    assert!(!text.contains(step), "{step}: {text}");
                }
            };
            refused(&[]);
            refused(&["--not-applied"]);
            stays(root, &id, SAVED_EVENT);
            put(root, ONE, &note);
            if rival {
                refused(&[]);
                continue;
            }
            let name = approved(root, &id, &[]);
            sends_once(root, &id, &name);
            assert_eq!(get(root, LEDGER)["events"][SENT]["relPath"], ONE);
            assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), note);
        }
    }

    // An execution claim on the note comes before each of these reasons, also
    // when the event is linked by another note than the queued one.
    #[test]
    fn a_claim_comes_before_what_an_update_without_a_ledger_entry_needs() {
        let stub = Stub::new();
        let (template, id) = unbound(&stub);
        let template = template.path();
        let before = get(template, &record_path(&id));
        let name = approved(template, &id, &[]);
        let note = fs::read_to_string(template.join(ONE)).unwrap();
        let claimed = |text: &str| text.replacen("---\n", "---\ntaskId: t1\n", 1);
        let all_day = note.replace("'2026-07-21T10:00:00Z'", "'2026-07-21'");
        assert_ne!(all_day, note);
        // The notes at ONE and TWO, and which of them has the claim.
        let cases = [
            ("as it is", Some(claimed(&note)), None, ONE),
            ("all day", Some(claimed(&all_day)), None, ONE),
            ("no link", Some(claimed(TIMED)), None, ONE),
            ("moved", None, Some(claimed(&note)), TWO),
            (
                "moved, claim at the old path",
                None,
                Some(claimed(&note)),
                ONE,
            ),
            ("two notes", Some(note.clone()), Some(claimed(&note)), TWO),
            ("two notes", Some(claimed(&note)), Some(note.clone()), ONE),
        ];
        for (what, one, two, at) in cases {
            for (lifecycle, approval) in [
                ("active", true),
                ("released", true),
                ("active", false),
                ("released", false),
            ] {
                let (_outer, root) = copy(template);
                let root = root.as_path();
                for (path, text) in [(ONE, &one), (TWO, &two)] {
                    match text {
                        Some(text) => put(root, path, text),
                        None => _ = fs::remove_file(root.join(path)),
                    }
                }
                let claim = json!({"taskId":"t1","taskPath":at,"lifecycle":lifecycle});
                save(root, ".maru/task-execution/t1.json", &claim);
                if !approval {
                    save(root, &record_path(&id), &before);
                    not_approved(root, &id, &[], "execution claim");
                }
                stays(root, &id, "execution claim");
                let view = shipped(root, &[VIEW, &["--", &name]].concat());
                let reason = view["records"][0]["reason"].as_str().unwrap();
                for step in [
                    "put it back",
                    "Restore a time",
                    "Reconcile",
                    "google approve",
                ] {
                    assert!(!reason.contains(step), "{what}, {step}: {reason}");
                }
                let preview = shipped(root, PREVIEW);
                assert_eq!(preview["held"][&id], reason, "{what}: {preview}");
            }
        }
        sends_once(template, &id, &name);
    }

    // The plan never shows a second change for the note. It leads to the view,
    // whatever that says about the record.
    #[test]
    fn a_plan_points_to_the_view_for_an_update_without_a_ledger_entry() {
        let stub = Stub::new();
        let (template, id) = unbound(&stub);
        let template = template.path();
        let name = name_of(template, &id);
        let view = |root: &Path| {
            let view = shipped(root, &[VIEW, &["--", &name]].concat());
            view["records"][0].clone()
        };
        let planned = |root: &Path| {
            let preview = shipped(root, PREVIEW);
            assert_eq!(preview["held"], json!({(&id):pointer(&id)}), "{preview}");
            let actions = preview["actions"].as_array().unwrap();
            let waits = |action: &Value| action["action"] == "pending";
            assert!(
                !actions.is_empty() && actions.iter().all(waits),
                "{preview}"
            );
        };
        assert_eq!(view(template)["outcome"], "hold");
        planned(template);
        approved(template, &id, &[]);
        assert_eq!(view(template)["outcome"], "send");
        planned(template);
        let (_outer, root) = copy(template);
        fs::rename(root.join(ONE), root.join(TWO)).unwrap();
        let row = view(&root);
        assert_eq!(row["outcome"], "hold");
        let why = row["reason"].as_str().unwrap();
        assert!(why.contains("is linked by the note at"), "{why}");
        planned(&root);
        sends_once(template, &id, &name);
        let preview = shipped(template, PREVIEW);
        assert_eq!(preview["held"], json!({}), "{preview}");
        assert_eq!(preview["actions"], json!([]), "{preview}");
    }

    // The call was made and nothing after it was written.
    #[test]
    fn a_receipt_of_an_update_without_a_ledger_entry_settles_it() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        save(root, &record_path(&id), &record);
        leave_receipt(root, &id, SENT);
        let calls = call_count(root);
        let named = name_of(root, &id);
        let settle = [SETTLE_ONLY, &["--", &named]].concat();
        assert_eq!(shipped(root, &settle)["synced"], json!([id]));
        assert_eq!(call_count(root), calls);
        assert_eq!(get(root, LEDGER)["events"][SENT]["relPath"], ONE);
    }

    // The same conditions before the approval and, with the ledger and the notes
    // as they are then, before the call.
    #[test]
    fn an_update_without_a_ledger_entry_is_checked_again_before_its_call() {
        const EARLIER: &str = "earlier@calendar.example.invalid";
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let template = tmp.path();
        let before = get(template, &record_path(&id));
        let name = approved(template, &id, &[]);
        let queued = before["calendar"].clone();
        let entry = |event: &str, calendar: &str| {
            let entry = json!({"calendarId":calendar,"relPath":ONE,"payload":queued});
            json!({"schema":1,"events":{(event):entry}}).to_string()
        };
        let note = fs::read_to_string(template.join(ONE)).unwrap();
        let time = "'2026-07-21T10:00:00Z'";
        assert!(note.contains(time), "{note}");
        let with = |line: &str| note.replacen("---\n", &format!("---\n{line}\n"), 1);
        let foreign: String = (note.split_inclusive('\n'))
            .map(|line| match line.starts_with("calendarId:") {
                true => "calendarId: other\n",
                false => line,
            })
            .collect();
        assert_ne!(foreign, note);
        let bound = "the ledger has its event";
        let table: [(&str, &str, Option<String>, &str); 14] = [
            ("an entry", LEDGER, Some(entry(SENT, DEFAULT)), bound),
            ("a foreign entry", LEDGER, Some(entry(SENT, EARLIER)), bound),
            (
                "another event",
                LEDGER,
                Some(entry("evt-rival", DEFAULT)),
                "already has event \"evt-rival\"",
            ),
            (
                "another event elsewhere",
                LEDGER,
                Some(entry("evt-rival", EARLIER)),
                EARLIER,
            ),
            ("two notes", TWO, Some(note.clone()), "duplicate backref"),
            ("no note", ONE, None, ""),
            ("no link", ONE, Some(TIMED.into()), "no live backref"),
            (
                "the link of another event",
                ONE,
                Some(linked(TIMED, "evt-new")),
                "no live backref",
            ),
            (
                "all day",
                ONE,
                Some(note.replace(time, "'2026-07-21'")),
                "all-day note",
            ),
            (
                "cancelled",
                ONE,
                Some(with("status: cancelled")),
                "is inactive",
            ),
            (
                "another calendar",
                ONE,
                Some(foreign.clone()),
                "the note names \"other\", and the change is for \"team@calendar.example.invalid\"",
            ),
            (
                "a second note on another calendar",
                TWO,
                Some(foreign.clone()),
                "the note names \"other\", and the change is for \"team@calendar.example.invalid\"",
            ),
            (
                "an unreadable note",
                TWO,
                Some("---\ntitle: [\n---\n".into()),
                TWO,
            ),
            (
                "a moved note",
                TWO,
                Some(note.clone()),
                "is linked by the note at",
            ),
        ];
        for (what, file, text, why) in table {
            for asked in [false, true] {
                let (_outer, root) = copy(template);
                let root = root.as_path();
                if asked {
                    save(root, &record_path(&id), &before);
                }
                match &text {
                    Some(text) => put(root, file, text),
                    None => fs::remove_file(root.join(file)).unwrap(),
                }
                if what == "a moved note" {
                    fs::remove_file(root.join(ONE)).unwrap();
                }
                if asked {
                    for options in [&[][..], &["--not-applied"]] {
                        not_approved(root, &id, options, why);
                    }
                    continue;
                }
                let hold = if why == bound { SAVED_EVENT } else { why };
                stays(root, &id, hold);
                let view = shipped(root, &[VIEW, &["--", &name]].concat());
                let reason = view["records"][0]["reason"].as_str().unwrap();
                assert!(reason.contains("Ending a record"), "{what}: {reason}");
                assert!(!reason.contains("link it on"), "{what}: {reason}");
                ends(root, &id, true);
            }
        }
        // No other reason of a note that comes first hides the calendar of the
        // second one.
        for first in [
            note.replace(time, "'2026-07-21'"),
            with("status: cancelled"),
        ] {
            let (_outer, root) = copy(template);
            put(&root, ONE, &first);
            put(&root, TWO, &foreign);
            let why = "the note names \"other\", and the change is for";
            stays(&root, &id, why);
            save(&root, &record_path(&id), &before);
            not_approved(&root, &id, &[], why);
        }
        // Each note and its calendar, not only those of the first one.
        let (_outer, root) = copy(template);
        let calendar = "calendarId: other";
        assert!(foreign.contains(calendar), "{foreign}");
        put(&root, ONE, &foreign);
        put(&root, TWO, &foreign.replace(calendar, "calendarId: third"));
        let whys = [(ONE, "other"), (TWO, "third")].map(|(path, on)| {
            format!("at {path:?} targets another calendar: the note names {on:?}")
        });
        for why in &whys {
            stays(&root, &id, why);
        }
        save(&root, &record_path(&id), &before);
        for why in &whys {
            not_approved(&root, &id, &[], why);
        }
        // Neither does another event of the path.
        let (_outer, root) = copy(template);
        put(&root, ONE, &foreign);
        put(&root, LEDGER, &entry("evt-rival", EARLIER));
        let whys = [
            "already has event \"evt-rival\"",
            "the note names \"other\"",
        ];
        for why in whys {
            stays(&root, &id, why);
        }
        save(&root, &record_path(&id), &before);
        for why in whys {
            not_approved(&root, &id, &[], why);
        }
        // An older file can hold an ID that no call can name.
        let (odd, held) = pending("calendar unbound", &stub);
        let why = "cannot be a Google ID";
        not_approved(odd.path(), &held, &[], why);
        put_approval(odd.path(), &held);
        stays(odd.path(), &held, why);
        // Both calendars, so that the person sees which one is meant.
        let (_outer, root) = copy(template);
        save(&root, &record_path(&id), &before);
        put(&root, LEDGER, &entry(SENT, EARLIER));
        let why =
            format!("on calendar \"{EARLIER}\", and the record is for calendar \"{DEFAULT}\"");
        not_approved(&root, &id, &[], &why);
        // An approval is for exactly this change, and for an hour.
        for (field, value) in [
            ("summary", json!("Another title")),
            ("startIso", json!("2026-07-22T10:00:00Z")),
        ] {
            let (_outer, root) = copy(template);
            let mut record = get(&root, &record_path(&id));
            assert!(record["calendar"][field].is_string(), "{record}");
            record["calendar"][field] = value;
            save(&root, &record_path(&id), &record);
            stays(&root, &id, SAVED_EVENT);
        }
        let (_outer, root) = copy(template);
        let mut record = get(&root, &record_path(&id));
        let old = chrono::Utc::now() - chrono::Duration::minutes(61);
        record["sendApproval"]["approvedAt"] = json!(old.to_rfc3339());
        save(&root, &record_path(&id), &record);
        stays(&root, &id, SAVED_EVENT);
        // The record of a web action belongs to the desktop.
        let (_outer, root) = copy(template);
        let mut record = get(&root, &record_path(&id));
        record["webActionId"] = json!("web-1");
        save(&root, &record_path(&id), &record);
        put_approval(&root, &id);
        stays(&root, &id, "");
        not_approved(&root, &id, &[], "");
        // Nothing of this changed the approval itself.
        sends_once(template, &id, &name);
    }

    // Another program does not wait for atask. What it writes during the call
    // stays, and the receipt settles once both can be written.
    #[test]
    fn what_another_program_writes_during_the_call_is_kept() {
        for file in [LEDGER, ONE] {
            let stub = Stub::new();
            let (tmp, id) = unbound(&stub);
            let root = tmp.path();
            let name = approved(root, &id, &[]);
            let payload = &get(root, &record_path(&id))["calendar"];
            let newer = if file == LEDGER {
                let entry = json!({"calendarId":DEFAULT,"relPath":TWO,"payload":payload});
                json!({"schema":1,"events":{"evt-two":entry}}).to_string()
            } else {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                format!("{note}written by another program\n")
            };
            for (name, text) in [
                ("say", json!({"id":SENT}).to_string()),
                ("note", newer.clone()),
                ("path", root.join(file).to_str().unwrap().to_owned()),
            ] {
                fs::write(stub.dir.path().join(name), text).unwrap();
            }
            let ledger = fs::read_to_string(root.join(LEDGER)).unwrap();
            stub.mode("meanwhile");
            let calls = call_count(root);
            let drain = [DRAIN, &["--", &name]].concat();
            let report = shipped(root, &drain);
            assert_eq!(call_count(root), calls + 1, "{file}: {report}");
            assert_eq!(report["synced"], json!([]), "{file}: {report}");
            assert_eq!(fs::read_to_string(root.join(file)).unwrap(), newer);
            if file != LEDGER {
                assert_eq!(fs::read_to_string(root.join(LEDGER)).unwrap(), ledger);
            }
            assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT);
            let settle = [SETTLE_ONLY, &["--", &name]].concat();
            assert_eq!(shipped(root, &settle)["synced"], json!([id]), "{file}");
            assert_eq!(call_count(root), calls + 1, "{file}");
            let events = &get(root, LEDGER)["events"];
            assert_eq!(events[SENT]["relPath"], ONE, "{file}");
            assert_eq!(events["evt-two"].is_object(), file == LEDGER);
        }
    }

    // A second event of the note, on whatever calendar, holds the receipt too.
    // The person decides which one is right, and the ledger stays as it is.
    #[test]
    fn a_receipt_is_no_reason_to_give_a_note_a_second_event() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        let payload = &get(root, &record_path(&id))["calendar"];
        let elsewhere = "earlier@calendar.example.invalid";
        let entry = json!({"calendarId":elsewhere,"relPath":ONE,"payload":payload});
        let newer = json!({"schema":1,"events":{"evt-rival":entry}}).to_string();
        for (name, text) in [
            ("say", json!({"id":SENT}).to_string()),
            ("note", newer.clone()),
            ("path", root.join(LEDGER).to_str().unwrap().to_owned()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        stub.mode("meanwhile");
        shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT);
        for file in [ONE, TWO] {
            if file == TWO {
                // The note moved after its call, and the event with it.
                fs::rename(root.join(ONE), root.join(TWO)).unwrap();
                put(root, LEDGER, &newer.replace(ONE, TWO));
            }
            let ledger = fs::read(root.join(LEDGER)).unwrap();
            let report = viewed_drain(root, &[&name]);
            let why = report["held"][&id].as_str().unwrap();
            for part in ["\"evt-rival\"", elsewhere, "until the person has decided"] {
                assert!(why.contains(part), "{file}, {part}: {why}");
            }
            assert_eq!(fs::read(root.join(LEDGER)).unwrap(), ledger, "{file}");
        }
        // The same if another program gave the event its entry meanwhile.
        let mut both = get(root, LEDGER);
        both["events"][SENT] = json!({"calendarId":DEFAULT,"relPath":ONE,"payload":payload});
        save(root, LEDGER, &both);
        let report = viewed_drain(root, &[&name]);
        let why = report["held"][&id].as_str().unwrap();
        assert!(why.contains(elsewhere), "{why}");
        assert_eq!(get(root, LEDGER), both);
        // One refusal names every event that the note has.
        both["events"].as_object_mut().unwrap().remove(SENT);
        both["events"]["evt-two"] = json!({"calendarId":DEFAULT,"relPath":TWO,"payload":payload});
        save(root, LEDGER, &both);
        let report = viewed_drain(root, &[&name]);
        let why = report["held"][&id].as_str().unwrap();
        for part in ["\"evt-rival\"", elsewhere, "\"evt-two\"", DEFAULT, SENT] {
            assert!(why.contains(part), "{part}: {why}");
        }
        // The note has the event already, so the receipt adds none.
        both["events"][SENT] = json!({"calendarId":DEFAULT,"relPath":TWO,"payload":payload});
        save(root, LEDGER, &both);
        {
            let (_outer, root) = copy(root);
            let root = root.as_path();
            assert_eq!(viewed_drain(root, &[&name])["synced"], json!([id]));
            let events = &get(root, LEDGER)["events"];
            for event in ["evt-rival", "evt-two"] {
                assert_eq!(events[event], both["events"][event]);
            }
        }
        put(root, LEDGER, r#"{"schema":1,"events":{}}"#);
        assert_eq!(viewed_drain(root, &[&name])["synced"], json!([id]));
        assert_eq!(get(root, LEDGER)["events"][SENT]["relPath"], TWO);
    }

    // The note of a receipt moved. The events of both its paths count, also if
    // the ledger has no entry that tells where the event was, and one reason
    // names them all.
    #[test]
    fn a_receipt_of_a_moved_note_is_held_by_the_events_of_both_paths() {
        const FILE: &str = ".maru/task-execution/t1.json";
        let elsewhere = "earlier@calendar.example.invalid";
        for (op, bound) in [
            ("calendar unbound", false),
            ("calendar insert", false),
            ("calendar unbound", true),
        ] {
            for others in [&[ONE][..], &[TWO], &[ONE, TWO]] {
                let case = format!("{op}, {bound}, {others:?}");
                let stub = Stub::new();
                let (tmp, id) = callable(op, &stub);
                let root = tmp.path();
                let name = name_of(root, &id);
                leave_receipt(root, &id, SENT);
                let payload = get(root, &record_path(&id))["calendar"].clone();
                let entry = |on: &str, path: &str| json!({"calendarId":on,"relPath":path,"payload":payload});
                let mut ledger = json!({"schema":1,"events":{}});
                if bound {
                    ledger["events"][SENT] = entry(DEFAULT, ONE);
                }
                let alone = ledger.clone();
                let rival = |path: &str| match path {
                    ONE => ("evt-one", elsewhere),
                    _ => ("evt-two", DEFAULT),
                };
                for path in others {
                    let (event, on) = rival(path);
                    ledger["events"][event] = entry(on, path);
                }
                save(root, LEDGER, &ledger);
                let mut note = fs::read_to_string(root.join(ONE)).unwrap();
                if op == "calendar insert" {
                    note = linked(&note, SENT);
                }
                put(root, TWO, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
                fs::remove_file(root.join(ONE)).unwrap();

                let report = viewed(root, SETTLE_ONLY, &[&name]);
                let why = report["held"][&id].as_str().unwrap_or_default();
                assert!(why.contains("one event at most"), "{case}: {report}");
                for path in [ONE, TWO] {
                    let (event, on) = rival(path);
                    let named =
                        format!("note {path:?} already has event {event:?} on calendar {on:?}");
                    let times = usize::from(others.contains(&path));
                    assert_eq!(why.matches(&named).count(), times, "{case}: {why}");
                    assert_eq!(why.matches(event).count(), times, "{case}: {why}");
                }
                assert_eq!(ok(root, PREVIEW)["held"][&id], why, "{case}");
                // The note is at its new path only, and so is a claim on it.
                let claim = json!({"taskId":"t1","taskPath":TWO,"lifecycle":"active"});
                save(root, FILE, &claim);
                held(root, &id, "execution claim");
                fs::remove_file(root.join(FILE)).unwrap();
                assert_eq!(get(root, LEDGER), ledger, "{case}");

                // Back at its earlier path only the receipt of an event that the
                // ledger has there settles beside another one.
                if others.contains(&ONE) {
                    let (_outer, root) = copy(root);
                    let root = root.as_path();
                    fs::rename(root.join(TWO), root.join(ONE)).unwrap();
                    let report = viewed(root, SETTLE_ONLY, &[&name]);
                    if bound {
                        assert_eq!(report["synced"], json!([id]), "{case}: {report}");
                    } else {
                        let why = report["held"][&id].as_str().unwrap_or_default();
                        assert!(why.contains("\"evt-one\""), "{case}: {report}");
                    }
                }
                save(root, LEDGER, &alone);
                let report = viewed(root, SETTLE_ONLY, &[&name]);
                assert_eq!(report["synced"], json!([id]), "{case}: {report}");
                assert_eq!(get(root, LEDGER)["events"][SENT]["relPath"], TWO);
                assert!(stub.calls().is_empty(), "{case}");
            }
        }
    }

    // A receipt makes new work wait only while its own insert is unfinished.
    #[test]
    fn a_new_note_waits_only_for_the_receipt_of_an_unfinished_insert() {
        for (op, action) in [
            ("calendar insert", "pending"),
            ("calendar unbound", "pending"),
            ("calendar update", "insert"),
            ("calendar delete", "insert"),
        ] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            put(root, TWO, TIMED);
            leave_receipt(root, &id, SENT);
            let plan = ok(root, PREVIEW);
            let mut rows = plan["actions"].as_array().unwrap().iter();
            let row = rows.find(|a| a["relPath"] == TWO).unwrap();
            assert_eq!(row["action"], action, "{op}: {plan}");
            assert!(stub.calls().is_empty(), "{op}");
        }
    }

    // A later insert repeats why the receipt before it does not settle, also
    // where only the later one is named and the view has no row for the first.
    #[test]
    fn an_insert_waits_with_the_reason_of_the_receipt_before_it() {
        const FILE: &str = ".maru/task-execution/t1.json";
        const THREE: &str = "tasks/active/three.md";
        // What the later insert shows, with both records named and then alone.
        fn waits(root: &Path, first: &str, case: &str) -> String {
            let names = [name_of(root, first), name_of(root, "later")];
            let both = viewed_drain(root, &[&names[0], &names[1]]);
            let why = both["held"][first].as_str().unwrap_or_default();
            let expected = format!("insert {first} remains unresolved. {why}");
            assert_eq!(both["held"]["later"], expected, "{case}");
            let alone = viewed_drain(root, &[&names[1]]);
            assert_eq!(alone["held"]["later"], expected, "{case}, alone");
            // The calendar preview gives a reason only for the receipt.
            if get(root, &record_path(first))["op"] == "calendarUpsert" {
                let held = &ok(root, PREVIEW)["held"];
                assert_eq!(held[first], why, "{case}, preview");
                assert_eq!(held["later"], pointer("later"), "{case}, preview");
            }
            why.to_owned()
        }
        // An approval of a plan, so that only the first record holds the later one.
        fn later(root: &Path, mut record: Value) {
            save(root, &record_path("later"), &record);
            let intent = name_of(root, "later").split_once('=').unwrap().1.to_owned();
            record["sendApproval"] = json!({"intent":intent,
                "approvedAt":chrono::Utc::now().to_rfc3339()});
            if record["op"] == "calendarUpsert" {
                record["sendApproval"]["plan"] = json!("f".repeat(64));
            }
            save(root, &record_path("later"), &record);
        }

        for op in ["calendar insert", "calendar unbound"] {
            for (at, others) in [
                (TWO, &[ONE][..]),
                (TWO, &[TWO]),
                (TWO, &[ONE, TWO]),
                (ONE, &[ONE]),
                // The note is gone.
                ("", &[]),
            ] {
                let case = format!("{op}, {at}, {others:?}");
                let stub = Stub::new();
                let (tmp, id) = callable(op, &stub);
                let root = tmp.path();
                leave_receipt(root, &id, SENT);
                let first = get(root, &record_path(&id));
                let mut ledger = json!({"schema":1,"events":{}});
                for path in others {
                    ledger["events"][format!("evt at {path}")] = json!({
                        "calendarId":DEFAULT,"relPath":path,"payload":first["calendar"]});
                }
                save(root, LEDGER, &ledger);
                let mut note = fs::read_to_string(root.join(ONE)).unwrap();
                if op == "calendar insert" {
                    note = linked(&note, SENT);
                }
                fs::remove_file(root.join(ONE)).unwrap();
                if !at.is_empty() {
                    put(root, at, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
                }
                put(root, THREE, TIMED);
                let mut record = insert_record(true, "later", THREE);
                record["calendarId"] = first["calendarId"].clone();
                later(root, record);

                let why = waits(root, &id, &case);
                if at.is_empty() {
                    assert!(why.contains("Restore the original note"), "{case}: {why}");
                    assert!(stub.calls().is_empty(), "{case}");
                    continue;
                }
                assert!(why.contains("one event at most"), "{case}: {why}");
                assert!(!why.contains("Put the note back"), "{case}: {why}");
                let claim = json!({"taskId":"t1","taskPath":at,"lifecycle":"active"});
                save(root, FILE, &claim);
                let why = waits(root, &id, &case);
                assert!(why.contains("execution claim"), "{case}: {why}");
                assert!(!why.contains("one event at most"), "{case}: {why}");
                fs::remove_file(root.join(FILE)).unwrap();

                let outcomes = || {
                    let view = shipped(root, VIEW);
                    let rows = view["records"].as_array().unwrap();
                    [id.as_str(), "later"].map(|id| {
                        let row = rows.iter().find(|r| r["id"] == id).unwrap();
                        row["outcome"].as_str().unwrap().to_owned()
                    })
                };
                // The receipt of an event that the ledger has holds no insert,
                // also where it is held itself.
                if op == "calendar unbound" {
                    ledger["events"][SENT] = json!({
                        "calendarId":DEFAULT,"relPath":ONE,"payload":first["calendar"]});
                    save(root, LEDGER, &ledger);
                    let own = if at == TWO { "hold" } else { "settle" };
                    assert_eq!(outcomes(), [own, "send"], "{case}");
                }

                // Without the other event the later one waits only where the
                // drain leaves the first out, and then shows how to settle it.
                save(root, LEDGER, &json!({"schema":1,"events":{}}));
                let report = viewed_drain(root, &[&name_of(root, "later")]);
                let why = report["held"]["later"].as_str().unwrap_or_default();
                let step = format!(
                    "insert {id} remains unresolved. Run google drain --dry-run --settle-only -- {},",
                    name_of(root, &id)
                );
                assert!(why.starts_with(&step), "{case}: {report}");
                assert_eq!(outcomes(), ["settle", "send"], "{case}");
                assert!(stub.calls().is_empty(), "{case}");
            }
        }

        // The same for a new task whose note got another ID.
        let stub = Stub::new();
        let plain = "---\ntitle: T\n---\n";
        let tmp = live(&json!({"notes":{(ONE):plain,(TWO):plain}}), &stub);
        let root = tmp.path();
        save(root, &record_path("a"), &insert_record(false, "a", ONE));
        leave_receipt(root, "a", "made");
        put(root, ONE, "---\ntitle: T\ngoogleTaskId: other\n---\n");
        later(root, insert_record(false, "later", TWO));
        let why = waits(root, "a", "task");
        assert!(why.contains("task relinked"), "{why}");
        assert!(stub.calls().is_empty());

        // A receipt that passes its checks and then cannot be written.
        for calendar in [true, false] {
            let stub = Stub::new();
            let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
            let root = tmp.path();
            let field = ["googleTaskId", "calendarEventId"][usize::from(calendar)];
            let mut first = insert_record(calendar, "a", ONE);
            let mut second = insert_record(calendar, "later", TWO);
            if calendar {
                first["calendarId"] = json!(DEFAULT);
                second["calendarId"] = json!(DEFAULT);
            }
            save(root, &record_path("a"), &first);
            leave_receipt(root, "a", "made");
            let note = TIMED.replacen("---\n", &format!("---\ntaskId: t1\n{field}: &no ''\n"), 1);
            put(root, ONE, &note);
            later(root, second);

            for (claimed, text) in [
                (false, "local settlement failed"),
                (true, "execution claim"),
            ] {
                if claimed {
                    let claim = json!({"taskId":"t1","taskPath":ONE,"lifecycle":"active"});
                    save(root, FILE, &claim);
                }
                let names = ["a", "later"].map(|id| name_of(root, id));
                let held = viewed_drain(root, &[&names[0], &names[1]])["held"].clone();
                let why = held["a"].as_str().unwrap();
                assert!(why.contains(text), "{field}: {held}");
                let expected = format!("insert a remains unresolved. {why}");
                assert_eq!(held["later"], expected, "{field}");
                if calendar {
                    let plan = &ok(root, PREVIEW)["held"];
                    assert_eq!(plan, &json!({"a":why,"later":pointer("later")}));
                }
                // A drain that leaves the receipt out does not try to write it.
                let alone = viewed_drain(root, &[&names[1]])["held"]["later"].clone();
                let step = ["google drain --dry-run --settle-only", text][usize::from(claimed)];
                assert!(alone.as_str().unwrap().contains(step), "{field}: {alone}");
            }
            assert!(stub.calls().is_empty());
        }
    }

    // Only the ID that the person gives tells where the note of an insert is now.
    // The event is at the path it left, and the claim is on the note.
    #[test]
    fn a_refused_confirmation_finds_the_claim_on_a_moved_note() {
        let stub = Stub::new();
        let (tmp, id) = pending("calendar insert", &stub);
        let root = tmp.path();
        let mut record = get(root, &record_path(&id));
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(MARKERS[0]);
        save(root, &record_path(&id), &record);
        let note = linked(TIMED, "evt-1").replacen("---\n", "---\ntaskId: t1\n", 1);
        put(root, TWO, &note);
        fs::remove_file(root.join(ONE)).unwrap();
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(ONE);
        save(root, LEDGER, &json!({"schema":1,"events":{"evt-2":entry}}));
        let refused = |why: &str| {
            let before = snapshot(root);
            let error = confirm(root, &id, "evt-1").unwrap_err();
            assert!(error.contains(why), "{error}");
            assert_eq!(snapshot(root), before);
            error
        };
        let why = refused("one event at most");
        assert!(why.contains(&format!("note {ONE:?} already has event \"evt-2\"")));
        let claim = json!({"taskId":"t1","taskPath":TWO,"lifecycle":"active"});
        save(root, ".maru/task-execution/t1.json", &claim);
        let why = refused("execution claim");
        assert!(!why.contains("one event at most"), "{why}");
        assert!(stub.calls().is_empty());
    }

    // The live plan queues no insert for a note whose event is on any calendar.
    #[test]
    fn a_live_plan_holds_an_insert_whose_note_has_an_event_elsewhere() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        let elsewhere = "earlier@calendar.example.invalid";
        let entry = json!({"calendarId":elsewhere,"relPath":ONE,"payload":{},
            "syncedAt":"2026-07-20T00:00:00Z"});
        save(
            root,
            LEDGER,
            &json!({"schema":1,"events":{"evt-rival":entry}}),
        );
        let plan = ok(root, PREVIEW);
        let why = plan["held"][format!("calendarInsert:{ONE}")].as_str();
        let why = why.unwrap_or_else(|| panic!("{plan}"));
        for part in ["\"evt-rival\"", elsewhere] {
            assert!(why.contains(part), "{part}: {why}");
        }
    }

    // Another program writes or removes the file of a record while its call runs.
    // Its own change stays, unless that would lose what the call may have done.
    #[test]
    fn a_record_file_that_changes_during_its_call_is_not_written_over() {
        const WRITE: &str = "cp \"$2\" \"$1\"";
        const REMOVE: &str = "rm \"$1\"";
        const REFUSED: &str = "; echo '{\"error\":{\"code\":400}}' >&2; exit 1";
        const UNKNOWN: &str = "; echo '{\"error\":{\"code\":500}}' >&2; exit 1";
        for calendar in [false, true] {
            let stub = Stub::new();
            let (tmp, id, name) = if calendar {
                let (tmp, id) = unbound(&stub);
                let name = approved(tmp.path(), &id, &[]);
                (tmp, id, name)
            } else {
                approved_insert("task insert", &stub)
            };
            let file = record_path(&id);
            let stale = get(tmp.path(), &file);
            let mut other = stale.clone();
            let field = if calendar { "calendar" } else { "payload" };
            other[field]["title"] = json!("Another change");
            // The same change after another attempt, with the approval in it.
            let mut newer = stale.clone();
            newer["status"] = json!("retryNeeded");
            newer["attempts"] = json!(7);
            newer["lastError"] = json!("a newer state");
            // The desktop app took the same change over.
            let mut web = stale.clone();
            web["webActionId"] = json!("a-web-action");
            // Another program writes the fields of the approval in its own order.
            let mut ordered = newer.clone();
            let approval = ordered["sendApproval"].as_object().unwrap();
            let turned: Vec<_> = approval.clone().into_iter().rev().collect();
            ordered["sendApproval"] = Value::Object(turned.into_iter().collect());
            assert_ne!(ordered.to_string(), newer.to_string());
            for (what, text) in [
                (WRITE, &stale),
                (WRITE, &web),
                (WRITE, &other),
                (WRITE, &newer),
                (WRITE, &ordered),
                (REMOVE, &stale),
            ] {
                for end in ["", REFUSED, UNKNOWN] {
                    let at = format!("{calendar}, {what}{end}, {}", text["attempts"]);
                    let at = format!("{at}, {}, {}", text == &other, text == &web);
                    let (_outer, root) = copy(tmp.path());
                    let root = root.as_path();
                    let made = if calendar { SENT } else { "made-1" };
                    let say = if end.is_empty() {
                        json!({"id":made}).to_string()
                    } else {
                        String::new()
                    };
                    for (name, text) in [
                        ("say", say),
                        ("note", text.to_string()),
                        ("path", root.join(&file).to_str().unwrap().to_owned()),
                        ("during", format!("{what}{end}")),
                    ] {
                        fs::write(stub.dir.path().join(name), text).unwrap();
                    }
                    stub.mode("during");
                    let calls = call_count(root);
                    let report = shipped(root, &[DRAIN, &["--", &name]].concat());
                    assert_eq!(call_count(root), calls + 1, "{at}: {report}");
                    let after = get(root, &file);
                    // A copy from before the call is no newer state, and a receipt
                    // settles any state of the same change.
                    let kept = text == &web
                        || text == &other && end != UNKNOWN
                        || text == &newer && end == REFUSED; // `ordered` is equal to it
                    let settled = end.is_empty() && !kept;
                    let synced = if settled { json!([id]) } else { json!([]) };
                    assert_eq!(report["synced"], synced, "{at}: {report}");
                    assert_eq!(after["status"] == "synced", settled, "{at}: {after}");
                    if kept {
                        let mut kept = text.clone();
                        if end == REFUSED && text != &web {
                            kept.as_object_mut().unwrap().remove("sendApproval");
                        }
                        assert_eq!(after, kept, "{at}");
                        assert_eq!(report["failed"], json!([]), "{at}: {report}");
                        let why = report["held"][&id].as_str().unwrap();
                        // "Sending one record" in docs/live-run.md goes by these words.
                        let kept = "changed while the call ran, so its new state was kept";
                        assert!(why.contains(kept), "{at}: {why}");
                        assert_eq!(why.contains("rejected"), end == REFUSED, "{at}: {why}");
                    } else {
                        // What is left is the result, and nothing allows a call.
                        assert!(after.get("sendApproval").is_none(), "{at}: {after}");
                        assert_ne!(after["lastError"], "a newer state", "{at}");
                        if text == &other {
                            let why = report["held"][&id].as_str().unwrap();
                            let gone = "was replaced by the record that was sent";
                            assert!(why.contains(gone), "{at}: {why}");
                        }
                        assert_eq!(after["lastError"].is_null(), end.is_empty(), "{at}");
                    }
                    if end.is_empty() {
                        let receipts = get(root, RECEIPTS);
                        assert_eq!(receipts["receipts"][&id]["result"], made, "{at}");
                    }
                    // Nothing is sent a second time.
                    stub.mode("say");
                    let now = name_of(root, &id);
                    let again = shipped(root, &[DRAIN, &["--", &now]].concat());
                    assert_eq!(call_count(root), calls + 1, "{at}: {again}");
                    assert_eq!(get(root, &file)["status"] == "synced", settled, "{at}");
                }
            }
        }
    }

    // The result cannot be settled at once either, so the receipt needs its
    // record back before that.
    #[test]
    fn a_record_file_that_goes_with_a_change_of_the_note_comes_back_for_its_receipt() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        let file = record_path(&id);
        let note = fs::read_to_string(root.join(ONE)).unwrap();
        let record = root.join(&file);
        for (name, text) in [
            ("say", json!({"id":SENT}).to_string()),
            ("note", note.replacen("title:", "tags: [new]\ntitle:", 1)),
            ("path", root.join(ONE).to_str().unwrap().to_owned()),
            (
                "during",
                format!("cp \"$2\" \"$1\"; rm '{}'", record.display()),
            ),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        stub.mode("during");
        let calls = call_count(root);
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(report["synced"], json!([]), "{report}");
        assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT);
        assert_eq!(get(root, &file)["status"], "syncing");
        assert!(get(root, &file)["sendApproval"].is_null());
        assert_eq!(viewed_drain(root, &[&name])["synced"], json!([id]));
        assert_eq!(call_count(root), calls + 1);
    }

    // A used approval cannot be taken out of a file that another program broke
    // during the call. The file can come back as it was before it.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn a_used_approval_does_not_count_again_in_a_file_that_comes_back() {
        const USED: &str = "its file still has an approval that a call already used";
        for op in [
            "task insert",
            "task patch",
            "task complete",
            "task delete",
            "calendar insert",
            "calendar patch",
            "calendar delete",
            "calendar unbound",
        ] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            let planned = op.starts_with("calendar") && op != "calendar unbound";
            if planned {
                put_plan_approval(root, &id);
            } else {
                approved(root, &id, &[]);
            }
            let file = root.join(record_path(&id));
            let old = fs::read(&file).unwrap();
            // JSON that is no record counts as unreadable too.
            let broken = if planned { "[]" } else { "{" };
            let refused = format!(
                "printf '{broken}' > \"$1\"; echo '{{\"error\":{{\"code\":400}}}}' >&2; exit 1"
            );
            for (name, text) in [
                ("say", ""),
                ("path", file.to_str().unwrap()),
                ("during", &refused),
            ] {
                fs::write(stub.dir.path().join(name), text).unwrap();
            }
            stub.mode("during");
            let calls = call_count(root);
            let name = name_of(root, &id);
            run(root, &[DRAIN, &["--", &name]].concat());
            assert_eq!(call_count(root), calls + 1, "{op}");
            assert_eq!(fs::read_to_string(&file).unwrap(), broken, "{op}");

            fs::write(&file, old).unwrap();
            stub.mode("ok");
            stays(root, &id, USED);
            assert_eq!(call_count(root), calls + 1, "{op}");
            end_refused(root, &id, false, "");
            if planned {
                continue;
            }
            // A new approval counts once, for a task only with the statement
            // that the earlier call left nothing.
            let stated: &[&str] = if op.starts_with("task") {
                not_approved(root, &id, &[], USED);
                &["--not-applied"]
            } else {
                &[]
            };
            let name = approved(root, &id, stated);
            sends_once(root, &id, &name);
        }
    }

    // After a call with an unknown outcome, a file that cannot be read may be a
    // record of the desktop app. It stays, and the attempt is saved beside it,
    // where it stops every command until a person has settled it.
    #[test]
    #[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
    fn an_unreadable_record_file_is_kept_after_an_unknown_outcome() {
        const KEPT: &str = "its file could not be read or written back after the call";
        const UNKNOWN: &str = "; echo '{\"error\":{\"code\":500}}' >&2; exit 1";
        for op in [
            "task insert",
            "task complete",
            "calendar insert",
            "calendar unbound",
        ] {
            for broken in [
                "",
                "{",
                "[]",
                r#"{"webActionId":"a-web-action","#,
                r#"{"webActionId":"a-web-action","webActionId":null}"#,
            ] {
                let at = format!("{op}, {broken:?}");
                let stub = Stub::new();
                let (tmp, id) = callable(op, &stub);
                let root = tmp.path();
                if op == "calendar insert" {
                    put_plan_approval(root, &id);
                } else {
                    approved(root, &id, &[]);
                }
                let file = root.join(record_path(&id));
                let attempt = file.with_extension("attempt");
                let old = get(root, &record_path(&id));
                let write = |name: &str, text: &str| {
                    fs::write(stub.dir.path().join(name), text).unwrap();
                };
                write("say", "");
                write("note", broken);
                write("path", file.to_str().unwrap());
                write("during", &format!("cp \"$2\" \"$1\"{UNKNOWN}"));
                stub.mode("during");
                let name = name_of(root, &id);
                let drain = [DRAIN, &["--", &name]].concat();

                // Without a place for the attempt the drain stops, and the file
                // stays all the same.
                let (_outer, full) = copy(root);
                let other = full.join(record_path(&id));
                write("path", other.to_str().unwrap());
                let taken = format!("cp \"$2\" \"$1\"; : > \"${{1%.json}}.attempt\"{UNKNOWN}");
                write("during", &taken);
                let out = cli(&full, &drain).output().unwrap();
                let error = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success(), "{at}: {error}");
                assert!(error.contains("may have been applied"), "{at}: {error}");
                assert!(error.contains(&id), "{at}: {error}");
                assert_eq!(fs::read_to_string(&other).unwrap(), broken, "{at}");
                // The file in that place is not taken for the attempt.
                shipped_refused(&full, STATUS, "does not hold the attempt of a call");
                shipped_refused(
                    &full,
                    STATUS,
                    other.with_extension("attempt").to_str().unwrap(),
                );

                // Nor is one that is no record of an unknown outcome.
                let marker = "provider_outcome_unknown: x";
                let mut synced = old.clone();
                synced.as_object_mut().unwrap().remove("sendApproval");
                synced["status"] = json!("synced");
                synced["lastError"] = json!(marker);
                let place = other.with_extension("attempt");
                let mut foreign = synced.clone();
                foreign["status"] = json!("authBlocked");
                foreign["webActionId"] = json!("a-web-action");
                for odd in [
                    &json!({"id": id, "lastError": marker}),
                    &old,
                    &synced,
                    &foreign,
                ] {
                    fs::write(&place, odd.to_string()).unwrap();
                    shipped_refused(&full, STATUS, "does not hold the attempt of a call");
                }
                // One that nothing writes to is not waited for.
                fs::remove_file(&place).unwrap();
                let pipe = Command::new("mkfifo").arg(&place).status();
                assert!(pipe.unwrap().success());
                let out = shipped_cli(&full, STATUS).output().unwrap();
                let error = String::from_utf8_lossy(&out.stderr);
                assert!(error.contains("does not hold the attempt"), "{at}: {error}");

                // Nor can it be saved if the whole outbox cannot be reached.
                for instead in ["; : > \"$d\"", ""] {
                    let (_outer, lost) = copy(root);
                    let other = lost.join(record_path(&id));
                    write("path", other.to_str().unwrap());
                    let taken = format!("d=${{1%/*}}; mv \"$d\" \"$d.away\"{instead}{UNKNOWN}");
                    write("during", &taken);
                    let out = cli(&lost, &drain).output().unwrap();
                    let error = String::from_utf8_lossy(&out.stderr);
                    assert!(!out.status.success(), "{at}: {error}");
                    assert!(error.contains("may have been applied"), "{at}: {error}");
                    assert!(error.contains(&id), "{at}: {error}");
                    let section = "A record file that is gone after its call";
                    assert!(error.contains(section), "{at}: {error}");
                    // The guide has the person put a copy there.
                    assert!(error.contains(other.to_str().unwrap()), "{at}: {error}");
                    // An outbox with this one record would hide the others.
                    assert!(!other.parent().unwrap().is_dir(), "{at}");
                }
                write("path", file.to_str().unwrap());
                write("during", &format!("cp \"$2\" \"$1\"{UNKNOWN}"));

                let calls = call_count(root);
                let report = run(root, &drain);
                assert_eq!(call_count(root), calls + 1, "{at}: {report}");
                let why = report["held"][&id].as_str().unwrap();
                assert!(why.contains("changed while the call ran"), "{at}: {why}");
                assert!(
                    why.contains("the attempt was saved beside it"),
                    "{at}: {why}"
                );
                assert_eq!(fs::read_to_string(&file).unwrap(), broken, "{at}");
                let saved = parse(&fs::read_to_string(&attempt).unwrap());
                assert!(saved["sendApproval"].is_null(), "{at}: {saved}");
                assert!(!saved["lastError"].is_null(), "{at}: {saved}");
                for field in ["id", "op", "taskPath", "payload", "calendar"] {
                    assert_eq!(saved[field], old[field], "{at}: {field}");
                }

                // Also once the file can be read, and is approved, again.
                let mut fresh = old.clone();
                fresh["sendApproval"]["approvedAt"] = json!(chrono::Utc::now().to_rfc3339());
                let mut web = old.clone();
                web["webActionId"] = json!("a-web-action");
                let intent = name.split_once('=').unwrap().1;
                for text in [None, Some(&fresh), Some(&web)] {
                    if let Some(text) = text {
                        save(root, &record_path(&id), text);
                    }
                    for args in [
                        STATUS,
                        VIEW,
                        PREVIEW,
                        &drain,
                        &["google", "retry", "--", &id],
                        &["google", "approve", "--intent", intent, "--", &id],
                        &end_args(&id, intent, true),
                        &[
                            "google",
                            "confirm",
                            "--intent",
                            intent,
                            &format!("--remote-id={SENT}"),
                            "--",
                            &id,
                        ],
                        &[PUBLISH, &["--plan", &"f".repeat(64)]].concat(),
                    ] {
                        shipped_refused(root, args, KEPT);
                        shipped_refused(root, args, attempt.to_str().unwrap());
                    }
                }
                stub.mode("ok");

                // Only the attempt keeps the approved one from being sent.
                let (_outer, control) = copy(root);
                save(&control, &record_path(&id), &fresh);
                fs::remove_file(control.join(record_path(&id)).with_extension("attempt")).unwrap();
                let sent = call_count(&control);
                let report = shipped(&control, &drain);
                assert_eq!(report["synced"], json!([id]), "{at}: {report}");
                assert_eq!(call_count(&control), sent + 1, "{at}");
                let calls = call_count(root);

                // The file proved to be one of the desktop app.
                let (_outer, app) = copy(root);
                let ended = app.join(".maru/today/outbox-ended");
                fs::create_dir_all(&ended).unwrap();
                let apart = app.join(record_path(&id)).with_extension("attempt");
                fs::rename(apart, ended.join(format!("{id}.attempt"))).unwrap();
                stays(&app, &id, "web action");
                assert_eq!(get(&app, &record_path(&id)), web, "{at}");
                // It was the record of this call, which can still be ended.
                save(root, &record_path(&id), &fresh);
                let ended = root.join(".maru/today/outbox-ended");
                fs::create_dir_all(&ended).unwrap();
                fs::rename(&file, ended.join(format!("{id}.unread"))).unwrap();
                fs::rename(&attempt, &file).unwrap();
                stays(root, &id, "may or may not have been applied");
                end_refused(root, &id, false, "");
                ends(root, &id, true);
                assert_eq!(call_count(root), calls, "{at}");
            }
        }
    }

    // Nothing writes to the pipe, so a drain that opened it would never end.
    #[test]
    fn a_pipe_in_the_place_of_a_record_is_not_opened() {
        for end in ["; echo '{\"error\":{\"code\":500}}' >&2; exit 1", ""] {
            let stub = Stub::new();
            let (tmp, id) = callable("task complete", &stub);
            let root = tmp.path();
            let name = approved(root, &id, &[]);
            let file = root.join(record_path(&id));
            let said = json!({"id": get(root, &record_path(&id))["googleTaskId"]}).to_string();
            for (name, text) in [
                ("say", if end.is_empty() { said } else { String::new() }),
                ("note", String::new()),
                ("path", file.to_str().unwrap().to_owned()),
                ("during", format!("rm \"$1\"; mkfifo \"$1\"{end}")),
            ] {
                fs::write(stub.dir.path().join(name), text).unwrap();
            }
            stub.mode("during");
            let mut drain = cli(root, &[DRAIN, &["--", &name]].concat())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let start = std::time::Instant::now();
            while drain.try_wait().unwrap().is_none() {
                if start.elapsed().as_secs() > 30 {
                    drain.kill().unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let out = drain.wait_with_output().unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{end:?}: {error}");
            let report = parse(&String::from_utf8_lossy(&out.stdout));
            assert!(report["held"][&id].is_string(), "{end:?}: {report}");
            let kind = fs::symlink_metadata(&file).unwrap().file_type();
            assert!(!kind.is_file(), "{end:?}: {report}");
            let attempt = file.with_extension("attempt");
            assert_eq!(attempt.exists(), !end.is_empty(), "{end:?}: {report}");
            let receipt = &get(root, RECEIPTS)["receipts"][&id];
            assert_eq!(receipt.is_object(), end.is_empty(), "{end:?}: {report}");
        }
    }

    // No view shows a record whose file is gone, so the drain has to say it all.
    #[test]
    fn a_record_that_cannot_be_written_back_is_named_with_its_file() {
        const REFUSED: &str = "; echo '{\"error\":{\"code\":400}}' >&2; exit 1";
        // `unsaved`: the receipt cannot be saved either.
        for (op, end, prepared, unsaved) in [
            ("task complete", "", false, false),
            ("task complete", "", true, false),
            ("task complete", "", false, true),
            ("task complete", REFUSED, false, false),
            ("task patch", "", false, false),
            ("calendar insert", "", false, false),
        ] {
            let at = format!("{op}, {end:?}, {prepared}, {unsaved}");
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            if prepared {
                let mut record = get(root, &record_path(&id));
                record["status"] = json!("prepared");
                save(root, &record_path(&id), &record);
            }
            if op == "calendar insert" {
                put_plan_approval(root, &id);
            } else {
                approved(root, &id, &[]);
            }
            let name = name_of(root, &id);
            let file = root.join(record_path(&id));
            let folder = file.parent().unwrap();
            let before = get(root, &record_path(&id));
            let today = folder.parent().unwrap();
            let writable_again = || {
                for dir in [today, folder] {
                    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
                    fs::set_permissions(dir, mode).unwrap();
                }
            };
            let lock = if unsaved {
                "; chmod 500 \"${1%/*/*}\""
            } else {
                ""
            };
            let say = if end.is_empty() {
                json!({"id": SENT}).to_string()
            } else {
                String::new()
            };
            for (name, text) in [
                ("say", say),
                ("note", String::new()),
                ("path", file.to_str().unwrap().to_owned()),
                (
                    "during",
                    format!("rm \"$1\"; chmod 500 \"${{1%/*}}\"{lock}{end}"),
                ),
            ] {
                fs::write(stub.dir.path().join(name), text).unwrap();
            }
            stub.mode("during");
            let calls = call_count(root);
            let out = cli(root, &[DRAIN, &["--", &name]].concat())
                .output()
                .unwrap();
            let writable = fs::write(folder.join("probe"), "").is_ok();
            writable_again();
            if writable {
                return; // root writes into every folder
            }
            assert!(!file.exists(), "{at}");
            let error = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(out.status.success(), !unsaved, "{at}: {error}");
            let why = if unsaved {
                assert!(error.contains("cannot persist the gws receipt"), "{error}");
                error
            } else {
                let report = parse(&String::from_utf8_lossy(&out.stdout));
                report["held"][&id].as_str().unwrap().to_owned()
            };
            for part in [
                &*id,
                "could not be written back",
                file.to_str().unwrap(),
                "A record file that is gone after its call",
            ] {
                assert!(why.contains(part), "{at}: {why}");
            }
            assert!(!why.contains("google drain"), "{at}: {why}");
            assert_eq!(why.contains("rejected"), !end.is_empty(), "{at}: {why}");

            // The guide: the copy from before the drain is put back.
            save(root, &record_path(&id), &before);
            stub.mode("ok");
            // It does not say that the note had its link, so a link that someone
            // took out comes back. The guide has the person look at that first.
            let link = |root: &Path| {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                note.lines().any(|line| line.starts_with("googleTaskId:"))
            };
            if op == "task patch" {
                assert!(link(root), "{at}");
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let lines = note.lines().filter(|l| !l.starts_with("googleTaskId:"));
                let note: String = lines.map(|line| format!("{line}\n")).collect();
                put(root, ONE, &note);
                assert!(!link(root), "{at}");
            }
            if end.is_empty() && !unsaved {
                let view = shipped(root, &[VIEW, &["--", &name]].concat());
                let row = &view["records"][0];
                assert_eq!(row["receipt"], true, "{at}: {view}");
                let outcome = if prepared { "hold" } else { "settle" };
                assert_eq!(row["outcome"], outcome, "{at}: {view}");
                let settle = [DRAIN, &["--settle-only", "--", &name]].concat();
                let report = shipped(root, &settle);
                let synced = if prepared { json!([]) } else { json!([id]) };
                assert_eq!(report["synced"], synced, "{at}: {report}");
                assert!(op != "task patch" || link(root), "{at}");
            } else {
                stays(root, &id, "may or may not have been applied");
            }
            assert_eq!(call_count(root), calls + 1, "{at}");
        }
    }

    // `Value` keeps only the last value of a key, here the one that hides whose
    // record it is.
    #[test]
    fn a_record_that_names_a_key_twice_is_not_sent() {
        let stub = Stub::new();
        let (tmp, id) = callable("task complete", &stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        let text = get(root, &record_path(&id)).to_string();
        let twice = text.replacen(
            '{',
            r#"{"webActionId":"a-web-action","webActionId":null,"#,
            1,
        );
        fs::write(root.join(record_path(&id)), twice).unwrap();
        let calls = call_count(root);
        for args in [STATUS, VIEW, PREVIEW, &[DRAIN, &["--", &name]].concat()] {
            shipped_refused(root, args, "names a key twice");
        }
        assert_eq!(call_count(root), calls);
    }

    // No drain settles the receipt of a prepared record, so it is never confirmed.
    #[test]
    fn a_prepared_record_with_a_used_approval_can_be_ended() {
        for op in [
            "task insert",
            "task patch",
            "task complete",
            "task delete",
            "calendar insert",
            "calendar patch",
            "calendar delete",
            "calendar unbound",
        ] {
            let stub = Stub::new();
            let (tmp, id) = callable(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("prepared");
            save(root, &record_path(&id), &record);
            put_used_approval(root, &id);
            stays(root, &id, "may or may not have been applied");
            let view = shipped(root, &[VIEW, &["--", &name_of(root, &id)]].concat());
            let reason = view["records"][0]["reason"].as_str().unwrap();
            assert!(reason.contains("only prepared"), "{op}: {reason}");
            assert!(reason.contains("Ending a record"), "{op}: {reason}");
            assert!(!reason.contains("REMOTE_ID"), "{op}: {reason}");
            unconfirmed(root, &id, SENT, &format!("record {id} is only prepared"));
            let retry = ["google", "retry", "--", &id];
            shipped_refused(root, &retry, "may or may not have been applied");
            shipped_refused(root, &retry, "Ending a record");
            end_refused(root, &id, false, NEEDS);
            // A task change that was not applied can be sent again, while its note
            // is as it was prepared.
            if cfg!(debug_assertions) && op == "task complete" {
                let (_outer, root) = copy(root);
                let name = approved(&root, &id, &["--not-applied"]);
                sends_once(&root, &id, &name);
            }
            ends(root, &id, true);
        }
    }

    // What its call left is not known, so another insert could make a duplicate.
    #[test]
    fn a_new_insert_waits_for_one_with_a_used_approval() {
        for calendar in [true, false] {
            for (first, later) in [("a", "b"), ("b", "a")] {
                let stub = Stub::new();
                let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):TIMED}}), &stub);
                let root = tmp.path();
                save(
                    root,
                    &record_path(first),
                    &insert_record(calendar, first, ONE),
                );
                save(
                    root,
                    &record_path(later),
                    &insert_record(calendar, later, TWO),
                );
                let names = [name_of(root, first), name_of(root, later)];
                // Without the used approval the other one does not wait for it.
                let remains = format!("insert {first} remains unresolved");
                let named = ["--", &names[0], &names[1]];
                let view = shipped(root, &[VIEW, &named].concat()).to_string();
                assert!(!view.contains(&remains), "{calendar}, {first}: {view}");
                put_used_approval(root, first);
                if calendar {
                    put_plan_approval(root, later);
                } else {
                    put_approval(root, later);
                }
                let names = [name_of(root, first), name_of(root, later)];
                let held = viewed_drain(root, &[&names[0], &names[1]]);
                let why = held["held"][first].as_str().unwrap();
                assert!(why.contains("may or may not have been applied"), "{why}");
                let why = held["held"][later].as_str().unwrap();
                assert!(why.contains(&remains), "{calendar}, {first}: {why}");
                assert!(stub.calls().is_empty(), "{calendar}, {first}");
            }
        }
    }

    // Without the saved mark the approval could count twice, so no call is made.
    #[test]
    fn no_call_is_made_if_the_use_of_its_approval_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt;
        let stub = Stub::new();
        let (tmp, id) = callable("calendar unbound", &stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        let (calls, today) = (call_count(root), root.join(".maru/today"));
        let before = fs::read(root.join(record_path(&id))).unwrap();
        let drain = [DRAIN, &["--", &name]].concat();
        fs::set_permissions(&today, fs::Permissions::from_mode(0o555)).unwrap();
        let out = shipped_cli(root, &drain).output().unwrap();
        fs::set_permissions(&today, fs::Permissions::from_mode(0o755)).unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{error}");
        assert!(error.contains("so its gws call was not made"), "{error}");
        assert_eq!(call_count(root), calls);
        assert_eq!(fs::read(root.join(record_path(&id))).unwrap(), before);
        sends_once(root, &id, &name);

        // What cannot be read could hide a used approval.
        for used in [
            json!([]),
            json!({"x":1}),
            json!({"x":"yesterday"}),
            json!(null),
        ] {
            let mut receipts = get(root, RECEIPTS);
            receipts["usedApprovals"] = used;
            save(root, RECEIPTS, &receipts);
            shipped_refused(root, VIEW, "invalid usedApprovals");
        }
    }

    // Only the last of two equal keys would count, and it could hide a receipt or
    // a used approval.
    #[test]
    fn a_receipts_file_that_names_a_key_twice_is_refused() {
        let stub = Stub::new();
        let (tmp, _) = callable("calendar unbound", &stub);
        let root = tmp.path();
        let at = "2026-01-02T03:04:05+00:00";
        let used = format!(r#""usedApprovals":{{"x":"{at}"}}"#);
        let receipt = r#"{"intent":"i","result":"r"}"#;
        let file = |rest: &str| {
            let text = format!(r#"{{"schema":"atask.gws-receipts.v1",{rest}}}"#);
            fs::write(root.join(RECEIPTS), text).unwrap();
        };
        // The same key in two objects is no repetition.
        for rest in [
            format!(r#""receipts":{{"x":{receipt},"y":{receipt}}},{used}"#),
            format!(r#""receipts":{{}},{used},"more":[{{"k":1}},{{"k":1}}]"#),
        ] {
            file(&rest);
            shipped(root, VIEW);
        }
        for rest in [
            format!(r#""receipts":{{}},{used},"usedApprovals":{{}}"#),
            format!(r#""receipts":{{}},{used},"used\u0041pprovals":{{}}"#),
            format!(r#""receipts":{{}},"usedApprovals":{{"x":"{at}","x":"{at}"}}"#),
            format!(r#""receipts":{{"x":{receipt}}},{used},"receipts":{{}}"#),
            format!(r#""receipts":{{"x":{receipt}}},{used},"receipts":null"#),
            format!(r#""receipts":{{}},{used},"schema":"atask.gws-receipts.v2""#),
            format!(r#""receipts":{{"x":{receipt},"x":{receipt}}},{used}"#),
            format!(r#""receipts":{{"x":{{"intent":"i","result":"r","result":"s"}}}},{used}"#),
            format!(r#""receipts":{{}},{used},"more":[{{"k":1,"k":1}}]"#),
        ] {
            file(&rest);
            shipped_refused(root, VIEW, "names a key twice");
        }
        assert!(stub.calls().is_empty());
    }

    // What a changed file is for is not known, so the next record waits, whatever
    // came of the call. A file that is only as it was before the call is no change.
    #[test]
    fn no_call_follows_one_whose_record_file_changed() {
        const REFUSED: &str = "echo '{\"error\":{\"code\":400}}' >&2; exit 1";
        const UNKNOWN: &str = "echo '{\"error\":{\"code\":503}}' >&2; exit 1";
        const BROKEN: &str = "printf '{' > \"$1\"; echo '{\"error\":{\"code\":503}}' >&2; exit 1";
        // The last two files are ones that another program is still writing.
        let rows = [
            (true, ""),
            (true, REFUSED),
            (true, UNKNOWN),
            (false, ""),
            (true, "printf '{' > \"$1\""),
            (true, BROKEN),
        ];
        for (changed, end) in rows {
            let stub = Stub::new();
            let (tmp, id) = unbound(&stub);
            let root = tmp.path();
            put(root, TWO, "---\ntitle: Other\nstatus: active\n---\n");
            // A drain goes by the ID, and no other ID comes before this one.
            let task = "0-first";
            let file = record_path(task);
            save(root, &file, &insert_record(false, task, TWO));
            let first = approved(root, task, &[]);
            let update = approved(root, &id, &[]);
            let approval = get(root, &record_path(&id))["sendApproval"].clone();
            let mut during = get(root, &file);
            if changed {
                during["payload"]["title"] = json!("Another change");
            }
            // Its change never landed, so it is dropped without a call.
            let third = "tasks/active/three.md";
            let links = "googleTaskId: y\ngoogleTaskListId: resolved";
            put(
                root,
                third,
                &format!("---\ntitle: T\nstatus: active\n{links}\n---\n"),
            );
            let mut dropped = insert_record(false, "z-dropped", third);
            dropped["status"] = json!("prepared");
            dropped["op"] = json!("complete");
            dropped["googleTaskId"] = json!("y");
            save(root, &record_path("z-dropped"), &dropped);
            let dropped = name_of(root, "z-dropped");
            // Output with an ID makes the outcome of a failed call unknown.
            let said = if end == REFUSED {
                String::new()
            } else {
                json!({"id":"task-new"}).to_string()
            };
            for (name, text) in [
                ("say", said),
                ("note", during.to_string()),
                ("path", root.join(&file).to_str().unwrap().to_owned()),
                ("during", format!("cp \"$2\" \"$1\"; {end}")),
            ] {
                fs::write(stub.dir.path().join(name), text).unwrap();
            }
            stub.mode("during");
            let calls = call_count(root);
            let report = shipped(root, &[DRAIN, &["--", &first, &update, &dropped]].concat());
            assert_eq!(report["discarded"], json!(["z-dropped"]), "{end}: {report}");
            let record = get(root, &record_path(&id));
            if changed {
                assert_eq!(call_count(root), calls + 1, "{report}");
                assert!(report["held"][&id].is_string(), "{report}");
                assert_eq!(record["sendApproval"], approval, "{report}");
                if end == REFUSED {
                    let kept = get(root, &file);
                    assert_eq!(kept["payload"]["title"], "Another change", "{report}");
                    assert!(kept["sendApproval"].is_null(), "{kept}");
                    assert!(kept["lastError"].is_null(), "{kept}");
                }
                if end.starts_with("printf") {
                    assert_eq!(fs::read_to_string(root.join(&file)).unwrap(), "{");
                    let receipt = &get(root, RECEIPTS)["receipts"][task]["result"];
                    if end == BROKEN {
                        assert!(receipt.is_null(), "{receipt}");
                        shipped_refused(
                            root,
                            VIEW,
                            "could not be read or written back after the call",
                        );
                    } else {
                        assert_eq!(receipt, "task-new");
                    }
                }
            } else {
                assert_eq!(call_count(root), calls + 2, "{report}");
                assert!(record["sendApproval"].is_null(), "{report}");
            }
        }
    }

    // The files of the record are as they were, but the event has two notes now.
    #[test]
    fn a_link_that_another_note_gets_during_the_call_holds_the_result() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        for (name, text) in [
            ("say", json!({"id":SENT}).to_string()),
            ("note", fs::read_to_string(root.join(ONE)).unwrap()),
            ("path", root.join(TWO).to_str().unwrap().to_owned()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        let ledger = fs::read(root.join(LEDGER)).unwrap();
        let calls = call_count(root);
        stub.mode("meanwhile");
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(report["synced"], json!([]), "{report}");
        assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT);
        let report = viewed_drain(root, &[&name]);
        let why = report["held"][&id].as_str().unwrap();
        assert!(why.contains(TWO), "{why}");
        assert_eq!(fs::read(root.join(LEDGER)).unwrap(), ledger);
        fs::remove_file(root.join(TWO)).unwrap();
        assert_eq!(viewed_drain(root, &[&name])["synced"], json!([id]));
        assert_eq!(call_count(root), calls + 1);
    }

    // The last look reads the ledger as an earlier call of the drain left it.
    #[test]
    fn an_entry_that_appears_during_an_earlier_call_stops_the_update() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        put(root, TWO, "---\ntitle: Other\nstatus: active\n---\n");
        // A drain goes by the ID, and no other ID comes before this one.
        let task = "0-first";
        save(root, &record_path(task), &insert_record(false, task, TWO));
        let first = approved(root, task, &[]);
        let update = approved(root, &id, &[]);
        let approval = get(root, &record_path(&id))["sendApproval"].clone();
        let payload = &get(root, &record_path(&id))["calendar"];
        let entry = json!({"calendarId":DEFAULT,"relPath":ONE,"payload":payload});
        let newer = json!({"schema":1,"events":{(SENT):entry}}).to_string();
        for (name, text) in [
            ("say", json!({"id":"task-new"}).to_string()),
            ("note", newer.clone()),
            ("path", root.join(LEDGER).to_str().unwrap().to_owned()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        stub.mode("meanwhile");
        let calls = call_count(root);
        let report = shipped(root, &[DRAIN, &["--", &first, &update]].concat());
        assert_eq!(report["synced"], json!([task]), "{report}");
        assert_eq!(call_count(root), calls + 1, "{report}");
        assert!(report["held"][&id].is_string(), "{report}");
        assert_eq!(get(root, &record_path(&id))["sendApproval"], approval);
        assert_eq!(fs::read_to_string(root.join(LEDGER)).unwrap(), newer);
    }

    // A ledger that cannot be read is not one that is missing.
    #[test]
    fn a_ledger_that_cannot_be_read_after_the_call_is_not_taken_for_a_missing_one() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        fs::remove_file(root.join(LEDGER)).unwrap();
        let name = approved(root, &id, &[]);
        let payload = &get(root, &record_path(&id))["calendar"];
        let entry = json!({"calendarId":DEFAULT,"relPath":TWO,"payload":payload});
        let newer = json!({"schema":1,"events":{"evt-two":entry}}).to_string();
        for (name, text) in [
            ("say", json!({"id":SENT}).to_string()),
            ("note", newer.clone()),
            ("path", root.join(LEDGER).to_str().unwrap().to_owned()),
        ] {
            fs::write(stub.dir.path().join(name), text).unwrap();
        }
        // Root can read it all the same, and then it is a changed one.
        stub.mode("locked");
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        assert_eq!(report["synced"], json!([]), "{report}");
        assert_eq!(get(root, RECEIPTS)["receipts"][&id]["result"], SENT);
        let readable = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        fs::set_permissions(root.join(LEDGER), readable).unwrap();
        assert_eq!(fs::read_to_string(root.join(LEDGER)).unwrap(), newer);
        assert_eq!(viewed_drain(root, &[&name])["synced"], json!([id]));
        assert!(get(root, LEDGER)["events"]["evt-two"].is_object());
    }

    // Neither a refusal nor an unknown outcome leaves an approval, an entry or a
    // receipt. A confirmation needs the entry, so the ways on are a new approval
    // after a new comparison, and giving the change up.
    #[test]
    fn a_call_without_a_result_leaves_an_update_to_the_person() {
        for (mode, unknown) in [
            ("bad", false),
            ("rate", false),
            ("gone", false),
            ("server", true),
            ("slow", true),
            ("garbled", true),
            ("other", true),
        ] {
            let stub = Stub::new();
            let (tmp, id) = unbound(&stub);
            let root = tmp.path();
            let ledger = fs::read(root.join(LEDGER)).unwrap();
            let name = approved(root, &id, &[]);
            let calls = call_count(root);
            stub.mode(mode);
            let report = shipped(root, &[DRAIN, &["--", &name]].concat());
            assert_eq!(report["synced"], json!([]), "{mode}: {report}");
            assert_eq!(call_count(root), calls + 1, "{mode}");
            assert_eq!(fs::read(root.join(LEDGER)).unwrap(), ledger, "{mode}");
            let receipts = root.join(RECEIPTS).exists().then(|| get(root, RECEIPTS));
            assert!(
                receipts.is_none_or(|r| r["receipts"][&id].is_null()),
                "{mode}"
            );
            let record = get(root, &record_path(&id));
            assert!(record["sendApproval"].is_null(), "{mode}: {record}");
            stub.mode("ok");
            stays(root, &id, SAVED_EVENT);
            let view = shipped(root, &[VIEW, &["--", &name]].concat());
            let reason = view["records"][0]["reason"].as_str().unwrap();
            assert_eq!(
                reason.contains("may or may not"),
                unknown,
                "{mode}: {reason}"
            );
            confirm(root, &id, SENT).unwrap_err();
            let (_outer, other) = copy(root);
            ends(&other, &id, true);
            let name = approved(root, &id, &[]);
            sends_once(root, &id, &name);
        }
    }

    // A receipt that settles first can take the other event out of the ledger.
    #[test]
    fn an_update_without_a_ledger_entry_waits_for_the_delete_of_the_other_event() {
        let stub = Stub::new();
        let (tmp, id) = unbound(&stub);
        let root = tmp.path();
        rival(root);
        let mut delete = insert_record(true, "b", ONE);
        delete["op"] = json!("calendarDelete");
        delete["googleTaskId"] = json!("evt-rival");
        save(root, &record_path("b"), &delete);
        leave_receipt(root, "b", "evt-rival");
        not_approved(root, &id, &[], "evt-rival");
        let named = name_of(root, "b");
        let settle = [SETTLE_ONLY, &["--", &named]].concat();
        assert_eq!(shipped(root, &settle)["synced"], json!(["b"]));
        let name = approved(root, &id, &[]);
        sends_once(root, &id, &name);
    }

    // The same holds before a delete is queued: no hold of the plan asks for a
    // change of the link while the ledger gives the note to two events.
    #[test]
    fn a_plan_with_two_events_for_a_note_keeps_its_link() {
        let path = "tasks/active/a.md";
        for (what, all_day, twice, ignored) in [
            ("all day", true, false, false),
            ("two notes", false, true, false),
            ("ignored", false, false, true),
            ("ignored, all day", true, false, true),
        ] {
            let stub = Stub::new();
            let tmp = live(&parse(TRACKED), &stub);
            let root = tmp.path();
            let mut note = fs::read_to_string(root.join(path)).unwrap();
            if all_day {
                note = note.replace("T10:00:00+09:00", "");
                note = note.replace("T11:00:00+09:00", "");
                put(root, path, &note);
            }
            if twice {
                put(root, TWO, &note);
            }
            if ignored {
                put(root, ".maruignore", path);
            }
            let held = || {
                let plan = shipped(root, PREVIEW);
                let held = plan["held"].as_object().unwrap();
                let why = held.iter().find(|(key, _)| key.ends_with(":evt-a"));
                why.unwrap_or_else(|| panic!("{what}: {plan}"))
                    .1
                    .to_string()
            };
            assert!(held().contains(STAY), "{what}: {}", held());
            let mut ledger = get(root, LEDGER);
            ledger["events"]["evt-rival"] = ledger["events"]["evt-a"].clone();
            for calendar in [None, Some("earlier@example.com")] {
                if let Some(calendar) = calendar {
                    ledger["events"]["evt-rival"]["calendarId"] = json!(calendar);
                }
                save(root, LEDGER, &ledger);
                assert!(held().contains(STAY), "{what}: {}", held());
                assert!(!held().contains("take "), "{what}: {}", held());
            }
        }
    }

    // Each of two inserts with an unknown outcome waits for the other, so only
    // ending or confirming one lets the other be sent.
    #[test]
    fn two_unknown_inserts_need_one_of_them_ended() {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TASK,(TWO):TASK}}), &stub);
        let root = tmp.path();
        for (id, path) in [("one", ONE), ("two", TWO)] {
            let mut record = insert_record(false, id, path);
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            record["lastError"] = json!(MARKERS[0]);
            save(root, &record_path(id), &record);
        }
        not_approved(root, "one", &["--not-applied"], "was not approved");
        not_approved(root, "two", &["--not-applied"], "was not approved");
        ends(root, "two", true);
        let name = approved(root, "one", &["--not-applied"]);
        sends_once(root, "one", &name);
    }

    // The person sees the offer only where the command under it works. What
    // `google approve` refuses is named before it, in every view.
    #[test]
    fn an_offered_approval_is_accepted() {
        type Break = (&'static str, fn(&Path));
        let breaks: [Break; 4] = [
            ("nothing", |_| {}),
            ("no note", |root| {
                fs::remove_file(root.join(ONE)).unwrap();
            }),
            ("another list", |root| {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                let note = note.replace("googleTaskListId: resolved\n", "");
                let named = "---\ngoogleTaskListId: elsewhere\n";
                put(root, ONE, &note.replacen("---\n", named, 1));
            }),
            ("another item", |root| {
                let note = fs::read_to_string(root.join(ONE)).unwrap();
                put(root, ONE, &note.replace(ODD, "someone-else"));
            }),
        ];
        let mut offered = 0;
        for op in KINDS {
            for earlier in ["", "rate", "denied", "gone"] {
                let stub = Stub::new();
                let (template, id) = pending(op, &stub);
                if !earlier.is_empty() {
                    let name = approved(template.path(), &id, &[]);
                    stub.mode(earlier);
                    shipped(template.path(), &[DRAIN, &["--", &name]].concat());
                    stub.mode("ok");
                }
                for (what, damage) in breaks {
                    let at = format!("{op}, {earlier:?}, {what}");
                    let (_outer, root) = copy(template.path());
                    damage(&root);
                    let name = name_of(&root, &id);
                    let view = shipped(&root, &[VIEW, &["--", &name]].concat());
                    let row = &view["records"][0];
                    assert_eq!(row["outcome"], "hold", "{at}: {row}");
                    let reason = row["reason"].as_str().unwrap();
                    // The command as the text prints it.
                    let Some((_, command)) = reason.split_once("' google approve ") else {
                        assert!(!reason.contains("google approve"), "{at}: {reason}");
                        assert!(!reason.contains("as a new item"), "{at}: {reason}");
                        continue;
                    };
                    offered += 1;
                    // Said of a section that the text names before it.
                    let new_item = reason
                        .split_once("If only the item is gone for good, that section")
                        .map(|(before, _)| before.contains("\"Sending one record\""));
                    let replaceable = op == "task patch" && earlier == "gone";
                    assert_eq!(new_item, replaceable.then_some(true), "{at}: {reason}");
                    let command = command.split_once('`').unwrap().0;
                    let args: Vec<_> = ["google", "approve"]
                        .into_iter()
                        .chain(command.split(' '))
                        .collect();
                    let out = shipped_cli(&root, &args).output().unwrap();
                    let error = String::from_utf8_lossy(&out.stderr);
                    assert!(out.status.success(), "{at}: {reason}\n{error}");
                }
            }
        }
        assert!(offered > 2 * KINDS.len(), "{offered}");
    }

    // The ledger has another event for the note.
    fn rival(root: &Path) {
        if !root.join(LEDGER).exists() {
            return;
        }
        let mut ledger = get(root, LEDGER);
        ledger["events"]["evt-rival"] = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        ledger["events"]["evt-rival"]["relPath"] = json!(ONE);
        save(root, LEDGER, &ledger);
    }

    // A new task takes the place of one that is gone for good, so nothing may
    // be unknown about that one, and the ID goes only after every check.
    #[test]
    fn a_new_item_is_checked_before_the_saved_id_goes() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        let name = approved(root, &id, &[]);
        stub.mode("server");
        shipped(root, &[DRAIN, &["--", &name]].concat());
        stub.mode("ok");
        let plain = "---\ntitle: Initial\nstatus: active\n---\n";
        put(root, ONE, plain);

        // The refusal names the record as it is on disk.
        let args = approve_args(root, &id, &["--new-item"]);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        shipped_refused(root, &args, "was not approved");
        shipped_refused(root, &args, &format!("google confirm --intent {}", args[3]));

        // A note that cannot be read may link the saved task.
        let options = ["--not-applied", "--new-item"];
        put(root, TWO, "---\ntitle: [\n---\n");
        not_approved(root, &id, &options, TWO);
        // One that can be read but not used can have a claim, which comes first.
        put(root, TWO, "---\ntaskId: t2\ngoogleTaskId: [x]\n---\n");
        not_approved(root, &id, &options, "Repair that note first");
        const CLAIM: &str = ".maru/task-execution/t2.json";
        save(
            root,
            CLAIM,
            &json!({"taskId":"t2","taskPath":TWO,"lifecycle":"active"}),
        );
        let args = approve_args(root, &id, &options);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let out = shipped_cli(root, &args).output().unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains("execution claim"), "{error}");
        assert!(!error.contains("Repair"), "{error}");
        fs::remove_file(root.join(CLAIM)).unwrap();
        fs::remove_file(root.join(TWO)).unwrap();

        // The task would go to one list and its ID beside the name of another.
        let named =
            |list: &str| plain.replacen("---\n", &format!("---\ngoogleTaskListId: {list}\n"), 1);
        put(root, ONE, &named("elsewhere"));
        not_approved(root, &id, &options, "names task list \"elsewhere\"");
        put(root, ONE, &named("resolved"));
        let name = approved(root, &id, &options);
        // The note is read again before the call.
        put(root, ONE, &named("elsewhere"));
        stays(root, &id, "names task list \"elsewhere\"");
        put(root, ONE, plain);
        stays(
            root,
            &id,
            "names no task list and named task list \"resolved\" when",
        );
        put(root, ONE, &named("resolved"));
        sends_once(root, &id, &name);
    }

    // The list of the note is part of what the person compared. The record says
    // nothing about it, so the approval keeps it.
    #[test]
    fn a_list_changed_after_the_approval_stops_the_call() {
        for op in ["task insert", "task patch"] {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let plain = "---\ntitle: Initial\nstatus: active\n---\n";
            let note = fs::read_to_string(root.join(ONE)).unwrap();
            let named = if op == "task insert" {
                plain.replacen("---\n", "---\ngoogleTaskListId: resolved\n", 1)
            } else {
                note
            };
            put(root, ONE, &named);
            approved(root, &id, &[]);
            put(root, ONE, plain);
            stays(root, &id, "names no task list and named task list");
            stays(root, &id, APPROVE);
            // The person looks again, and approves the note as it is now.
            let name = approved(root, &id, &[]);
            put(root, ONE, &named);
            stays(
                root,
                &id,
                "names task list \"resolved\" and named no task list",
            );
            put(root, ONE, plain);
            sends_once(root, &id, &name);

            // What the person said of an earlier call has to be looked at again.
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            record["lastError"] = json!("provider_outcome_unknown: test");
            save(root, &record_path(&id), &record);
            put(root, ONE, &named);
            approved(root, &id, &["--not-applied"]);
            put(root, ONE, plain);
            stays(root, &id, RECOVER);
            let row = &shipped(root, VIEW)["records"][0];
            let why = row["reason"].as_str().unwrap();
            assert!(why.contains("Compare the two lists. "), "{why}");
            assert!(!why.contains(APPROVE), "{why}");
            let name = approved(root, &id, &["--not-applied"]);
            sends_once(root, &id, &name);
        }
    }

    // What became of the update says nothing about the new task, so nothing can
    // be confirmed before the insert was tried.
    #[test]
    fn a_new_item_has_nothing_to_confirm_before_its_call() {
        for interrupted in [false, true] {
            let stub = Stub::new();
            let (tmp, id) = pending("task patch", &stub);
            let root = tmp.path();
            let file = record_path(&id);
            let name = approved(root, &id, &[]);
            stub.mode("server");
            shipped(root, &[DRAIN, &["--", &name]].concat());
            if interrupted {
                let mut record = get(root, &file);
                record["status"] = json!("syncing");
                save(root, &file, &record);
            }
            put(root, ONE, "---\ntitle: Initial\nstatus: active\n---\n");
            approved(root, &id, &["--not-applied", "--new-item"]);
            let unconfirmed = || {
                let intent = name_of(root, &id).split_once('=').unwrap().1.to_owned();
                let args = ["google", "confirm", "--intent", &intent];
                let args = [&args[..], &["--remote-id=unrelated", "--", &id]].concat();
                shipped_refused(root, &args, "so it cannot be confirmed");
                for view in [VIEW.to_vec(), [VIEW, &["--settle-only"]].concat()] {
                    let view = shipped(root, &view).to_string();
                    assert!(!view.contains("google confirm"), "{view}");
                }
            };
            unconfirmed();
            // Also when the approval is no longer current.
            expire(root, &id);
            unconfirmed();
            stays(root, &id, APPROVE);
            approved(root, &id, &[]);
            expire(root, &id);
            unconfirmed();
            // The call of the insert itself can be confirmed.
            let name = approved(root, &id, &[]);
            shipped(root, &[DRAIN, &["--", &name]].concat());
            assert!(stub.calls().last().unwrap().contains(" insert "));
            stays(root, &id, "google confirm");
            stub.mode("ok");
            let name = approved(root, &id, &["--not-applied"]);
            sends_once(root, &id, &name);
        }
    }

    // The mark counts only for the insert that it was given to. On another
    // record it does not hide that a call was made.
    #[test]
    fn the_mark_of_a_new_item_does_not_count_on_another_record() {
        let stub = Stub::new();
        let (tmp, id) = pending("task patch", &stub);
        let root = tmp.path();
        put(root, ONE, "---\ntitle: Initial\nstatus: active\n---\n");
        approved(root, &id, &["--new-item"]);
        let given = get(root, &record_path(&id))["sendApproval"].clone();
        assert_eq!(given["newItem"], true);
        for op in ["task insert", "calendar insert"] {
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("syncing");
            record["attempts"] = json!(1);
            if op == "task insert" {
                // The one it was copied from had the same note and no task.
                record["payload"]["title"] = json!("Other");
            }
            save(root, &record_path(&id), &record);
            let why = held_reason(&shipped(root, VIEW), &id).unwrap();
            let known = "may or may not have been applied";
            assert!(why.contains(known), "{op}: {why}");
            let own = name_of(root, &id).split_once('=').unwrap().1.to_owned();
            let mut marks = vec![given.clone(), json!({"newItem":true})];
            if op == "calendar insert" {
                marks.push(json!({"intent":own,"newItem":true}));
            }
            for mark in marks {
                record["sendApproval"] = mark;
                save(root, &record_path(&id), &record);
                stays(root, &id, known);
                let now = held_reason(&shipped(root, VIEW), &id).unwrap();
                assert_eq!(now, why, "{op}: {record}");
            }
        }
        assert!(stub.calls().is_empty(), "{:?}", stub.calls());
    }

    // The person decides on the call as it is now, so an approval also sends a
    // record that Google asked to try later.
    #[test]
    fn an_approval_does_not_wait_for_the_retry_time() {
        for op in KINDS {
            let stub = Stub::new();
            let (tmp, id) = pending(op, &stub);
            let root = tmp.path();
            let mut record = get(root, &record_path(&id));
            record["status"] = json!("retryNeeded");
            record["attempts"] = json!(1);
            record["lastError"] = json!("rate_limited: test");
            record["nextRetryAt"] = json!("2999-01-01T00:00:00Z");
            save(root, &record_path(&id), &record);
            stays(root, &id, "");
            if get(root, &record_path(&id))["lastError"] != record["lastError"] {
                unreachable!("a held record changed");
            }
            let name = approved(root, &id, &["--not-applied"]);
            sends_once(root, &id, &name);
        }
    }
}

// The desktop would send a blank list ID as is. atask never redirects it to
// the default list: the record is held before any call.
#[cfg(unix)]
#[test]
fn gws_blank_task_list_is_held_without_a_call() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):"---\ntitle: T\n---\n"}}), &stub);
    let root = tmp.path();
    for list in ["", " ", " resolved"] {
        let mut record = insert_record(false, "rec", ONE);
        record["googleTaskListId"] = json!(list);
        save(root, &record_path("rec"), &record);
        held(root, "rec", "invalid ready task list");
        // Nor does a confirmation copy it to the note.
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!("provider_outcome_unknown: cut");
        save(root, &record_path("rec"), &record);
        let intent = ok(root, STATUS)[0]["intent"].as_str().unwrap().to_owned();
        let before = snapshot(root);
        let confirm = [
            "google",
            "confirm",
            "rec",
            "--intent",
            &intent,
            "--remote-id",
            "found",
        ];
        let error = refusal(root, &confirm);
        assert!(error.contains("invalid authBlocked task list"), "{error}");
        assert_eq!(snapshot(root), before);
    }
    assert!(stub.calls().is_empty());
}

const ALL_DAY: &str = "---\ntitle: Holiday\ncalendarStart: '2026-07-21'\n---\n";

fn linked(raw: &str, id: &str) -> String {
    raw.replacen("---\n", &format!("---\ncalendarEventId: {id}\n"), 1)
}

// The rows of a plan as the desktop shapes them, without the queued values.
fn rows(plan: &Value) -> Value {
    let mut rows = plan["actions"].clone();
    for row in rows.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("calendar");
    }
    rows
}

fn actions_for(plan: &Value, id: &str) -> Vec<String> {
    plan["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["eventId"] == id)
        .map(|a| a["action"].as_str().unwrap().to_owned())
        .collect()
}

// The receipt of a confirmed insert names the provider's own event. A note
// that carries that ID, moved or not the original, waits for the drain that
// settles the receipt and is not adopted before it.
#[cfg(unix)]
#[test]
fn gws_receipt_id_is_reserved_until_its_insert_settles() {
    use gws_stub::*;
    for moved in [true, false] {
        let stub = Stub::new();
        let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
        let root = tmp.path();
        queue(root);
        let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        leave_receipt(root, &id, "evt-found");
        if moved {
            fs::remove_file(root.join(ONE)).unwrap();
        }
        put(root, MOVED, &linked(TIMED, "evt-found"));

        let before = snapshot(root);
        let plan = ok(root, PREVIEW);
        assert_eq!(
            actions_for(&plan, "evt-found"),
            ["pending"],
            "moved {moved}: {plan}"
        );
        assert_eq!(plan["actions"], rows(&plan), "a pending row queues nothing");
        refused(root, PUBLISH, WAITS);
        assert_eq!(snapshot(root), before, "moved {moved}");
        // Also if the record was edited and no longer matches the receipt.
        let queued = get(root, &record_path(&id));
        for (field, value) in [
            ("calendar", json!({"summary":"Edited"})),
            ("googleTaskId", json!("evt-other")),
            ("op", json!("calendarDelete")),
        ] {
            let mut damaged = queued.clone();
            damaged[field] = value;
            save(root, &record_path(&id), &damaged);
            let before = snapshot(root);
            let plan = ok(root, PREVIEW);
            assert_eq!(
                actions_for(&plan, "evt-found"),
                ["pending"],
                "{field} {plan}"
            );
            refused(root, PUBLISH, WAITS);
            assert_eq!(snapshot(root), before, "moved {moved} {field}");
        }
        save(root, &record_path(&id), &queued);
        if !moved {
            // The original is still there, so the other note has to give the
            // link back before the receipt can settle.
            assert!(viewed_drain(root, &[])["held"][&id].is_string());
            put(root, MOVED, "---\ntitle: Other\n---\n");
        }
        assert_eq!(ok(root, DRAIN)["synced"], json!([id]), "moved {moved}");
        assert!(stub.calls().is_empty(), "moved {moved}");
        let plan = ok(root, PREVIEW);
        for key in ["inserts", "deletes", "patches", "pending"] {
            assert_eq!(plan["counts"][key], 0, "moved {moved}: {plan}");
        }
    }
}

#[test]
fn all_day_notes_are_listed_while_timed_notes_sync() {
    let aliased = "---\ncalendar_start: 2026-07-22\n---\n";
    let tmp = fixture(&json!({"notes":{
        (ONE):TIMED,(TWO):ALL_DAY,(MOVED):aliased,
        "calendar/linked.md":linked(ALL_DAY, "evt-day")
    }}));
    let root = tmp.path();
    let plan = preview_then_publish(root);
    assert_eq!(
        rows(&plan),
        json!([
            {"relPath":ONE,"action":"insert"},
            {"relPath":TWO,"action":"skipAllDay"},
            {"relPath":MOVED,"action":"skipAllDay"},
            {"relPath":"calendar/linked.md","action":"skipAllDay","eventId":"evt-day"}
        ])
    );
    assert_eq!(plan["counts"]["scanned"], 4);
    assert_eq!(plan["counts"]["skippedAllDay"], 3);
    assert_eq!(plan["held"], json!({}));
    assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 1);
    converged(root, 1, 1);
    // Only a real date is an all-day start. Anything else still stops the scan.
    for bad in ["2026-02-30", "2026-07-21T", "20260721", "tomorrow"] {
        put(root, TWO, &ALL_DAY.replace("2026-07-21", bad));
        refused(root, PREVIEW, "invalid local time");
    }
}

#[test]
fn a_synced_event_is_held_while_its_note_is_all_day() {
    for ignored in [false, true] {
        let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
        let root = tmp.path();
        ok(root, PUBLISH);
        ok(root, DRAIN);
        let timed = fs::read_to_string(root.join(ONE)).unwrap();
        let id = get(root, LEDGER)["events"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        let all_day = timed.replace("2026-07-21T10:00:00Z", "2026-07-21");
        assert_ne!(all_day, timed);
        put(root, ONE, &all_day);
        if ignored {
            put(root, ".maruignore", ONE);
        }
        let state = get(root, STATE);
        let plan = preview_then_publish(root);
        let event = format!("calendarEvent:{id}");
        let reason = plan["held"][&event].as_str().unwrap();
        assert!(reason.contains(ONE), "{plan}");
        assert_eq!(plan["held"].as_object().unwrap().len(), 1, "{plan}");
        assert_eq!(plan["counts"]["deletes"], 0);
        assert_eq!(plan["counts"]["patches"], 0);
        assert_eq!(ok(root, DRAIN)["synced"], json!([]));
        assert_eq!(get(root, STATE), state);
        put(root, ".maruignore", "");
        // The time comes back: nothing to do.
        put(root, ONE, &timed);
        let plan = ok(root, PREVIEW);
        assert_eq!((&plan["actions"], &plan["held"]), (&json!([]), &json!({})));
        // A delete queued while the note had no time is held once it has a date.
        put(root, ONE, &linked("---\ntitle: Initial\n---\n", &id));
        assert_eq!(ok(root, PUBLISH)["counts"]["deletes"], 1);
        let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        put(root, ONE, &all_day);
        if ignored {
            put(root, ".maruignore", ONE);
        }
        let plan = ok(root, PREVIEW);
        let reason = plan["held"][&event].as_str().unwrap();
        let delete = "If that shows no delete of a cancelled event";
        assert!(reason.contains(delete), "{plan}");
        held(root, &queued, ONE);
        assert_eq!(get(root, STATE), state);
        // The printed way to delete the event works.
        put(
            root,
            ONE,
            &all_day.replacen("---\n", "---\nstatus: cancelled\n", 1),
        );
        // The delete that waits is in the view of the drain, not in this one.
        assert_eq!(ok(root, PREVIEW)["counts"]["deletes"], 0);
        assert_eq!(viewed_drain(root, &[])["synced"], json!([queued]));
        assert_eq!(get(root, LEDGER)["events"], json!({}));
    }
}

#[test]
fn an_event_linked_by_several_notes_is_held_until_one_link_remains() {
    let other = "calendar/other.md";
    let copies = [
        ("live", TIMED.to_owned()),
        ("all-day", ALL_DAY.to_owned()),
        ("untimed", "---\ntitle: Copy\n---\n".to_owned()),
        (
            "cancelled",
            TIMED.replacen("---\n", "---\nstatus: cancelled\n", 1),
        ),
        (
            "foreign",
            TIMED.replacen("---\n", "---\ncalendarId: shared\n", 1),
        ),
        ("ignored", TIMED.to_owned()),
    ];
    for (kind, copy) in &copies {
        for (keep, extra) in [(ONE, TWO), (TWO, ONE)] {
            for tracked in [false, true] {
                let case = format!("{kind} {keep} tracked={tracked}");
                let tmp = fixture(&json!({"notes":{(keep):linked(TIMED, "evt-x")}}));
                let root = tmp.path();
                if tracked {
                    assert_eq!(ok(root, PUBLISH)["counts"]["adopted"], 1);
                    // A change that would be patched if the link were unique.
                    let edited = linked(TIMED, "evt-x").replace("Initial", "Edited");
                    put(root, keep, &edited);
                }
                let ledger = root.join(LEDGER);
                let before = fs::read(&ledger).ok();
                put(root, extra, &linked(copy, "evt-x"));
                put(root, other, TIMED);
                if *kind == "ignored" {
                    put(root, ".maruignore", extra);
                }
                let plan = preview_then_publish(root);
                let reason = plan["held"]["calendarEvent:evt-x"].as_str().unwrap();
                assert!(reason.contains(ONE) && reason.contains(TWO), "{case}");
                assert!(
                    actions_for(&plan, "evt-x")
                        .iter()
                        .all(|a| a.starts_with("skip")),
                    "{case} {plan}"
                );
                assert_eq!(plan["counts"]["inserts"], 1, "{case}");
                assert_eq!(fs::read(&ledger).ok(), before, "{case}");
                // One link is removed: the remaining note owns the event again.
                put(root, extra, "---\ntitle: Copy\n---\n");
                let plan = ok(root, PREVIEW);
                let next = if tracked { "patch" } else { "adopt" };
                assert_eq!(actions_for(&plan, "evt-x"), [next], "{case}");
                assert_eq!(plan["held"], json!({}), "{case}");
            }
        }
    }
}

#[test]
fn a_duplicate_link_added_after_queueing_is_held_before_any_send() {
    for (keep, extra) in [(ONE, TWO), (TWO, ONE)] {
        for copy in [TIMED, ALL_DAY, "---\ntitle: Copy\n---\n"] {
            let tmp = fixture(&json!({"notes":{(keep):linked(TIMED, "evt-x")}}));
            let root = tmp.path();
            ok(root, PUBLISH);
            let edited = linked(TIMED, "evt-x").replace("Initial", "Edited");
            put(root, keep, &edited);
            assert_eq!(ok(root, PUBLISH)["counts"]["patches"], 1);
            let queued = pending_for(root, keep)["id"].as_str().unwrap().to_owned();
            put(root, extra, &linked(copy, "evt-x"));
            let plan = ok(root, PREVIEW);
            assert!(plan["held"]["calendarEvent:evt-x"].is_string(), "{plan}");
            held(root, &queued, extra);
            assert_eq!(get(root, STATE)["calls"], json!([]));
            put(root, extra, "---\ntitle: Copy\n---\n");
            assert_eq!(ok(root, DRAIN)["synced"], json!([queued]));
        }
    }
}

#[test]
fn preview_and_replay_hold_the_same_queued_updates() {
    let owner = linked(TIMED, "evt-x").replace("Initial", "Edited");
    let untimed = linked("---\ntitle: Copy\n---\n", "evt-x");
    let broken = untimed.replacen("---\n", "---\ncalendarId: [a, b]\n", 1);
    let all_day = owner.replace("2026-07-21T10:00:00Z", "2026-07-21");
    assert_ne!(all_day, owner);
    let no_copy = "---\ntitle: Copy\n---\n";
    // (owner note, other note, ignored path, path the reason must name)
    let cases = [
        (all_day.as_str(), no_copy, None, ONE),
        (&all_day, no_copy, Some(ONE), ONE),
        (&owner, &untimed, None, TWO),
        (&owner, &untimed, Some(ONE), TWO),
        (&owner, &untimed, Some(TWO), TWO),
        (&owner, &broken, Some(TWO), TWO),
    ];
    for (i, (note, copy, ignored, named)) in cases.into_iter().enumerate() {
        let tmp = fixture(&json!({"notes":{(ONE):linked(TIMED, "evt-x")}}));
        let root = tmp.path();
        ok(root, PUBLISH);
        put(root, ONE, &owner);
        assert_eq!(ok(root, PUBLISH)["counts"]["patches"], 1);
        let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        put(root, ONE, note);
        put(root, TWO, copy);
        put(root, ".maruignore", ignored.unwrap_or_default());
        let plan = ok(root, PREVIEW);
        let reason = plan["held"][&queued].as_str().unwrap_or_default();
        assert!(reason.contains(ONE) && reason.contains(named), "{i} {plan}");
        assert_eq!(held(root, &queued, named)["held"][&queued], reason, "{i}");
        assert_eq!(get(root, STATE)["calls"], json!([]), "{i}");
        // The named note is repaired: both agree that the update may run.
        put(root, ONE, &owner);
        put(root, TWO, no_copy);
        assert_eq!(ok(root, PREVIEW)["held"], json!({}), "{i}");
        assert_eq!(ok(root, DRAIN)["synced"], json!([queued]), "{i}");
    }
}

#[test]
fn an_all_day_note_holds_a_queued_insert_but_not_a_verified_receipt() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    put(root, ONE, ALL_DAY);
    assert!(
        ok(root, PREVIEW)["held"][&queued]
            .as_str()
            .unwrap()
            .contains("all-day")
    );
    held(root, &queued, "all-day");
    assert_eq!(get(root, STATE)["calls"], json!([]));
    // A call that already succeeded still settles locally.
    put(root, ONE, TIMED);
    let before = get(root, &record_path(&queued));
    ok(root, DRAIN);
    fs::write(
        root.join(record_path(&queued)),
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    fs::remove_file(root.join(LEDGER)).unwrap();
    put(root, ONE, ALL_DAY);
    assert_eq!(ok(root, DRAIN)["synced"], json!([queued]));
    assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
}

#[test]
fn a_held_delete_names_the_note_with_an_invalid_start() {
    let tmp = fixture(&json!({"notes":{(ONE):linked(TIMED, "evt-x")}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    put(root, ONE, &linked("---\ntitle: Initial\n---\n", "evt-x"));
    assert_eq!(ok(root, PUBLISH)["counts"]["deletes"], 1);
    let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    fs::remove_file(root.join(ONE)).unwrap();
    put(
        root,
        MOVED,
        &linked("---\ncalendarStart: [a, b]\n---\n", "evt-x"),
    );
    held_unscanned(root, &queued, MOVED);
}

#[test]
fn preview_and_replay_hold_the_same_queued_deletes() {
    let live = linked(TIMED, "evt-a");
    let all_day = linked(ALL_DAY, "evt-a");
    let cancelled = live.replacen("---\n", "---\nstatus: cancelled\n", 1);
    let broken = "---\ncalendarEventId: [a, b]\n---\n";
    // (copy, whether .maruignore matches it, whether the delete is held)
    for (copy, ignored, holds) in [
        (&live, true, true),
        (&all_day, true, true),
        (&all_day, false, true),
        (&cancelled, true, false),
        (&cancelled, false, false),
        (&broken.to_owned(), true, true),
    ] {
        let case = format!("ignored={ignored} {copy}");
        let tmp = queued_delete();
        let root = tmp.path();
        let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
        let before = get(root, STATE);
        put(root, TWO, copy);
        put(root, ".maruignore", if ignored { TWO } else { "" });
        let plan = ok(root, PREVIEW);
        assert_eq!(plan["counts"]["deletes"], 0, "{case}");
        if !holds {
            assert_eq!(plan["held"], json!({}), "{case}");
            assert_eq!(ok(root, DRAIN)["synced"], json!([queued]), "{case}");
            continue;
        }
        let reason = plan["held"][&queued].as_str().unwrap_or_default();
        assert!(reason.contains(TWO), "{case} {plan}");
        assert_eq!(held(root, &queued, TWO)["held"][&queued], reason, "{case}");
        assert_eq!(get(root, STATE), before, "{case}");
        // An unreadable note later in the scan does not change the reason.
        let ignore = fs::read_to_string(root.join(".maruignore")).unwrap();
        put(root, ".maruignore", &format!("{ignore}\ncalendar/zz.md"));
        put(root, "calendar/zz.md", broken);
        let reason = ok(root, PREVIEW)["held"][&queued].clone();
        assert_eq!(held(root, &queued, "")["held"][&queued], reason, "{case}");
        if *copy != broken {
            let both = plan["held"]["calendarEvent:evt-a"].as_str().unwrap();
            assert!(both.contains(ONE) && both.contains(TWO), "{case} {plan}");
        }
    }
}

#[test]
fn removing_the_link_releases_the_event_even_from_an_all_day_note() {
    // The link, not the path, says which note owns an event.
    for note in [ALL_DAY, "---\ntitle: Initial\n---\n"] {
        let tmp = fixture(&json!({"notes":{(ONE):linked(TIMED, "evt-x")}}));
        let root = tmp.path();
        ok(root, PUBLISH);
        put(root, ONE, note);
        let plan = preview_then_publish(root);
        assert_eq!(plan["counts"]["deletes"], 1, "{plan}");
        assert_eq!(plan["held"], json!({}));
        assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(root.join(ONE)).unwrap(), note);
    }
}

// Issue #94: with the list corrected the receipt settles and "b" is no longer held.
#[test]
fn a_note_on_another_list_than_its_receipt_leads_to_the_view() {
    let tmp = pair();
    let root = tmp.path();
    let a = insert_record(false, "a", ONE);
    save(root, &record_path("a"), &a);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
    // The call is done, but its result never reached the record and the note.
    let listed = "---\ntitle: T\ngoogleTaskListId: elsewhere\n---\n";
    put(root, ONE, listed);
    save(root, &record_path("a"), &a);
    save(root, &record_path("b"), &insert_record(false, "b", TWO));
    let view = ok(root, VIEW).to_string();
    assert!(view.contains("names task list"), "{view}");
    assert!(view.contains(NEXT), "{view}");
    assert!(!view.contains("same command again"), "{view}");
    let list = a["googleTaskListId"].as_str().unwrap_or("@default");
    put(root, ONE, &listed.replace("elsewhere", list));
    assert_eq!(viewed_drain(root, &[])["synced"], json!(["a", "b"]));
}

#[test]
fn cancelling_an_all_day_note_sends_the_queued_update_and_then_deletes() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    ok(root, DRAIN);
    let timed = fs::read_to_string(root.join(ONE)).unwrap();
    put(root, ONE, &timed.replace("Initial", "Edited"));
    assert_eq!(ok(root, PUBLISH)["counts"]["patches"], 1);
    let queued = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    let all_day = timed.replace("2026-07-21T10:00:00Z", "2026-07-21");
    put(root, ONE, &all_day);
    held(
        root,
        &queued,
        "set status: cancelled and keep the note at this path. After either change run google drain --dry-run, which shows the next step",
    );
    put(
        root,
        ONE,
        &all_day.replacen("---\n", "---\nstatus: cancelled\n", 1),
    );
    assert_eq!(ok(root, DRAIN)["synced"], json!([queued]));
    assert_eq!(ok(root, PUBLISH)["counts"]["deletes"], 1);
    ok(root, DRAIN);
    assert_eq!(get(root, LEDGER)["events"], json!({}));
}

#[test]
fn preview_lists_inserts_that_wait_for_a_duplicated_owner() {
    // The retry has a saved event ID, but two notes claim it.
    for (first, other) in [("aa", "zz"), ("zz", "aa")] {
        for (ignored, copy) in [(true, TIMED), (false, ALL_DAY)] {
            let tmp = fixture(&json!({"notes":{
                (ONE):linked(TIMED, "U"),
                (TWO):TIMED,
                "calendar/copy.md":linked(copy, "U")
            }}));
            let root = tmp.path();
            if ignored {
                put(root, ".maruignore", "calendar/copy.md");
            }
            let mut retry = insert_record(true, first, ONE);
            retry["status"] = json!("retryNeeded");
            retry["googleTaskId"] = json!("U");
            retry["attempts"] = json!(1);
            retry["lastError"] = json!("write_back_failed: simulated");
            retry["nextRetryAt"] = json!("2000-01-01T00:00:00Z");
            save(root, &record_path(first), &retry);
            save(root, &record_path(other), &insert_record(true, other, TWO));
            assert!(ok(root, PREVIEW)["held"][other].is_string());
            held(root, first, "duplicate backref for U");
            held(root, other, "remains unresolved");
            assert_eq!(get(root, STATE)["calls"], json!([]));
            // Only the duplicate holds the retry.
            fs::remove_file(root.join("calendar/copy.md")).unwrap();
            assert_eq!(ok(root, DRAIN)["held"][first], Value::Null);
        }
    }
}

#[test]
fn preview_does_not_hold_inserts_for_a_receipt_that_settles() {
    let tmp = pair();
    let root = tmp.path();
    ok(root, PUBLISH);
    let one = pending_for(root, ONE);
    let two = pending_for(root, TWO);
    let (one_id, two_id) = (one["id"].as_str().unwrap(), two["id"].as_str().unwrap());
    fs::remove_file(root.join(record_path(two_id))).unwrap();
    ok(root, DRAIN);
    // Interrupted after the call. Its receipt settles before new inserts run.
    save(root, &record_path(one_id), &one);
    save(root, &record_path(two_id), &two);
    assert_eq!(ok(root, PREVIEW)["held"], json!({}));
    assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 2);
}

#[test]
fn a_receipt_settles_on_a_moved_all_day_note_without_a_call() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    let queued = pending_for(root, ONE);
    let id = queued["id"].as_str().unwrap();
    ok(root, DRAIN);
    let state = get(root, STATE);
    let event = state["receipts"][id]["result"].as_str().unwrap();
    save(root, &record_path(id), &queued);
    fs::remove_file(root.join(ONE)).unwrap();
    let note = linked(ALL_DAY, event);
    put(root, MOVED, &note);
    assert!(ok(root, PREVIEW)["held"][id].is_null());
    assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
    assert_eq!(get(root, STATE), state);
    assert_eq!(get(root, LEDGER)["events"][event]["relPath"], MOVED);
    assert_eq!(fs::read_to_string(root.join(MOVED)).unwrap(), note);
    // The event itself stays held while its note is all-day.
    let plan = ok(root, PREVIEW);
    assert!(plan["held"][format!("calendarEvent:{event}")].is_string());
    assert_eq!(plan["counts"]["deletes"], 0);
}

#[test]
fn an_unlinked_queued_patch_names_the_unreadable_note_in_preview_and_drain() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    ok(root, DRAIN);
    let synced = fs::read_to_string(root.join(ONE)).unwrap();
    put(root, ONE, &synced.replace("Initial", "Edited"));
    ok(root, PUBLISH);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    put(root, ONE, TIMED);
    put(root, ".maruignore", "calendar/broken.md");
    put(root, "calendar/broken.md", "---\ntitle: [\n---\n");
    assert!(ok(root, PREVIEW)["held"][&id].is_string());
    held(root, &id, "calendar/broken.md");
}

#[test]
fn preview_reads_the_links_a_receipt_will_write() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let insert = insert_record(true, "aa", ONE);
    save(root, &record_path("aa"), &insert);
    ok(root, DRAIN);
    let event = get(root, STATE)["receipts"]["aa"]["result"].clone();
    // Lose the binding, then queue an update of the event it names.
    put(root, ONE, TIMED);
    fs::remove_file(root.join(LEDGER)).unwrap();
    save(root, &record_path("aa"), &insert);
    let mut patch = insert_record(true, "bb", ONE);
    patch["googleTaskId"] = event;
    save(root, &record_path("bb"), &patch);
    let before = snapshot(root);
    assert_eq!(ok(root, PREVIEW)["held"], json!({}));
    assert_eq!(snapshot(root), before);
    // Simulation must not publish the binding it only projected.
    ok(root, PUBLISH);
    assert_eq!(snapshot(root), before);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["aa", "bb"]));

    // The link the receipt writes back also holds a deletion of its event,
    // which the note on disk does not show yet.
    put(root, ONE, TIMED);
    fs::remove_file(root.join(LEDGER)).unwrap();
    save(root, &record_path("aa"), &insert);
    // Under a new ID, because the patch has a receipt of its own.
    patch["id"] = json!("cc");
    patch["op"] = json!("calendarDelete");
    save(root, &record_path("cc"), &patch);
    let calls = call_count(root);
    let plan = ok(root, PREVIEW);
    let why = plan["held"]["cc"].as_str().expect("held in the preview");
    assert!(why.contains(ONE) && !why.contains("receipt"), "{why}");
    let report = viewed_drain(root, &[]);
    assert_eq!(report["synced"], json!(["aa"]), "{report}");
    assert_eq!(report["held"]["cc"], why);
    assert_eq!(call_count(root), calls);
}

// Issue #99: the view settles the receipt of "aa" on copies, and the retry of "bb"
// reads the disk.
#[test]
fn a_retry_that_needs_a_waiting_receipt_is_offered_after_the_drain() {
    for calendar in [true, false] {
        let note = if calendar {
            TIMED
        } else {
            "---\ntitle: T\n---\n"
        };
        let tmp = fixture(&json!({"notes":{(ONE):note}}));
        let root = tmp.path();
        let insert = insert_record(calendar, "aa", ONE);
        save(root, &record_path("aa"), &insert);
        ok(root, DRAIN);
        let item = get(root, STATE)["receipts"]["aa"]["result"].clone();
        // Lose what the receipt wrote. An update of the item has failed.
        put(root, ONE, note);
        if calendar {
            fs::remove_file(root.join(LEDGER)).unwrap();
        }
        save(root, &record_path("aa"), &insert);
        let mut update = insert_record(calendar, "bb", ONE);
        update["googleTaskId"] = item;
        update["attempts"] = json!(1);
        update["status"] = json!(if calendar { "retryNeeded" } else { "syncing" });
        if calendar {
            update["lastError"] = json!("simulated failure. Run google retry with this id");
        }
        save(root, &record_path("bb"), &update);

        let retry = &["google", "retry", "bb"];
        let why = if calendar {
            "no matching receipt"
        } else {
            "no live link"
        };
        refused(root, retry, why);
        let view = ok(root, VIEW);
        let reason = view["records"][1]["reason"].as_str().unwrap();
        assert!(reason.contains(DRAIN_FIRST), "{reason}");
        assert!(!reason.contains("run google retry"), "{reason}");
        if calendar {
            let plan = ok(root, PREVIEW);
            let reason = plan["held"]["bb"].as_str().unwrap();
            assert!(reason.contains(DRAIN_FIRST), "{plan}");
            assert!(!reason.contains("run google retry"), "{plan}");
        }
        // The drain settles the receipt, and then the retry is what is left.
        let calls = call_count(root);
        let report = run(root, DRAIN);
        assert_eq!(report["synced"], json!(["aa"]), "{report}");
        assert_eq!(call_count(root), calls);
        let reason = report["held"]["bb"].as_str().unwrap();
        assert!(reason.contains("run google retry bb"), "{report}");
        let view = ok(root, VIEW)["records"].to_string();
        assert!(view.contains("run google retry bb"), "{view}");
        assert!(!view.contains(DRAIN_FIRST), "{view}");
        ok(root, retry);
        assert_eq!(ok(root, DRAIN)["synced"], json!(["bb"]));
    }
}

// Here the drain has to send the delete before the path is free for the insert.
#[test]
fn a_retry_that_needs_a_waiting_delete_is_offered_after_the_drain() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    save(root, &record_path("old"), &insert_record(true, "old", ONE));
    ok(root, DRAIN);
    let mut delete = insert_record(true, "aa", ONE);
    delete["op"] = json!("calendarDelete");
    delete["googleTaskId"] = get(root, STATE)["receipts"]["old"]["result"].clone();
    save(root, &record_path("aa"), &delete);
    put(root, ONE, TIMED);
    let mut insert = insert_record(true, "bb", ONE);
    insert["attempts"] = json!(1);
    insert["status"] = json!("retryNeeded");
    insert["lastError"] = json!("simulated failure. Run google retry with this id");
    save(root, &record_path("bb"), &insert);

    let retry = &["google", "retry", "bb"];
    assert!(!cli(root, retry).output().unwrap().status.success());
    let view = ok(root, VIEW);
    let reason = view["records"][1]["reason"].as_str().unwrap();
    assert!(reason.contains(DRAIN_FIRST), "{view}");
    let calls = call_count(root);
    let report = run(root, DRAIN);
    assert_eq!(report["synced"], json!(["aa"]), "{report}");
    assert_eq!(call_count(root), calls + 1);
    let reason = report["held"]["bb"].as_str().unwrap();
    assert!(reason.contains("run google retry bb"), "{report}");
    ok(root, retry);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["bb"]));
}

const WEB: &str = "8a3c5f0e-7a51-4c0b-9b1e-2f6d0c4b9a17";
const LEAVE: &str = "Leave the record as it is. Opening the app can send more than atask shows";

fn web(mut record: Value) -> Value {
    record["webActionId"] = json!(WEB);
    record["createdAt"] = json!("2026-01-01T00:00:00+09:00");
    record["updatedAt"] = record["createdAt"].clone();
    record
}

fn task_note(status: &str) -> String {
    format!("---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n")
}

// Issue #38. Maru acknowledges a web action from its record, so whatever state
// that is in, atask reports it and leaves its bytes alone. Another record in
// the same drain is still sent.
#[test]
fn a_web_record_is_left_to_the_desktop_in_every_state() {
    let upsert = insert_record(false, "web", ONE);
    let mut landed = task_delete("web", "x");
    landed["op"] = json!("complete");
    let due = json!("2020-01-01T00:00:00Z");
    for (at, base, change) in [
        ("ready", &upsert, json!({})),
        (
            "due",
            &upsert,
            json!({"status":"retryNeeded","attempts":1,"nextRetryAt":due}),
        ),
        ("not landed", &landed, json!({"status":"prepared"})),
        (
            "contradictory",
            &landed,
            json!({"status":"prepared","attempts":1}),
        ),
        ("syncing", &landed, json!({"status":"syncing"})),
        ("new syncing", &upsert, json!({"status":"syncing"})),
        (
            "unlinked",
            &upsert,
            json!({"status":"syncing","googleTaskId":"saved"}),
        ),
        (
            "unknown",
            &upsert,
            json!({"status":"authBlocked","attempts":1,
            "lastError":"provider_outcome_unknown: test"}),
        ),
        (
            "unrecognized",
            &upsert,
            json!({"status":"authBlocked","attempts":1,
            "lastError":"something else"}),
        ),
    ] {
        let tmp = fixture(&json!({"notes":{(ONE):task_note("active"),(TWO):TIMED}}));
        let root = tmp.path();
        if base["googleTaskId"] == "" {
            put(root, ONE, TIMED);
        }
        let mut record = web(base.clone());
        for (key, value) in change.as_object().unwrap() {
            record[key] = value.clone();
        }
        let file = record_path("web");
        save(root, &file, &record);
        save(
            root,
            &record_path("plain"),
            &insert_record(true, "plain", TWO),
        );
        let bytes = fs::read(root.join(&file)).unwrap();
        let rows = ok(root, STATUS);
        let row = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id);
        assert_eq!(
            row("plain").unwrap().get("webHold"),
            Some(&Value::Null),
            "{at}"
        );
        assert_eq!(row("web").unwrap()["status"], record["status"], "{at}");
        let listed = row("web").unwrap()["webHold"].clone();
        let name = name_of(root, "web");
        for (drain, named) in [
            (SETTLE_ONLY, &[][..]),
            (SETTLE_ONLY, &[name.as_str()][..]),
            (DRAIN, &[name.as_str()][..]),
            (DRAIN, &[][..]),
        ] {
            let report = viewed(root, drain, named);
            let why = report["held"]["web"].as_str().unwrap();
            assert!(why.contains("belongs to a web action"), "{at}: {why}");
            assert!(why.contains(LEAVE), "{at}: {why}");
            for step in ["google retry", "Sync status"] {
                assert!(!why.contains(step), "{at}: {why}");
            }
            assert_eq!(listed, *why, "{at}");
            assert_eq!(report["discarded"], json!([]), "{at}");
            let sent = drain == DRAIN && named.is_empty();
            assert_eq!(call_count(root), usize::from(sent), "{at}");
            let synced = if sent { json!(["plain"]) } else { json!([]) };
            assert_eq!(report["synced"], synced, "{at}");
        }
        refused(root, &["google", "retry", "web"], LEAVE);
        // Also here, where confirm is not for the fixture's other records.
        let confirm = ["google", "confirm", "--intent=x", "--remote-id=y"];
        refused(root, &[&confirm[..], &["web"]].concat(), LEAVE);
        refused(
            root,
            &[&confirm[..], &["plain"]].concat(),
            "only to provider gws",
        );
        assert_eq!(fs::read(root.join(&file)).unwrap(), bytes, "{at}");
    }
}

// The app leaves the field out of its own records. atask reads null the same
// way, and an empty ID names no action.
// Any other value may name one.
#[test]
fn only_a_web_action_id_holds_a_record() {
    for (id, held) in [
        (Value::Null, false),
        (json!(""), false),
        (json!("legacy-opaque"), true),
        (json!(7), true),
        (json!(false), true),
    ] {
        let tmp = pair();
        let root = tmp.path();
        let mut record = web(insert_record(false, "a", ONE));
        record["webActionId"] = id.clone();
        save(root, &record_path("a"), &record);
        let report = viewed_drain(root, &[]);
        let why = report["held"]["a"].as_str();
        assert_eq!(why.is_some_and(|w| w.contains(LEAVE)), held, "{report}");
        assert_eq!(call_count(root), usize::from(!held), "{id}");
    }
}

#[test]
fn a_synced_web_record_is_history() {
    let tmp = pair();
    let root = tmp.path();
    let mut record = web(task_upsert("x"));
    record["id"] = json!("a");
    record["status"] = json!("synced");
    save(root, &record_path("a"), &record);
    let before = snapshot(root);
    assert_eq!(ok(root, STATUS)[0].get("webHold"), Some(&Value::Null));
    assert_eq!(ok(root, VIEW)["records"][0]["outcome"], "none");
    ok(root, DRAIN);
    assert_eq!(snapshot(root), before);
}

// Waiting for another record's receipt must not hide that this one is not
// atask's to settle.
#[test]
fn a_web_record_behind_another_receipt_keeps_its_own_reason() {
    let tmp = fixture(&json!({"notes":{(ONE):"---\ntitle: T\n---\n"}}));
    let root = tmp.path();
    let first = insert_record(false, "a", ONE);
    save(root, &record_path("a"), &first);
    ok(root, DRAIN);
    let remote = get(root, STATE)["receipts"]["a"]["result"].clone();
    let mut later = web(task_upsert(remote.as_str().unwrap()));
    later["id"] = json!("b");
    later["taskPath"] = json!(ONE);
    let mut plain = later.clone();
    plain["webActionId"] = Value::Null;
    save(root, &record_path("b"), &plain);
    ok(root, DRAIN);
    // As it was after both calls, before either was written down.
    save(root, &record_path("a"), &first);
    save(root, &record_path("b"), &later);
    for drain in [SETTLE_ONLY, DRAIN] {
        let report = viewed(root, drain, &[&name_of(root, "b")]);
        let why = report["held"]["b"].as_str().unwrap();
        assert!(why.contains("record a has a receipt"), "{why}");
        assert!(why.contains(LEAVE), "{why}");
    }
}

// A receipt left by 0.2.0, which sent such records. Neither atask nor the app
// settles it (issue #49), and later receipts for the note wait. A record that no
// longer matches its receipt says so itself, also when it is the only one.
#[test]
fn a_web_record_with_a_receipt_stays_held() {
    let tmp = fixture(&json!({"notes":{(ONE):"---\ntitle: T\n---\n"}}));
    let root = tmp.path();
    let first = insert_record(false, "a", ONE);
    save(root, &record_path("a"), &first);
    ok(root, DRAIN);
    let remote = get(root, STATE)["receipts"]["a"]["result"].clone();
    let mut later = task_upsert(remote.as_str().unwrap());
    later["id"] = json!("b");
    later["taskPath"] = json!(ONE);
    save(root, &record_path("b"), &later);
    ok(root, DRAIN);
    // As it was after both calls, before either was written down.
    put(root, ONE, "---\ntitle: T\n---\n");
    save(root, &record_path("b"), &later);
    for changed in [false, true] {
        let mut record = web(first.clone());
        if changed {
            record["googleTaskListId"] = json!("other");
        }
        save(root, &record_path("a"), &record);
        let before = snapshot(root);
        for drain in [SETTLE_ONLY, DRAIN] {
            let names = [name_of(root, "a"), name_of(root, "b")];
            let report = viewed(root, drain, &[&names[0], &names[1]]);
            for id in ["a", "b"] {
                let why = report["held"][id].as_str().unwrap_or_default();
                assert!(why.contains("Records of web actions"), "{id}: {report}");
            }
            let why = report["held"]["a"].as_str().unwrap();
            assert!(why.contains(LEAVE), "{why}");
            assert_eq!(why.contains("no longer matches"), changed, "{why}");
            let alone = viewed(root, drain, &[&names[0]]);
            assert_eq!(alone["held"]["a"], *why);
            let all = ok(root, VIEW);
            let rows = all["records"].as_array().unwrap();
            let row = rows.iter().find(|r| r["id"] == "a");
            assert_eq!(row.unwrap()["reason"], *why, "{all}");
            assert_eq!(snapshot(root), before);
        }
        let report = viewed_drain(root, &[&name_of(root, "b")]);
        let why = report["held"]["b"].as_str().unwrap();
        assert!(why.contains("record a has a receipt"), "{why}");
        assert_eq!(why.contains("no longer matches"), changed, "{why}");
    }
}

const RELEASE_STEPS: [&str; 4] = [
    "clear lastError",
    "google retry",
    "google drain",
    "google confirm",
];

// The dry run only shows what is held, so it releases nothing.
fn no_release_step(why: &str) {
    let rest = why.replace("google drain --dry-run", "");
    let more = ["Repair", "Restore", "--settle-only"];
    for step in RELEASE_STEPS.into_iter().chain(more) {
        assert!(!rest.contains(step), "{step}: {why}");
    }
}

// The guide keeps both records while a web receipt waits, so the hold names
// what else is wrong with the later one but no step to release it.
#[test]
fn a_record_behind_a_web_receipt_gets_no_release_step() {
    let tmp = fixture(&json!({"notes":{(ONE):"---\ntitle: T\n---\n"}}));
    let root = tmp.path();
    let first = insert_record(false, "a", ONE);
    save(root, &record_path("a"), &first);
    ok(root, DRAIN);
    let remote = get(root, STATE)["receipts"]["a"]["result"].clone();
    let mut later = task_upsert(remote.as_str().unwrap());
    later["id"] = json!("b");
    later["taskPath"] = json!(ONE);
    later["status"] = json!("authBlocked");
    later["attempts"] = json!(1);
    save(root, &record_path("a"), &web(first));
    // An insert already has a reason of its own when the receipt is considered.
    for (error, saved) in [
        ("odd", &remote),
        ("provider_outcome_unknown: x", &remote),
        ("odd", &json!("")),
        ("provider_outcome_unknown: x", &json!("")),
    ] {
        later["lastError"] = json!(error);
        later["googleTaskId"] = saved.clone();
        save(root, &record_path("b"), &later);
        // Only a drain with names waits for the receipt, as a live one does.
        let names = [name_of(root, "a"), name_of(root, "b")];
        let report = viewed_drain(root, &[&names[0], &names[1]]);
        let why = report["held"]["b"].as_str().unwrap();
        let (first, own) = why.split_once(". Also: ").expect(why);
        assert!(first.contains("Leave both records as they are"), "{why}");
        assert!(own.contains("record b has "), "{why}");
        no_release_step(own);
    }
}

// Another insert repeats the reason of the first unfinished one. With the ID
// of the web record last, that reason is set before the receipt is considered.
#[test]
fn an_insert_that_waits_for_one_behind_a_web_receipt_gets_no_release_step() {
    for calendar in [false, true] {
        let tmp = pair();
        let root = tmp.path();
        let first = insert_record(calendar, "z", ONE);
        save(root, &record_path("z"), &first);
        ok(root, DRAIN);
        save(root, &record_path("z"), &web(first));
        let mut stuck = insert_record(calendar, "b", ONE);
        stuck["status"] = json!("authBlocked");
        stuck["attempts"] = json!(1);
        save(root, &record_path("c"), &insert_record(calendar, "c", TWO));
        for error in ["odd", "provider_outcome_unknown: x"] {
            stuck["lastError"] = json!(error);
            save(root, &record_path("b"), &stuck);
            let names = [name_of(root, "b"), name_of(root, "c")];
            let report = viewed_drain(root, &[&names[0], &names[1]]);
            let held = |id: &str| report["held"][id].as_str().unwrap();
            assert!(held("b").contains("record z has a receipt"), "{report}");
            let waits = format!("insert b remains unresolved. {}", held("b"));
            assert_eq!(held("c"), waits);
            no_release_step(&waits);
        }
    }
}

// One with a receipt of its own is held before the inserts are considered.
#[test]
fn an_insert_that_waits_for_a_receipt_behind_a_web_receipt_gets_no_release_step() {
    let tmp = fixture(
        &json!({"notes":{(ONE):"---\ntitle: T\nstatus: active\n---\n",(TWO):"---\ntitle: U\n---\n"}}),
    );
    let root = tmp.path();
    let insert = insert_record(false, "b", ONE);
    save(root, &record_path("b"), &insert);
    ok(root, DRAIN);
    let done = json!({
        "id":"a", "op":"reopen", "status":"ready", "taskPath":ONE,
        "googleTaskId":get(root, STATE)["receipts"]["b"]["result"], "googleTaskListId":"resolved",
    });
    save(root, &record_path("a"), &done);
    assert_eq!(ok(root, DRAIN)["synced"], json!(["a"]));
    save(root, &record_path("a"), &web(done));
    save(root, &record_path("b"), &insert);
    save(root, &record_path("c"), &insert_record(false, "c", TWO));
    let (b, c) = (name_of(root, "b"), name_of(root, "c"));
    let both = viewed_drain(root, &[&b, &c]);
    let why = both["held"]["b"].as_str().unwrap();
    assert!(why.contains("record a has a receipt"), "{both}");
    let waits = format!("insert b remains unresolved. {why}");
    assert_eq!(both["held"]["c"], waits);
    no_release_step(&waits);
    // Also when only the one that waits is named.
    assert_eq!(viewed_drain(root, &[&c])["held"]["c"], waits);
    // Restoring and settling b does not help either once it was changed: the
    // receipt of a still comes first. A changed path no longer shows that.
    for (field, value) in [
        ("payload", json!({"title":"changed"})),
        ("taskPath", json!(TWO)),
        ("googleTaskListId", json!("other")),
    ] {
        let mut changed = insert.clone();
        changed[field] = value;
        save(root, &record_path("b"), &changed);
        let b = name_of(root, "b");
        for names in [&[&b, &c][..], &[&c]] {
            let names: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
            let report = viewed_drain(root, &names);
            let why = report["held"]["c"].as_str().unwrap();
            assert!(
                why.contains("record b no longer matches its receipt"),
                "{why}"
            );
            assert!(why.contains("Record a belongs to a web action"), "{why}");
            no_release_step(why);
        }
    }
}

// The web receipt can also be further up: the last record shares its item with
// the one before it only.
#[test]
fn a_record_behind_another_that_waits_for_a_web_receipt_gets_no_release_step() {
    let tmp = pair();
    let root = tmp.path();
    put(
        root,
        TWO,
        "---
googleTaskId: g2
googleTaskListId: list
---
",
    );
    let mut last = task_upsert("g2");
    last["id"] = json!("c");
    last["taskPath"] = json!(TWO);
    last["googleTaskListId"] = json!("list");
    save(root, &record_path("a"), &web(task_delete("a", "g1")));
    save(root, &record_path("b"), &task_delete("b", "g2"));
    save(root, &record_path("c"), &last);
    let mut state = get(root, STATE);
    for (id, item) in [("a", "g1"), ("b", "g2")] {
        let name = name_of(root, id);
        let intent = name.split_once('=').unwrap().1;
        state["receipts"][id] = json!({"intent":intent,"result":item});
    }
    save(root, STATE, &state);
    let c = name_of(root, "c");
    let report = viewed_drain(root, &[&c]);
    let why = report["held"]["c"].as_str().unwrap();
    assert!(
        why.contains("record b has or would get a receipt")
            && why.contains("Record a belongs to a web action"),
        "{why}"
    );
    no_release_step(why);
}

// An unfinished insert has a reason of its own before any receipt is considered.
// It waits for b only, and b waits for the web record.
#[test]
fn an_unfinished_insert_behind_another_receipt_gets_no_release_step() {
    let tmp = pair();
    let root = tmp.path();
    let task = |id: &str, op: &str, path: &str| {
        json!({
            "id":id, "op":op, "status":"ready", "taskPath":path,
            "googleTaskId":"g", "googleTaskListId":"resolved",
        })
    };
    save(root, &record_path("a"), &web(task("a", "complete", ONE)));
    save(root, &record_path("b"), &task("b", "reopen", TWO));
    let mut state = get(root, STATE);
    for id in ["a", "b"] {
        let name = name_of(root, id);
        let intent = name.split_once('=').unwrap().1;
        state["receipts"][id] = json!({"intent":intent,"result":"g"});
    }
    save(root, STATE, &state);
    let mut insert = insert_record(false, "c", TWO);
    insert["status"] = json!("authBlocked");
    insert["attempts"] = json!(1);
    for error in ["odd", "provider_outcome_unknown: x"] {
        insert["lastError"] = json!(error);
        save(root, &record_path("c"), &insert);
        let report = viewed_drain(root, &[&name_of(root, "c")]);
        let why = report["held"]["c"].as_str().unwrap();
        assert!(why.contains("record b has or would get a receipt"), "{why}");
        assert!(why.contains("Also: "), "{why}");
        no_release_step(why);
    }
    // One that waits for no receipt keeps its own steps.
    insert["taskPath"] = json!("tasks/active/other.md");
    insert["lastError"] = json!("odd");
    save(root, &record_path("c"), &insert);
    let report = viewed_drain(root, &[&name_of(root, "c")]);
    let why = report["held"]["c"].as_str().unwrap();
    assert!(!why.contains("web action"), "{why}");
    assert!(why.contains("clear lastError"), "{why}");
}

// Issue #43. The desktop dropped nothing and nothing was sent, so only the
// web record itself waits for its note.
#[test]
fn a_prepared_web_insert_without_its_note_does_not_hold_others() {
    let tmp = pair();
    let root = tmp.path();
    let mut record = web(insert_record(true, "a", ONE));
    record["status"] = json!("prepared");
    save(root, &record_path("a"), &record);
    save(root, &record_path("b"), &insert_record(true, "b", TWO));
    fs::remove_file(root.join(ONE)).unwrap();
    let before = fs::read(root.join(record_path("a"))).unwrap();
    let report = ok(root, DRAIN);
    assert!(report["held"]["a"].as_str().unwrap().contains(LEAVE));
    assert_eq!(report["synced"], json!(["b"]), "{report}");
    assert_eq!(fs::read(root.join(record_path("a"))).unwrap(), before);
    assert_eq!(call_count(root), 1);
}

// `held` in a calendar plan speaks for calendar records only. A task record is
// judged by the drain view, whatever a receipt settles before it.
#[test]
fn a_calendar_preview_lists_no_task_records() {
    let tmp = pair();
    let root = tmp.path();
    let mut stale = task_upsert("x");
    stale["id"] = json!("task");
    stale["op"] = json!("complete");
    save(root, &record_path("task"), &stale);
    let mut event = insert_record(true, "event", ONE);
    event["status"] = json!("authBlocked");
    event["attempts"] = json!(1);
    save(root, &record_path("event"), &event);
    // Its reason comes from the shared scan of unfinished inserts.
    let mut insert = insert_record(false, "insert", TWO);
    insert["status"] = json!("authBlocked");
    insert["attempts"] = json!(1);
    insert["lastError"] = json!("odd");
    save(root, &record_path("insert"), &insert);
    let plan = ok(root, PREVIEW);
    let listed: Vec<_> = plan["held"].as_object().unwrap().keys().collect();
    assert_eq!(listed, ["event"], "{plan}");
    let report = viewed_drain(root, &[]);
    for id in ["task", "insert"] {
        assert!(report["held"][id].is_string(), "{report}");
    }
}

// A date alone is not a broken time, so the hold says what the note became.
#[test]
fn a_queued_patch_of_an_all_day_note_says_so() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    ok(root, DRAIN);
    let note = fs::read_to_string(root.join(ONE)).unwrap();
    put(root, ONE, &note.replace("Initial", "Edited"));
    ok(root, PUBLISH);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    let event = get(root, &record_path(&id))["googleTaskId"].clone();
    put(root, ONE, &linked(ALL_DAY, event.as_str().unwrap()));
    let report = held(root, &id, "is now an all-day note");
    let why = report["held"][&id].as_str().unwrap();
    assert!(why.contains(ONE) && !why.contains("local time"), "{why}");

    // A saved ID without a ledger entry finds the note by its link, so the
    // note may also have moved. The hold names where it is now.
    let all_day = linked(ALL_DAY, event.as_str().unwrap());
    let calls = call_count(root);
    let mut record = get(root, &record_path(&id));
    record["status"] = json!("retryNeeded");
    record["attempts"] = json!(1);
    record["nextRetryAt"] = json!("2020-01-01T00:00:00Z");
    save(root, &record_path(&id), &record);
    let mut ledger = get(root, LEDGER);
    ledger["events"] = json!({});
    save(root, LEDGER, &ledger);
    fs::remove_file(root.join(ONE)).unwrap();
    put(root, MOVED, &all_day);
    let report = held(root, &id, "is now an all-day note");
    let why = report["held"][&id].as_str().unwrap();
    for part in [MOVED, "Restore a time in calendarStart"] {
        assert!(why.contains(part), "{part}: {why}");
    }
    assert_eq!(call_count(root), calls);
}

// A second insert for one note is held for both. The web one keeps its reason.
#[test]
fn a_web_insert_beside_another_one_keeps_its_reason() {
    for calendar in [true, false] {
        let tmp = pair();
        let root = tmp.path();
        for id in ["a", "b", "c"] {
            let mut record = insert_record(calendar, id, ONE);
            if id == "b" {
                record = web(record);
            }
            save(root, &record_path(id), &record);
        }
        let before = snapshot(root);
        let report = ok(root, DRAIN);
        assert!(report["held"]["b"].as_str().unwrap().contains(LEAVE));
        for id in ["a", "c"] {
            assert!(report["held"][id].is_string(), "{report}");
        }
        assert_eq!(snapshot(root), before);
    }
}

// Maru writes no web action for the calendar, but a changed or later format
// must not let calendar sync remove one, or a confirmed update send one.
#[test]
fn calendar_commands_leave_a_web_record_alone() {
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    entry["relPath"] = json!(ONE);
    let live = TIMED.replace("title:", "calendarEventId: evt-a\ntitle:");
    let cancelled = live.replace("title:", "status: cancelled\ntitle:");
    let tmp = fixture(&json!({"notes":{(ONE):cancelled},
        "ledger":{"schema":1,"events":{"evt-a":entry}}}));
    let root = tmp.path();
    ok(root, PUBLISH);
    let deletion = web(pending_for(root, ONE));
    let id = deletion["id"].as_str().unwrap();
    save(root, &record_path(id), &deletion);
    put(root, ONE, &live);
    for args in [PREVIEW, PUBLISH] {
        assert_eq!(ok(root, args)["superseded"], json!([]), "{args:?}");
        assert_eq!(get(root, &record_path(id)), deletion);
    }
    assert!(
        ok(root, DRAIN)["held"][id]
            .as_str()
            .unwrap()
            .contains(LEAVE)
    );

    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let mut record = web(persisted_insert(root, "retryNeeded"));
    let id = record["id"].as_str().unwrap().to_owned();
    record["nextRetryAt"] = json!("2020-01-01T00:00:00Z");
    save(root, &record_path(&id), &record);
    put(root, ONE, &linked(TIMED, "desktop-event"));
    save(root, &record_path("z"), &insert_record(true, "z", ONE));
    let before = snapshot(root);
    let report = ok(root, DRAIN);
    for id in [id.as_str(), "z"] {
        let why = report["held"][id].as_str().unwrap();
        assert!(why.contains(LEAVE), "{id}: {why}");
    }
    assert_eq!(snapshot(root), before);
}

#[cfg(unix)]
#[test]
fn a_live_web_record_of_unknown_outcome_offers_no_command() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    let mut record = web(insert_record(false, "a", ONE));
    record["status"] = json!("authBlocked");
    record["attempts"] = json!(1);
    record["lastError"] = json!("provider_outcome_unknown: test");
    save(root, &record_path("a"), &record);
    let report = viewed_drain(root, &[&name_of(root, "a")]);
    let why = report["held"]["a"].as_str().unwrap();
    assert!(
        why.contains(LEAVE) && !why.contains("google confirm"),
        "{why}"
    );
    // Also with an old intent, whose own advice is to run confirm again.
    let status = ok(root, STATUS);
    let said = status[0]["lastError"].as_str().unwrap();
    assert!(said.ends_with("Its text is in the record file"), "{said}");
    let shown = status[0]["intent"].as_str().unwrap().to_owned();
    for intent in [&shown, "old"] {
        let args = ["google", "confirm", "--intent", intent, "--remote-id=item"];
        refused(root, &[&args[..], &["a"]].concat(), LEAVE);
    }
    assert_eq!(get(root, &record_path("a")), record);
    // A missing note has a reason of its own, which must not add the command.
    let mut event = insert_record(true, "a", "tasks/active/gone.md");
    for key in ["webActionId", "status", "attempts", "lastError"] {
        event[key] = record[key].clone();
    }
    save(root, &record_path("a"), &event);
    let report = viewed_drain(root, &[&name_of(root, "a")]);
    let plan = ok(root, PREVIEW);
    assert_eq!(plan["held"]["a"], pointer("a"), "{plan}");
    let why = report["held"]["a"].as_str().unwrap();
    assert!(
        why.contains(LEAVE) && !why.contains("google confirm"),
        "{why}"
    );
    assert!(stub.calls().is_empty());
}

// Only its web action keeps this record from being sent.
#[cfg(unix)]
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the test switch")]
fn a_live_drain_sends_the_plain_record_beside_a_ready_web_record() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TASK,(TWO):TASK}}), &stub);
    let root = tmp.path();
    let mut record = insert_record(false, "web", ONE);
    save(root, &record_path("web"), &record);
    save(
        root,
        &record_path("plain"),
        &insert_record(false, "plain", TWO),
    );
    for row in ok(root, VIEW)["records"].as_array().unwrap() {
        assert_eq!(row["outcome"], "send", "{row}");
    }
    record = web(record);
    save(root, &record_path("web"), &record);
    let bytes = fs::read(root.join(record_path("web"))).unwrap();
    let names = [name_of(root, "web"), name_of(root, "plain")];
    let report = viewed_drain(root, &[&names[0], &names[1]]);
    assert_eq!(report["synced"], json!(["plain"]), "{report}");
    let view = ok(root, VIEW).to_string();
    assert!(view.contains(LEAVE), "{view}");
    assert_eq!(fs::read(root.join(record_path("web"))).unwrap(), bytes);
    let calls = stub.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(format!("{calls:?}").contains("tasks"), "{calls:?}");
}

// The error says what each option is for, and leads to no command that is
// refused too, also in a live workspace.
#[test]
fn calendar_sync_options_that_do_not_go_together_are_a_usage_error() {
    const PLAN: &str = "--plan goes only with --simulate.";
    const MODES: &str = "--dry-run and --simulate do not go together.";
    const ROOT_USAGE: &str = "Usage: atask [OPTIONS] <COMMAND>\n";
    let tmp = fixture(&parse(INITIAL));
    let before = snapshot(tmp.path());
    for (options, why) in [
        (&["--plan", "x"][..], PLAN),
        (&["--dry-run", "--plan", "x"], PLAN),
        (&["--plan", "x", "--dry-run"], PLAN),
        (&["--dry-run", "--simulate"], MODES),
        (&["--simulate", "--dry-run"], MODES),
        (&["--dry-run", "--simulate", "--plan", "x"], MODES),
        (&["--simulate", "--dry-run", "--plan", "x"], MODES),
    ] {
        let args = [&["calendar", "sync"], options].concat();
        // Refused before the workspace is opened: a missing one changes nothing.
        let missing = cli(&tmp.path().join("missing"), &args).output().unwrap();
        let out = cli(tmp.path(), &args).output().unwrap();
        assert_eq!(missing, out, "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {error}");
        for part in [
            why,
            "--simulate publishes a plan. With provider: gws it needs --plan with the fingerprint of a reviewed preview",
            "For a preview, use --dry-run without --simulate and --plan",
        ] {
            assert!(error.contains(part), "{args:?}: {error}");
        }
        assert!(error.contains(ROOT_USAGE), "{args:?}: {error}");
    }
    // Other errors in the same options come from clap and repeat none of them.
    for (options, why) in [
        (&[][..], "--dry-run"),
        (&["--dry-run", "--simulate=false"], "'false'"),
        (
            &["--dry-run", "--simulate", "--plan", "x", "--wrong"],
            "'--wrong'",
        ),
        (&["--plan", "x", "--wrong"], "'--wrong'"),
        (&["--dry-run", "--simulat"], "'--simulat'"),
        (&["--dry-run", "--pla", "x"], "'--pla'"),
        (&["--simulate", "--dry-ru"], "'--dry-ru'"),
    ] {
        let args = [&["calendar", "sync"], options].concat();
        let out = cli(tmp.path(), &args).output().unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {error}");
        for part in [why, "Usage: atask calendar sync [OPTIONS]\n"] {
            assert!(error.contains(part), "{args:?}: {error}");
        }
        assert!(!error.contains("tip:"), "{args:?}: {error}");
    }
    // Before `sync` the option is an error of `calendar`.
    for option in ["--simulat", "--pla"] {
        let args = ["calendar", option, "sync", "--dry-run"];
        let out = cli(tmp.path(), &args).output().unwrap();
        let error = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {error}");
        assert!(error.contains(&format!("'{option}'")), "{error}");
        assert!(!error.contains("tip:"), "{args:?}: {error}");
    }
    // Other commands keep the tip of clap.
    let out = cli(tmp.path(), &["google", "drain", "--dry-ru"])
        .output()
        .unwrap();
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(error.contains("tip:"), "{error}");
    assert_eq!(snapshot(tmp.path()), before);
}

#[cfg(unix)]
fn publish_reviewed(plan: &Value) -> Vec<&str> {
    let mut args = PUBLISH.to_vec();
    args.extend(["--plan", plan["fingerprint"].as_str().unwrap()]);
    args
}

#[cfg(unix)]
const CHANGED: &str = "no longer the one you reviewed";
#[cfg(unix)]
const UNREVIEWED: &str = "only a plan that a person reviewed is published";
/// Why the real client publishes no plan while a record waits.
#[cfg(unix)]
const WAITS: &str = "is not settled, so nothing was queued or changed";

// With --plan only the plan that was reviewed is queued, value for value, and a
// refusal changes neither the outbox nor the ledger.
#[cfg(unix)]
#[test]
fn a_publication_takes_only_the_reviewed_plan() {
    let stub = gws_stub::Stub::new();
    takes_only_the_reviewed_plan(fixture);
    takes_only_the_reviewed_plan(|case| gws_stub::live(case, &stub));
    assert!(stub.calls().is_empty());
}

#[cfg(unix)]
fn takes_only_the_reviewed_plan(workspace: impl Fn(&Value) -> TempDir) {
    let mut case = parse(TRACKED);
    case["notes"][ONE] = json!(TIMED);
    case["notes"]["calendar/adopted.md"] = json!(linked(TIMED, "evt-adopted"));
    let tmp = workspace(&case);
    let root = tmp.path();
    let live = live_client(root).is_some();
    let plan = ok(root, PREVIEW);
    for key in ["inserts", "patches", "adopted"] {
        assert_ne!(plan["counts"][key], 0, "{key}: {plan}");
    }
    // One of the notes is not cancelled, which holds its delete with the real client.
    assert_eq!(
        plan["counts"]["deletes"],
        if live { 2 } else { 3 },
        "{plan}"
    );
    assert_eq!(plan["moves"], Value::Null);
    if !live {
        let mut published = plan["actions"].as_array().unwrap().clone();
        published.retain(|a| a["action"] != "skipForeign");
        let values = json!([plan["destination"], published]).to_string();
        assert_eq!(plan["fingerprint"], hash(&values));
    }
    assert_eq!(ok(root, PREVIEW), plan);
    let bare: Vec<_> = [PUBLISH, &["--destination", "team"]].concat();
    refused(root, &[&bare[..], &["--plan", ""]].concat(), CHANGED);

    // Only a queued value differs, then only the path of an insert, then the
    // note of an adoption, then the destination.
    let reviewed = publish_reviewed(&plan);
    for edit in [
        TIMED.replace("Initial", "Edited"),
        TIMED.replace("10:00", "10:30"),
        "---\ntitle: Initial\n---\n".to_owned(),
    ] {
        put(root, ONE, &edit);
        refused(root, &reviewed, CHANGED);
    }
    put(root, ONE, TIMED);
    // The new name keeps the note's place in the scan, so nothing but the path
    // of the insert differs. A tracked note that moves is no action, but the
    // plan lists it, since publishing changes its ledger entry.
    let moved = ONE.replace(".md", "-moved.md");
    fs::rename(root.join(ONE), root.join(&moved)).unwrap();
    refused(root, &reviewed, CHANGED);
    fs::rename(root.join(&moved), root.join(ONE)).unwrap();
    let (tracked, elsewhere) = ("tasks/active/a.md", "calendar/a.md");
    fs::rename(root.join(tracked), root.join(elsewhere)).unwrap();
    refused(root, &reviewed, CHANGED);
    let moving = ok(root, PREVIEW);
    assert_eq!(moving["actions"], plan["actions"]);
    let row = json!([{"eventId":"evt-a","from":tracked,"to":elsewhere}]);
    assert_eq!(moving["moves"], row);
    fs::rename(root.join(elsewhere), root.join(tracked)).unwrap();
    put(root, "calendar/adopted.md", "---\ntitle: Other\n---\n");
    refused(root, &reviewed, CHANGED);
    put(root, "calendar/adopted.md", &linked(TIMED, "evt-adopted"));
    let config = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
    let other = config.replace(DEFAULT, "new@calendar.example.invalid");
    assert_ne!(config, other);
    put(root, "workspace.config.yaml", &other);
    refused(root, &reviewed, CHANGED);
    put(root, "workspace.config.yaml", &config);

    // A plan of inserts alone names no calendar, so its destination counts too.
    let insert = workspace(&json!({"notes":{(ONE):TIMED}}));
    let only = ok(insert.path(), PREVIEW);
    put(insert.path(), "workspace.config.yaml", &{
        let path = insert.path().join("workspace.config.yaml");
        let config = fs::read_to_string(path).unwrap();
        config.replace(DEFAULT, "new@calendar.example.invalid")
    });
    assert_eq!(ok(insert.path(), PREVIEW)["actions"], only["actions"]);
    refused(insert.path(), &publish_reviewed(&only), CHANGED);

    let mut published = ok(root, &reviewed);
    published["dryRun"] = json!(true);
    assert_eq!(published, plan);
    let mut queued: Vec<_> = ok(root, STATUS)
        .as_array()
        .unwrap()
        .iter()
        .map(|row| get(root, row["recordFile"].as_str().unwrap()))
        .map(|r| json!([r["op"], r["taskPath"], r["googleTaskId"], r["calendar"]]).to_string())
        .collect();
    let mut wanted: Vec<_> = plan["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| {
            let op = match a["action"].as_str().unwrap() {
                "insert" | "patch" => "calendarUpsert",
                "delete" => "calendarDelete",
                _ => return None,
            };
            let id = a["eventId"].as_str().unwrap_or("");
            Some(json!([op, a["relPath"], id, a["calendar"]]).to_string())
        })
        .collect();
    queued.sort();
    wanted.sort();
    assert_eq!(queued, wanted);
}

// The real client takes no plan that nobody reviewed. One plan stands for one
// state of the ledger, also if its actions stay the same.
#[cfg(unix)]
#[test]
fn gws_publishes_no_plan_that_nobody_reviewed() {
    use gws_stub::*;
    let stub = Stub::new();
    let mut all = parse(TRACKED);
    all["notes"][ONE] = json!(TIMED);
    let adopted = json!({"notes":{(ONE):linked(TIMED, "evt-adopted")}});
    let none = json!({"notes":{}});
    for (case, listed) in [(&all, 3), (&adopted, 1), (&none, 0)] {
        let tmp = live(case, &stub);
        let root = tmp.path();
        let plan = ok(root, PREVIEW);
        assert!(
            plan["actions"].as_array().unwrap().len() >= listed,
            "{plan}"
        );
        let named = [PUBLISH, &["--destination", "team"]].concat();
        refused(root, &named, UNREVIEWED);
        shipped_refused(root, &named, UNREVIEWED);
        // `cli` adds the reviewed plan to these arguments, and a person may not.
        let before = snapshot(root);
        for mut bare in [cli(root, &[]), shipped_cli(root, &[])] {
            let out = bare.args(PUBLISH).output().unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && error.contains(UNREVIEWED),
                "{error}"
            );
        }
        assert_eq!(snapshot(root), before);

        if case == &all {
            let mut ledger = get(root, LEDGER);
            let entry = &mut ledger["events"]["evt-a"];
            entry["syncedAt"] = json!("2026-07-21T09:00:00+09:00");
            save(root, LEDGER, &ledger);
            assert_eq!(ok(root, PREVIEW)["actions"], plan["actions"]);
            shipped_refused(root, &publish_reviewed(&plan), CHANGED);
        }
    }
    assert!(stub.calls().is_empty());
}

// An adoption and a move change only the ledger, so nothing is approved.
#[cfg(unix)]
#[test]
fn gws_publishes_a_plan_without_a_call_and_approves_nothing() {
    use gws_stub::*;
    let stub = Stub::new();
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    let note = parse(TRACKED)["notes"]["tasks/active/a.md"].clone();
    entry["relPath"] = json!(ONE);
    let tmp = live(
        &json!({"notes":{(MOVED):note,(TWO):linked(TIMED, "evt-adopted")},
            "ledger":{"schema":1,"events":{"evt-a":entry}}}),
        &stub,
    );
    let root = tmp.path();
    let plan = shipped(root, PREVIEW);
    assert_eq!(plan["counts"]["adopted"], 1, "{plan}");
    let row = json!([{"eventId":"evt-a","from":ONE,"to":MOVED}]);
    assert_eq!(plan["moves"], row);
    shipped(root, &publish_reviewed(&plan));
    assert_eq!(shipped(root, STATUS), json!([]));
    let events = get(root, LEDGER)["events"].clone();
    assert_eq!(events["evt-a"]["relPath"], MOVED);
    assert_eq!(events["evt-adopted"]["relPath"], TWO);
    let after = shipped(root, PREVIEW);
    assert_eq!(
        (&after["actions"], &after["moves"]),
        (&json!([]), &Value::Null)
    );
    assert!(stub.calls().is_empty());
}

// Settling an old receipt can free an insert the reviewed plan left out.
#[cfg(unix)]
#[test]
fn gws_refuses_a_plan_made_before_an_old_receipt_was_settled() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED}}), &stub);
    let root = tmp.path();
    queue(root);
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    leave_receipt(root, &id, "evt-found");
    let queued = get(root, &record_path(&id));
    put(root, TWO, TIMED);
    let intact = ok(root, PREVIEW);
    assert_eq!(intact["counts"]["inserts"], 0, "{intact}");
    let mut damaged = queued.clone();
    damaged["calendar"]["summary"] = json!("Edited");
    save(root, &record_path(&id), &damaged);

    let old = ok(root, PREVIEW);
    assert_eq!(old["counts"]["inserts"], 0, "{old}");
    refused(root, &publish_reviewed(&old), WAITS);
    save(root, &record_path(&id), &queued);
    let report = viewed(root, SETTLE_ONLY, &[&name_of(root, &id)]);
    assert_eq!(report["synced"], json!([id]));

    for plan in [&intact, &old] {
        refused(root, &publish_reviewed(plan), CHANGED);
    }
    let new = ok(root, PREVIEW);
    assert_eq!(new["counts"]["inserts"], 1, "{new}");
    assert_ne!(new["fingerprint"], old["fingerprint"]);
    ok(root, &publish_reviewed(&new));
    assert_eq!(pending_for(root, TWO)["calendar"]["summary"], "Initial");
    assert!(stub.calls().is_empty());
}

// A record that waits keeps the real client from publishing, whatever it is
// for. The fixture still publishes beside it, and checks a plan it is given.
#[cfg(unix)]
#[test]
fn only_gws_waits_for_the_outbox_before_it_publishes() {
    use gws_stub::*;
    let stub = Stub::new();
    let case = json!({"notes":{(ONE):TIMED}});
    let mut web = insert_record(true, "web", TWO);
    web["webActionId"] = json!("web-1");
    let mut task = task_delete("m", "task-m");
    for record in [&web, &task] {
        let id = record["id"].as_str().unwrap();
        let (real, fake) = (live(&case, &stub), fixture(&case));
        for root in [real.path(), fake.path()] {
            save(root, &record_path(id), record);
        }
        let plan = ok(real.path(), PREVIEW);
        let reviewed = publish_reviewed(&plan);
        let why = format!("outbox record {id} {WAITS}");
        refused(real.path(), &reviewed, &why);
        refused(
            real.path(),
            &reviewed,
            "only the desktop app (Maru) may settle",
        );
        shipped_refused(real.path(), &reviewed, &why);
        queue(fake.path());
    }
    task["status"] = json!("synced");
    let real = live(&case, &stub);
    save(real.path(), &record_path("m"), &task);
    assert_eq!(ok(real.path(), PUBLISH)["counts"]["inserts"], 1);

    let fake = fixture(&case);
    let plan = ok(fake.path(), PREVIEW);
    put(fake.path(), ONE, &TIMED.replace("Initial", "Edited"));
    refused(fake.path(), &publish_reviewed(&plan), CHANGED);
    queue(fake.path());
    assert!(stub.calls().is_empty());
}

// The first live run of docs/live-run.md as people run it, without the switch of
// these tests, from a workspace that names no provider and has no fixture file.
#[cfg(unix)]
#[test]
fn gws_first_live_run_sends_the_reviewed_plan_once() {
    use gws_stub::*;
    let stub = Stub::new();
    const THREE: &str = "tasks/active/three.md";
    let mut events = json!({});
    for (event, path) in [("evt-patch", TWO), ("evt-delete", THREE)] {
        events[event] = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        events[event]["relPath"] = json!(path);
    }
    let edited = linked(&TIMED.replace("Initial", "Edited"), "evt-patch");
    let gone = linked(TIMED, "evt-delete").replacen("---\n", "---\nstatus: cancelled\n", 1);
    let tmp = live(
        &json!({"notes":{(ONE):TIMED,(TWO):edited,(THREE):gone},
            "ledger":{"schema":1,"events":events}}),
        &stub,
    );
    let root = tmp.path();
    let configured = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
    let plain: String = configured
        .lines()
        .filter(|l| {
            !["provider:", "gws_"]
                .iter()
                .any(|k| l.trim().starts_with(k))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    put(root, "workspace.config.yaml", &plain);
    save(
        root,
        &record_path("done"),
        &json!({"id":"done","op":"delete","taskPath":TWO,"googleTaskId":"T","status":"synced"}),
    );
    // Before the provider is set atask has nothing to inspect.
    shipped_refused(root, VIEW, "atask-fixture.json");
    put(root, "workspace.config.yaml", &configured);
    let outcomes = || -> Vec<Value> {
        let view = shipped(root, VIEW);
        let rows = view["records"].as_array().unwrap().iter();
        rows.map(|r| r["outcome"].clone()).collect()
    };
    assert_eq!(outcomes(), [json!("none")]);
    let plan = shipped(root, PREVIEW);
    // Without the plan it is refused, and so is a second publication.
    let bare = [PUBLISH, &["--destination", "team"]].concat();
    shipped_refused(root, &bare, UNREVIEWED);
    shipped(root, &publish_reviewed(&plan));
    shipped_refused(root, &publish_reviewed(&plan), WAITS);
    let sum = ["inserts", "patches", "deletes"].map(|k| plan["counts"][k].as_u64().unwrap());
    assert_eq!(sum, [1, 1, 1], "{plan}");
    assert_eq!(plan["held"], json!({}));
    // The names to approve, or none unless the records that are not
    // done are, one to one, the inserts, patches and deletes of the plan.
    let compared = || -> Option<Vec<String>> {
        let (view, rows) = (shipped(root, VIEW), shipped(root, STATUS));
        let open = view["records"].as_array().unwrap().iter();
        let open: Vec<_> = open.filter(|r| r["outcome"] != "none").collect();
        let mut actions = plan["actions"].as_array().unwrap().clone();
        if open.len() as u64 != sum.iter().sum::<u64>() {
            return None;
        }
        for send in &open {
            if send["outcome"] != "send" || !send["reason"].is_null() {
                return None;
            }
            let mut row = rows.as_array().unwrap().iter();
            let row = row.find(|r| r["id"] == send["id"]).unwrap();
            let record = get(root, &record_path(row["id"].as_str().unwrap()));
            let at = actions.iter().position(|a| {
                let op = match a["action"].as_str().unwrap() {
                    "insert" | "patch" => "calendarUpsert",
                    "delete" => "calendarDelete",
                    _ => return false,
                };
                row["op"] == op
                    && row["taskPath"] == a["relPath"]
                    && row["calendarId"] == plan["destination"]
                    && row["googleTaskId"].as_str().unwrap() == a["eventId"].as_str().unwrap_or("")
                    && record["calendar"] == a["calendar"]
                    && record["sendApproval"]["plan"] == plan["fingerprint"]
            })?;
            actions.remove(at);
        }
        let names = open.iter().map(|r| r["name"].as_str().unwrap().to_owned());
        Some(names.collect())
    };
    let approved = compared().expect("the outbox is the plan");
    let names: Vec<_> = approved.iter().map(String::as_str).collect();
    // One record is gone before the drain. The approved command is refused, and
    // the rest is no longer the plan, although a view gives valid names for it.
    let lost = root.join(record_path(names[0].split_once('=').unwrap().0));
    let saved = fs::read(&lost).unwrap();
    fs::remove_file(&lost).unwrap();
    let drain = [DRAIN, &["--"], names.as_slice()].concat();
    shipped_refused(root, &drain, "Nothing was sent or changed");
    let left = shipped(root, VIEW);
    let left = left["records"].as_array().unwrap().iter();
    assert_eq!(left.filter(|r| r["outcome"] == "send").count(), 2);
    assert_eq!(compared(), None);
    // The same for a record that no longer has the values of the plan.
    let mut other: Value = serde_json::from_slice(&saved).unwrap();
    other["taskPath"] = json!("tasks/active/other.md");
    fs::write(&lost, other.to_string()).unwrap();
    assert_eq!(compared(), None);
    assert!(stub.calls().is_empty());
    fs::write(&lost, saved).unwrap();
    assert_eq!(compared().unwrap(), approved);
    let approval = |name: &&str| {
        let id = name.split_once('=').unwrap().0;
        get(root, &record_path(id))["sendApproval"].clone()
    };
    for name in &names {
        let given = approval(name);
        assert_eq!(given["intent"], name.split_once('=').unwrap().1);
        assert_eq!(given["plan"], plan["fingerprint"]);
    }
    let report = shipped(root, &drain);
    assert_eq!(report["synced"].as_array().unwrap().len(), 3, "{report}");
    assert_eq!(report["held"], json!({}));
    assert!(names.iter().all(|name| approval(name).is_null()));
    shipped_refused(root, &drain, "Nothing was sent or changed");
    let after = shipped(root, PREVIEW);
    for key in ["inserts", "patches", "deletes", "pending"] {
        assert_eq!(after["counts"][key], 0, "{after}");
    }
    assert_eq!(after["held"], plan["held"]);
    assert!(outcomes().iter().all(|o| *o == "none"));
    assert_eq!(stub.calls().len(), 3);
}

#[cfg(unix)]
const TWO_EVENTS: &str = "one event at most";
#[cfg(unix)]
const OTHER_CALENDAR: &str = "a note has the same event ID and names calendar \"other\"";

// The notes and the events of the ledger that the delete of the first event finds,
// and what holds it. Nothing holds those without a reason. The paths of gone notes
// are compared by their text, so this is the same on every volume.
#[cfg(unix)]
fn deletes() -> Vec<(&'static str, Value, Value, &'static str)> {
    const TEXT: &str = "tasks/active/Größe.md";
    const SPELLED: &str = "tasks/active/GRÖSSE.md";
    const LOST: &str = "may still belong to that note";
    let entry = |path: &str| {
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(path);
        entry
    };
    let off = |note: &str| note.replacen("---\n", "---\nstatus: cancelled\n", 1);
    let on = |note: &str, id: &str| {
        let calendar = format!("---\ncalendarId: {id}\n");
        note.replacen("---\n", &calendar, 1)
    };
    let (own, day) = (linked(TIMED, "evt-a"), linked(ALL_DAY, "evt-a"));
    let plain = "---\ntitle: Initial\n---\n";
    let mut foreign = entry(ONE);
    foreign["calendarId"] = json!("earlier@example.com");
    let good = json!({"evt-a": entry(ONE)});
    vec![
        ("cancelled", json!({(ONE): off(&own)}), good.clone(), ""),
        ("all day", json!({(ONE): off(&day)}), good.clone(), ""),
        (
            "no time",
            json!({(ONE): off(&linked(plain, "evt-a"))}),
            good.clone(),
            "",
        ),
        ("moved", json!({(TWO): off(&own)}), good.clone(), ""),
        ("gone", json!({(TWO): plain}), good.clone(), ""),
        // The note may still need the event.
        ("lost link", json!({(ONE): TIMED}), good.clone(), LOST),
        (
            "no link, no time",
            json!({(ONE): plain}),
            good.clone(),
            LOST,
        ),
        (
            "no link, all day",
            json!({(ONE): ALL_DAY}),
            good.clone(),
            LOST,
        ),
        (
            "no link, cancelled",
            json!({(ONE): off(TIMED)}),
            good.clone(),
            LOST,
        ),
        (
            "another link",
            json!({(ONE): linked(TIMED, "evt-new")}),
            good.clone(),
            LOST,
        ),
        (
            "moved, and another note there",
            json!({(ONE): plain, (TWO): off(&own)}),
            good.clone(),
            LOST,
        ),
        (
            "not cancelled",
            json!({(ONE): linked(plain, "evt-a")}),
            good.clone(),
            "is not cancelled. Leave",
        ),
        (
            "linked twice",
            json!({(ONE): off(&own), (TWO): off(&own)}),
            good.clone(),
            "more than one note has this event",
        ),
        (
            "another calendar",
            json!({(ONE): on(&off(&own), "other")}),
            good.clone(),
            OTHER_CALENDAR,
        ),
        // The note on the other calendar has another event, so it is no second link.
        (
            "linked twice, once on another calendar",
            json!({(ONE): off(&own), (TWO): on(&off(&own), "other")}),
            good.clone(),
            OTHER_CALENDAR,
        ),
        // The draft names the moved note, and the other one is at its old path.
        (
            "moved, and its ID on another calendar at the old path",
            json!({(ONE): on(&off(&own), "other"), (TWO): off(&own)}),
            good.clone(),
            OTHER_CALENDAR,
        ),
        (
            "no folder",
            json!({(TWO): plain}),
            json!({"evt-a": entry("tasks/backlog/one.md")}),
            "tasks/backlog",
        ),
        (
            "no Google ID",
            json!({(TWO): plain}),
            json!({"evt a": entry(ONE)}),
            "cannot be a Google ID",
        ),
        // The note has another event, also if it is gone.
        (
            "two events",
            json!({(ONE): off(&own)}),
            json!({"evt-a": entry(ONE), "evt-b": entry(ONE)}),
            TWO_EVENTS,
        ),
        (
            "two events, one on another calendar",
            json!({(TWO): plain}),
            json!({"evt-a": entry(ONE), "evt-b": foreign}),
            TWO_EVENTS,
        ),
        (
            "two events, spelled apart",
            json!({(TWO): plain}),
            json!({"evt-a": entry(TEXT), "evt-b": entry(SPELLED)}),
            TWO_EVENTS,
        ),
        (
            "moved to the path of another event",
            json!({(TWO): off(&own)}),
            json!({"evt-a": entry(ONE), "evt-b": entry(TWO)}),
            TWO_EVENTS,
        ),
        (
            "ignored, and moved to the path of another event",
            json!({(TWO): off(&own)}),
            json!({"evt-a": entry(ONE), "evt-b": entry(TWO)}),
            TWO_EVENTS,
        ),
    ]
}

// The plan names what holds the delete of an event, and no reason asks to change
// a link.
#[cfg(unix)]
#[test]
fn gws_says_what_holds_a_delete() {
    use gws_stub::*;
    for (what, notes, events, why) in deletes() {
        let stub = Stub::new();
        let ledger = json!({"schema":1,"events":events});
        let tmp = live(&json!({"notes":notes,"ledger":ledger}), &stub);
        let root = tmp.path();
        if what.starts_with("ignored") {
            put(root, ".maruignore", TWO);
        }
        let plan = shipped(root, PREVIEW);
        let sent = u64::from(why.is_empty());
        assert_eq!(plan["counts"]["deletes"], sent, "{what}: {plan}");
        let id = events.as_object().unwrap().keys().next().unwrap();
        let held = plan["held"][format!("calendarDelete:{id}")].as_str();
        assert_eq!(held.is_none(), why.is_empty(), "{what}: {plan}");
        if let Some(held) = held {
            assert!(held.contains("its ledger entry stays"), "{what}: {held}");
            assert!(held.contains(why), "{what}: {held}");
            for step in [
                "take the calendar link",
                "take its calendar link",
                "Reconcile",
            ] {
                assert!(!held.contains(step), "{what}: {held}");
            }
            shipped(root, &publish_reviewed(&plan));
            assert_eq!(get(root, LEDGER)["events"], events, "{what}");
            assert_eq!(shipped(root, STATUS), json!([]), "{what}");
        }
        assert!(stub.calls().is_empty());
        // A desktop claim on a note that has this event, or is at its path, comes
        // before every other reason. One on another note that has the same ID on
        // another calendar does not.
        for (path, note) in notes.as_object().unwrap() {
            let note = note.as_str().unwrap();
            if !note.contains(&format!("calendarEventId: {id}\n")) {
                continue;
            }
            put(root, path, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
            let claim = json!({"taskId":"t1","taskPath":path,"lifecycle":"active"});
            save(root, ".maru/task-execution/t1.json", &claim);
            let plan = shipped(root, PREVIEW);
            let held = plan["held"][format!("calendarDelete:{id}")].as_str();
            let held = held.unwrap_or_else(|| panic!("{what}: {plan}"));
            let foreign = note.contains("calendarId: other\n") && path != ONE;
            assert_eq!(
                held.contains("execution claim"),
                !foreign,
                "{what}, {path}: {held}"
            );
            assert_eq!(
                held.contains(OTHER_CALENDAR),
                foreign,
                "{what}, {path}: {held}"
            );
            put(root, path, note);
        }
    }
}

// A scan that misses this name would take the note of the event for gone.
#[cfg(unix)]
#[test]
fn gws_deletes_no_event_of_a_note_named_only_md() {
    use gws_stub::*;
    let stub = Stub::new();
    let events = json!({"evt-a": parse(TRACKED)["ledger"]["events"]["evt-a"]});
    let notes = json!({"calendar/.md": linked(TIMED, "evt-a")});
    let case = json!({"notes":notes,"ledger":{"schema":1,"events":events}});
    let tmp = live(&case, &stub);
    let plan = shipped(tmp.path(), PREVIEW);
    assert_eq!(plan["counts"]["deletes"], 0, "{plan}");
    assert!(plan["held"]["calendarDelete:evt-a"].is_null(), "{plan}");
    assert!(plan.to_string().contains("calendar/.md"), "{plan}");
}

// The last look could not read it as a note, so the plan does not list the delete.
#[cfg(unix)]
#[test]
fn gws_holds_the_delete_of_a_note_whose_path_is_a_folder() {
    use gws_stub::*;
    let stub = Stub::new();
    let events = json!({"evt-a": parse(TRACKED)["ledger"]["events"]["evt-a"]});
    let path = events["evt-a"]["relPath"].as_str().unwrap();
    let tmp = live(
        &json!({"notes":{},"ledger":{"schema":1,"events":events}}),
        &stub,
    );
    fs::create_dir_all(tmp.path().join(path)).unwrap();
    let plan = shipped(tmp.path(), PREVIEW);
    assert_eq!(plan["counts"]["deletes"], 0, "{plan}");
    let why = plan["held"]["calendarDelete:evt-a"].as_str().unwrap();
    assert!(why.contains("is a folder"), "{why}");
}

// A missing folder holds only the delete of its note. A note that cannot be read
// holds every delete, because it may still need the event.
#[cfg(unix)]
#[test]
fn gws_holds_only_the_delete_that_a_missing_folder_concerns() {
    use gws_stub::*;
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    let other = entry.clone();
    entry["relPath"] = json!("tasks/backlog/one.md");
    let events = json!({"evt-a": entry, "evt-b": other});
    let case = json!({"notes":{(TWO):TIMED},"ledger":{"schema":1,"events":events}});
    let stub = Stub::new();
    let tmp = live(&case, &stub);
    let root = tmp.path();
    let plan = shipped(root, PREVIEW);
    assert_eq!(plan["counts"]["inserts"], 1, "{plan}");
    assert_eq!(plan["counts"]["deletes"], 1, "{plan}");
    let held = plan["held"].as_object().unwrap();
    assert_eq!(held.len(), 1, "{plan}");
    let why = held["calendarDelete:evt-a"].as_str().unwrap();
    assert!(why.contains("tasks/backlog"), "{why}");
    fs::write(root.join("tasks/active/unreadable.md"), [255]).unwrap();
    put(root, ".maruignore", "tasks/active/unreadable.md");
    let plan = shipped(root, PREVIEW);
    assert_eq!(plan["counts"]["deletes"], 0, "{plan}");
    for id in ["evt-a", "evt-b"] {
        let why = plan["held"][format!("calendarDelete:{id}")].as_str();
        let why = why.unwrap_or_else(|| panic!("{plan}"));
        assert!(why.contains("unreadable.md"), "{why}");
    }
}

// A reason quotes a path whose own quote is followed by the path of a claimed
// note. That note has nothing to do with the event.
#[cfg(unix)]
#[test]
fn gws_takes_a_claim_only_from_a_note_that_a_reason_names() {
    use gws_stub::*;
    let path = format!("tasks/active/a \"{TWO}");
    let mut events = json!({"evt-a": parse(TRACKED)["ledger"]["events"]["evt-a"]});
    events["evt-a"]["relPath"] = json!(path);
    let note = "---\ntaskId: t1\ntitle: Initial\n---\n";
    let case = json!({"notes":{(TWO):note},"ledger":{"schema":1,"events":events}});
    let stub = Stub::new();
    let tmp = live(&case, &stub);
    let claim = json!({"taskId":"t1","taskPath":TWO,"lifecycle":"active"});
    save(tmp.path(), ".maru/task-execution/t1.json", &claim);
    let plan = shipped(tmp.path(), PREVIEW);
    let held = plan["held"]["calendarDelete:evt-a"].as_str().unwrap();
    assert!(held.contains(&format!("{path:?}")), "{held}");
    assert!(!held.contains("execution claim"), "{held}");
}

// The entry of a note that is gone can be of the same file under another
// spelling, so its event also holds the update and the insert of that note.
#[cfg(unix)]
#[test]
fn gws_counts_the_event_of_a_gone_note_under_every_spelling() {
    // A reason escapes a quote and an accent that is a character of its own.
    const ESCAPED: &str = "tasks/active/DER \"GROSSE\" CAFÉ.md";
    assert!(format!("{ESCAPED:?}").contains("\\u{"));
    counts_a_gone_note("tasks/active/Größe.md", "tasks/active/GRÖSSE.md");
    counts_a_gone_note("tasks/active/Der \"große\" Café.md", ESCAPED);
}

#[cfg(unix)]
fn counts_a_gone_note(text: &str, spelled: &str) {
    use gws_stub::*;
    let entry = |path: &str| {
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(path);
        entry
    };
    for (note, own, key) in [
        (
            linked(TIMED, "evt-own"),
            true,
            "calendarEvent:evt-own".to_owned(),
        ),
        (TIMED.to_owned(), false, format!("calendarInsert:{text}")),
    ] {
        // (the path of the other entry, whether it holds)
        for (other, holds) in [(spelled, true), (TWO, false)] {
            let stub = Stub::new();
            let mut events = json!({"evt-gone": entry(other)});
            if own {
                events["evt-own"] = entry(text);
            }
            let ledger = json!({"schema":1,"events":events});
            let tmp = live(&json!({"notes":{(text):note},"ledger":ledger}), &stub);
            let plan = shipped(tmp.path(), PREVIEW);
            let why = plan["held"][&key].as_str().unwrap_or_default();
            assert_eq!(why.contains("one event at most"), holds, "{plan}");
            let changes = &plan["counts"][if own { "patches" } else { "inserts" }];
            assert_eq!(changes, if holds { 0 } else { 1 }, "{plan}");
            // The delete names the note by the other path. A claim on the note is
            // found under it, but not where each path has a file of its own.
            let root = tmp.path();
            put(root, text, &note.replacen("---\n", "---\ntaskId: t1\n", 1));
            let claim = json!({"taskId":"t1","taskPath":text,"lifecycle":"active"});
            save(root, ".maru/task-execution/t1.json", &claim);
            let claimed = || {
                let plan = shipped(root, PREVIEW);
                let why = plan["held"]["calendarDelete:evt-gone"].as_str();
                why.is_some_and(|why| why.contains("execution claim"))
            };
            assert_eq!(claimed(), holds, "{own}, {other}");
            if !root.join(other).exists() {
                put(root, other, "---\ntitle: Other\n---\n");
                assert!(!claimed(), "{own}, {other}");
            }
        }
    }
    // So is one on the queued note of a record, when the file has the other path now.
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(spelled):TIMED}}), &stub);
    let root = tmp.path();
    shipped(root, &publish_reviewed(&shipped(root, PREVIEW)));
    let id = shipped(root, STATUS)[0]["id"].as_str().unwrap().to_owned();
    fs::remove_file(root.join(spelled)).unwrap();
    put(root, text, &TIMED.replacen("---\n", "---\ntaskId: t1\n", 1));
    let claim = json!({"taskId":"t1","taskPath":text,"lifecycle":"active"});
    save(root, ".maru/task-execution/t1.json", &claim);
    held(root, &id, "execution claim");
    assert!(stub.calls().is_empty());
}

// Receipts of two files settle on their own, also if one of the files is gone and
// the path of the other could be a spelling of it.
#[cfg(unix)]
#[test]
fn gws_orders_receipts_by_the_files_that_are_there() {
    use gws_stub::*;
    const UPPER: &str = "tasks/active/ONE.md";
    let entry = |path: &str| {
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(path);
        entry
    };
    let stub = Stub::new();
    let notes = json!({(ONE):linked(TIMED, "evt-a"),(UPPER):linked(TIMED, "evt-b")});
    let events = json!({"evt-a":entry(ONE),"evt-b":entry(UPPER)});
    let case = json!({"notes":notes,"ledger":{"schema":1,"events":events}});
    let tmp = live(&case, &stub);
    let root = tmp.path();
    if fs::read_to_string(root.join(ONE)).unwrap() != notes[ONE] {
        return; // one file on this volume
    }
    let plan = shipped(root, PREVIEW);
    shipped(root, &publish_reviewed(&plan));
    let records = shipped(root, STATUS);
    let mut records = records.as_array().unwrap().clone();
    assert_eq!(records.len(), 2);
    records.sort_by_key(|r| r["id"].as_str().unwrap().to_owned());
    for r in &records {
        let id = r["id"].as_str().unwrap();
        leave_receipt(root, id, r["googleTaskId"].as_str().unwrap());
    }
    fs::remove_file(root.join(records[0]["taskPath"].as_str().unwrap())).unwrap();
    let later = records[1]["id"].as_str().unwrap();
    let report = viewed(root, SETTLE_ONLY, &[&name_of(root, later)]);
    assert_eq!(report["synced"], json!([later]), "{report}");
    assert!(stub.calls().is_empty());
}

// A note that got another case is a moved note. Its receipt does not take its
// event away from the path of another one, which would end the hold of that note
// too. Under its earlier name it settles.
#[cfg(unix)]
#[test]
fn gws_holds_the_receipt_of_a_renamed_note_beside_another_event() {
    use gws_stub::*;
    const UPPER: &str = "tasks/active/ONE.md";
    const MIXED: &str = "tasks/active/One.md";
    let entry = |path: &str| {
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(path);
        entry
    };
    // (the path of another event, where its note is)
    for other in [None, Some(ONE), Some(UPPER)] {
        let stub = Stub::new();
        let note = linked(&TIMED.replacen("---\n", "---\ntaskId: t1\n", 1), "evt-a");
        let ledger = json!({"schema":1,"events":{"evt-a":entry(UPPER)}});
        let tmp = live(&json!({"notes":{(UPPER):note},"ledger":ledger}), &stub);
        let root = tmp.path();
        if root.join(ONE).exists() {
            return; // one file on this volume
        }
        shipped(root, &publish_reviewed(&shipped(root, PREVIEW)));
        let id = shipped(root, STATUS)[0]["id"].as_str().unwrap().to_owned();
        let name = name_of(root, &id);
        leave_receipt(root, &id, "evt-a");
        if other == Some(ONE) {
            put(root, ONE, &linked(TIMED, "evt-b"));
        }
        if let Some(path) = other {
            let mut ledger = get(root, LEDGER);
            ledger["events"]["evt-b"] = entry(path);
            save(root, LEDGER, &ledger);
        }
        let before = get(root, LEDGER);
        fs::rename(root.join(UPPER), root.join(MIXED)).unwrap();
        if other.is_some() {
            let report = viewed(root, SETTLE_ONLY, &[&name]);
            let why = report["held"][&id].as_str().unwrap_or_default();
            for part in ["one event at most", "\"evt-b\"", DEFAULT] {
                assert!(why.contains(part), "{other:?}, {part}: {report}");
            }
            // Both paths of the note can find the same event.
            assert_eq!(why.matches("\"evt-b\"").count(), 1, "{other:?}: {why}");
            assert_eq!(ok(root, PREVIEW)["held"][&id], why, "{other:?}");
            // A claim on the note is found under the name that it has now.
            let file = root.join(".maru/task-execution/t1.json");
            let claim = json!({"taskId":"t1","taskPath":MIXED,"lifecycle":"active"});
            save(root, ".maru/task-execution/t1.json", &claim);
            held(root, &id, "execution claim");
            fs::remove_file(file).unwrap();
            assert_eq!(get(root, LEDGER), before, "{other:?}");
            fs::rename(root.join(MIXED), root.join(UPPER)).unwrap();
        }
        let report = viewed(root, SETTLE_ONLY, &[&name]);
        assert_eq!(report["synced"], json!([id]), "{other:?}: {report}");
        let after = get(root, LEDGER);
        let path = if other.is_some() { UPPER } else { MIXED };
        assert_eq!(after["events"]["evt-a"]["relPath"], path, "{other:?}");
        assert_eq!(after["events"]["evt-b"], before["events"]["evt-b"]);
        assert!(stub.calls().is_empty());
    }
}

// The fixture takes two paths as one only where the volume does. So a receipt of
// a note that got another case there is still checked against the event of its
// new path.
#[test]
fn the_fixture_compares_the_moved_note_of_a_receipt_by_its_file() {
    const UPPER: &str = "tasks/active/ONE.md";
    let mut ledger = parse(TRACKED)["ledger"].clone();
    let mut entry = ledger["events"]["evt-a"].clone();
    entry["relPath"] = json!(UPPER);
    ledger["events"] = json!({"evt-a":entry.clone()});
    let tmp = fixture(&json!({"notes":{(UPPER):linked(TIMED, "evt-a")},"ledger":ledger}));
    let root = tmp.path();
    if root.join(ONE).exists() {
        return; // one file on this volume
    }
    assert_eq!(ok(root, PUBLISH)["counts"]["patches"], 1);
    let record = ok(root, STATUS)[0].clone();
    let mut state = get(root, STATE);
    state["receipts"] =
        json!({(record["id"].as_str().unwrap()):{"intent":record["intent"],"result":"evt-a"}});
    save(root, STATE, &state);
    fs::rename(root.join(UPPER), root.join(ONE)).unwrap();
    entry["relPath"] = json!(ONE);
    ledger["events"]["evt-b"] = entry;
    save(root, LEDGER, &ledger);
    held(root, record["id"].as_str().unwrap(), "one event at most");
}

// What publishing or the drain would refuse is held in the plan already, so a
// person reviews only what can be done, and the rest is still published.
#[cfg(unix)]
#[test]
fn gws_holds_in_the_plan_what_it_could_not_publish() {
    use gws_stub::*;
    const OTHER: &str = "tasks/active/other.md";
    let stub = Stub::new();
    let entry = |path: &str| {
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(path);
        entry
    };
    let edited = linked(&TIMED.replace("Initial", "Edited"), "evt-own");
    let (moved, adopted) = (linked(TIMED, "evt-own"), linked(TIMED, "evt-new"));
    let same = {
        // The values of the entry, so that only the path of the note differs.
        let note = parse(TRACKED)["notes"]["tasks/active/a.md"].clone();
        note.as_str().unwrap().replace("evt-a", "evt-own")
    };
    let odd = linked(TIMED, "with a space");
    let two = "one event at most";
    // (the note, the entries beside it, the key that is held, why)
    let rows = [
        (
            TIMED,
            json!({"evt-rival":entry(ONE)}),
            format!("calendarInsert:{ONE}"),
            two,
        ),
        (
            edited.as_str(),
            json!({"evt-own":entry(ONE),"evt-rival":entry(ONE)}),
            "calendarEvent:evt-own".into(),
            two,
        ),
        (
            moved.as_str(),
            json!({"evt-own":entry(TWO),"evt-rival":entry(ONE)}),
            "calendarEvent:evt-own".into(),
            two,
        ),
        (
            same.as_str(),
            json!({"evt-own":entry(TWO),"evt-rival":entry(ONE)}),
            "calendarEvent:evt-own".into(),
            two,
        ),
        // Nor does one leave a path that the ledger gives to two events.
        (
            moved.as_str(),
            json!({"evt-own":entry(TWO),"evt-rival":entry(TWO)}),
            "calendarEvent:evt-own".into(),
            two,
        ),
        (
            same.as_str(),
            json!({"evt-own":entry(TWO),"evt-rival":entry(TWO)}),
            "calendarEvent:evt-own".into(),
            two,
        ),
        (
            adopted.as_str(),
            json!({"evt-rival":entry(ONE)}),
            "calendarEvent:evt-new".into(),
            two,
        ),
        (
            odd.as_str(),
            json!({}),
            "calendarEvent:with a space".into(),
            "cannot be a Google ID",
        ),
        (
            odd.as_str(),
            json!({"with a space":entry(ONE)}),
            "calendarEvent:with a space".into(),
            "cannot be a Google ID",
        ),
    ];
    for (note, entries, key, why) in rows {
        let case = json!({"notes":{(ONE):note,(OTHER):TIMED},
            "ledger":{"schema":1,"events":entries}});
        let tmp = live(&case, &stub);
        let root = tmp.path();
        let plan = shipped(root, PREVIEW);
        let held = plan["held"][&key].as_str().unwrap_or_default();
        assert!(held.contains(why), "{key}: {plan}");
        assert_eq!(plan["moves"], Value::Null, "{key}: {plan}");
        let rows = plan["actions"].as_array().unwrap();
        assert!(rows.iter().all(|a| a["relPath"] == OTHER), "{key}: {plan}");
        shipped(root, &publish_reviewed(&plan));
        assert_eq!(get(root, LEDGER)["events"], entries, "{key}");
        let status = shipped(root, STATUS);
        assert_eq!(status.as_array().unwrap().len(), 1, "{key}: {status}");
        assert_eq!(pending_for(root, OTHER)["taskPath"], OTHER);
    }

    // A note that cannot be read may link any event, so nothing is sent.
    const THREE: &str = "tasks/active/three.md";
    let mut third = entry(THREE);
    third["summary"] = json!("Before");
    let tmp = live(
        &json!({"notes":{(ONE):TIMED,(THREE):linked(TIMED, "evt-three"),
                (OTHER):"---\ntitle: [\n---\n"},
            "ledger":{"schema":1,"events":{"evt-gone":entry(TWO),"evt-three":third}}}),
        &stub,
    );
    put(tmp.path(), ".maruignore", OTHER);
    let plan = shipped(tmp.path(), PREVIEW);
    assert_eq!(plan["actions"], json!([]), "{plan}");
    let held = |key: String| plan["held"][&key].as_str().unwrap_or_default();
    for key in [
        format!("calendarInsert:{ONE}"),
        "calendarEvent:evt-three".into(),
    ] {
        assert!(held(key).contains("while a note cannot be read"), "{plan}");
    }
    let why = held("calendarDelete:evt-gone".into());
    assert!(
        why.contains("its ledger entry stays") && why.contains("may still need it"),
        "{plan}"
    );
    assert!(stub.calls().is_empty());
}

// The preview holds the delete that a lost link leads to, and no hold asks for a
// drain that is not allowed.
#[cfg(unix)]
#[test]
fn gws_holds_a_note_that_lost_its_link_without_naming_a_drain() {
    use gws_stub::*;
    let stub = Stub::new();
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    entry["relPath"] = json!(ONE);
    let tmp = live(
        &json!({"notes":{(ONE):TIMED},"ledger":{"schema":1,"events":{"evt-a":entry}}}),
        &stub,
    );
    let plan = ok(tmp.path(), PREVIEW);
    let why = plan["held"][format!("calendarInsert:{ONE}")]
        .as_str()
        .unwrap();
    assert!(!why.contains("google drain"), "{plan}");
    let why = plan["held"]["calendarDelete:evt-a"].as_str().unwrap();
    assert!(
        why.contains("its ledger entry stays") && why.contains("may still belong to that note"),
        "{plan}"
    );
    assert_eq!(plan["counts"]["deletes"], 0, "{plan}");
    ok(tmp.path(), &publish_reviewed(&plan));
    assert_eq!(ok(tmp.path(), STATUS), json!([]));
    assert_eq!(ok(tmp.path(), PREVIEW), plan);
}

// Nobody reviewed dropping the queued delete, so on the real client it waits.
#[cfg(unix)]
#[test]
fn gws_holds_the_queued_delete_of_a_note_that_is_live_again() {
    use gws_stub::*;
    let stub = Stub::new();
    let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
    entry["relPath"] = json!(ONE);
    let live_note = linked(TIMED, "evt-a");
    let cancelled = live_note.replacen("---\n", "---\nstatus: cancelled\n", 1);
    let case = json!({"notes":{(ONE):cancelled},
        "ledger":{"schema":1,"events":{"evt-a":entry}}});
    let (real, fake) = (live(&case, &stub), fixture(&case));
    assert_eq!(queue(fake.path())["counts"]["deletes"], 1);
    leave_delete(real.path(), "evt-a");
    for root in [real.path(), fake.path()] {
        put(root, ONE, &live_note);
    }
    let id = pending_for(fake.path(), ONE)["id"].clone();
    assert_eq!(ok(fake.path(), PREVIEW)["superseded"], json!([id]));

    let root = real.path();
    let id = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    let before = snapshot(root);
    let plan = ok(root, PREVIEW);
    assert_eq!(plan["superseded"], json!([]));
    assert_eq!(plan["actions"][0]["action"], "pending", "{plan}");
    assert_eq!(plan["actions"].as_array().unwrap().len(), 1, "{plan}");
    refused(root, &publish_reviewed(&plan), WAITS);
    // This also compares the reason with the one in the preview.
    held(root, &id, PLANNED_DELETE);
    assert_eq!(snapshot(root), before);
    // A second note with the link changes nothing about that.
    put(root, TWO, &live_note);
    held(root, &id, PLANNED_DELETE);
    let plan = ok(root, PREVIEW);
    let why = plan["held"]["calendarEvent:evt-a"].as_str().unwrap();
    assert!(why.contains("until the person has decided"), "{plan}");
    fs::remove_file(root.join(TWO)).unwrap();

    // An all-day note claims it too.
    put(root, ONE, &linked(ALL_DAY, "evt-a"));
    let plan = ok(root, PREVIEW);
    let why = plan["held"]["calendarEvent:evt-a"].as_str().unwrap();
    assert!(why.contains("until the person has decided"), "{plan}");
    held(root, &id, PLANNED_DELETE);

    // It does not go out either once the note no longer claims the event.
    put(root, ONE, &cancelled);
    held(root, &id, PLANNED_DELETE);
    // Once it is ended the next plan has it again.
    ends(root, &id, true);
    let plan = ok(root, PREVIEW);
    assert_eq!(plan["counts"]["deletes"], 1, "{plan}");
    assert!(stub.calls().is_empty());
}

// The hold of an all-day note, or of notes that share an event, while a change
// of the event waits.
#[cfg(unix)]
const RECONCILE: &str = "Reconcile the moved or duplicate note with the queued path, then follow \"Sending one record\" in docs/live-run.md to have the queued change sent";

#[cfg(unix)]
const LINKED_TASK: &str =
    "---\ntitle: T\nstatus: active\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n";
// The first live run of docs/live-run.md as people run it, without the switch of
// these tests, from a workspace that names no provider and has no fixture file.
#[cfg(unix)]
#[test]
fn gws_first_live_run_sends_one_approved_task_change_once() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{(ONE):TIMED,(TWO):LINKED_TASK}}), &stub);
    let root = tmp.path();
    let configured = fs::read_to_string(root.join("workspace.config.yaml")).unwrap();
    let plain: String = configured
        .lines()
        .filter(|l| {
            !["provider:", "gws_"]
                .iter()
                .any(|k| l.trim().starts_with(k))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    put(root, "workspace.config.yaml", &plain);
    // Before the provider is set atask has nothing to inspect.
    shipped_refused(root, VIEW, "atask-fixture.json");
    put(root, "workspace.config.yaml", &configured);

    // The chosen change, queued as the guide says, another one and a queued
    // calendar change.
    queue(root);
    let event = pending_for(root, ONE)["id"].as_str().unwrap().to_owned();
    let revision = shipped(root, &["show", TWO])["revision"].clone();
    let revision = revision.as_str().unwrap();
    let archived = shipped(
        root,
        &["complete", TWO, "--expected-revision", revision, FIXED_DAY],
    );
    let status = shipped(root, STATUS);
    let mut rows = status.as_array().unwrap().iter();
    let chosen = rows.find(|r| r["op"] == "complete").unwrap()["id"].clone();
    let chosen = chosen.as_str().unwrap().to_owned();
    let other = queue_unapproved(root, "tasks/active/x.md");
    let outcomes = |done: &[&String]| {
        let view = shipped(root, VIEW);
        for row in view["records"].as_array().unwrap() {
            let sent = done.iter().any(|id| row["id"] == **id);
            assert_eq!(row["outcome"], if sent { "none" } else { "hold" }, "{view}");
        }
    };
    outcomes(&[]);
    // A drain of all three sends nothing without an approval.
    let report = shipped(root, DRAIN);
    assert_eq!(report["held"].as_object().unwrap().len(), 3, "{report}");
    assert!(stub.calls().is_empty());

    let intent = |id: &str| {
        let view = shipped(root, VIEW);
        let mut rows = view["records"].as_array().unwrap().iter();
        let name = rows.find(|r| r["id"] == id).unwrap()["name"].clone();
        name.as_str().unwrap().split_once('=').unwrap().1.to_owned()
    };
    let refuse = [
        "google",
        "approve",
        "--intent",
        &intent(&event),
        "--",
        &event,
    ];
    shipped_refused(root, &refuse, PLANNED);
    let given = shipped(
        root,
        &[
            "google",
            "approve",
            "--intent",
            &intent(&chosen),
            "--",
            &chosen,
        ],
    );
    let name = given["name"].as_str().unwrap();
    // Without a name nothing is sent, although a record is approved. `cli` would
    // add the names here.
    let before = snapshot(root);
    let mut bare = shipped_cli(root, &["google"]);
    let out = bare.arg("drain").output().unwrap();
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("takes only the records it is given"),
        "{said}"
    );
    no_live_send(root, &said);
    assert_eq!(snapshot(root), before);
    assert!(stub.calls().is_empty());
    let drain = [DRAIN, &["--", name]].concat();
    let report = shipped(root, &drain);
    assert_eq!(report["synced"], json!([chosen]), "{report}");
    assert_eq!(stub.calls().len(), 1);
    // The approval is used up, so the same command sends nothing again.
    for again in [&drain[..], DRAIN] {
        assert_eq!(shipped(root, again)["synced"], json!([]));
    }
    assert_eq!(stub.calls().len(), 1);
    outcomes(&[&chosen]);
    assert!(get(root, &record_path(&other))["sendApproval"].is_null());
    // The person verifies the archived note at the path that `complete` printed.
    let path = archived["path"].as_str().unwrap();
    assert!(path.starts_with("tasks/archive/"), "{archived}");
    let note = fs::read_to_string(root.join(path)).unwrap();
    for line in ["status: done", "googleTaskId: x", "googleTaskListId: list"] {
        assert!(note.contains(line), "{line}: {note}");
    }
    assert!(!root.join(TWO).exists());
}

// Once the note asks for its event again, at its path or at a new one, or is no
// longer ignored, the plan has no delete.
#[cfg(unix)]
#[test]
fn a_plan_drops_the_delete_once_the_note_asks_for_the_event_again() {
    use gws_stub::*;
    let note = linked(TIMED, "evt-a");
    let cancelled = note.replacen("---\n", "---\nstatus: cancelled\n", 1);
    for (path, ignored) in [(ONE, false), (MOVED, false), (ONE, true)] {
        let stub = Stub::new();
        let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        entry["relPath"] = json!(ONE);
        let ledger = json!({"schema":1,"events":{"evt-a":entry}});
        let before = if ignored { &note } else { &cancelled };
        let tmp = live(&json!({"notes":{(ONE):before},"ledger":ledger}), &stub);
        let root = tmp.path();
        if ignored {
            put(root, ".maruignore", ONE);
        }
        let deletes = || {
            let plan = shipped(root, PREVIEW);
            let listed = plan["actions"].to_string() + &plan["held"].to_string();
            listed.to_lowercase().contains("delete")
        };
        assert!(deletes(), "{path}, {ignored}");
        fs::remove_file(root.join(ONE)).unwrap();
        put(root, path, &note);
        if ignored {
            fs::remove_file(root.join(".maruignore")).unwrap();
        }
        assert!(!deletes(), "{path}, {ignored}");
        assert!(stub.calls().is_empty());
    }
}

// As people run it, atask sends nothing with gws that nobody approved, also once
// what a hold asks about is back in place, and publishes nothing while a record
// waits. It still settles what needs no call. Run
// it with --release as well: no build people get has the switch.
#[cfg(unix)]
#[test]
fn gws_shipped_sends_nothing_without_an_approval() {
    use gws_stub::*;
    let stub = Stub::new();
    let list = |list: &str| {
        format!("---\ntitle: T\nstatus: done\ngoogleTaskId: x\ngoogleTaskListId: {list}\n---\n")
    };
    let (old, gone, task) = (
        "tasks/active/old.md",
        "tasks/active/gone.md",
        "tasks/active/task.md",
    );
    let mut events = json!({});
    for (event, path) in [("evt-patch", TWO), ("evt-delete", gone)] {
        events[event] = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
        events[event]["relPath"] = json!(path);
    }
    let patch = linked(&TIMED.replace("Initial", "Edited"), "evt-patch");
    let delete = linked(TIMED, "evt-delete").replacen("---\n", "---\nstatus: cancelled\n", 1);
    // The fixture queues the calendar changes, then the real provider is set.
    let tmp = fixture(
        &json!({"notes":{(ONE):TIMED,(TWO):patch,(gone):delete,(task):list("list")},
        "ledger":{"schema":1,"events":events}}),
    );
    let root = tmp.path();
    queue(root);
    go_live(root, &stub);
    let at = |path: &str| pending_for(root, path)["id"].as_str().unwrap().to_owned();
    let (insert, patched, deleted) = (at(ONE), at(TWO), at(gone));
    let mut complete = task_delete("complete", "x");
    complete["op"] = json!("complete");
    complete["taskPath"] = json!(task);
    save(root, &record_path("complete"), &complete);

    // The view and the drain, and for a calendar record the preview.
    let holds = |id: &str, why: &str| {
        let before = snapshot(root);
        for drain in [DRAIN, SETTLE_ONLY] {
            let name = name_of(root, id);
            let view = shipped(root, &[drain, &["--dry-run", "--", &name]].concat());
            let report = shipped(root, &[drain, &["--", &name]].concat());
            let row = &view["records"][0];
            assert_eq!(row["outcome"], "hold", "{row}");
            assert_eq!(row["reason"], report["held"][id], "{report}");
            let reason = row["reason"].as_str().unwrap();
            assert!(reason.contains(why), "{reason}");
            if id != "complete" && drain == DRAIN {
                let plan = shipped(root, PREVIEW);
                assert_eq!(plan["held"][id], pointer(id), "{plan}");
            }
        }
        assert_eq!(snapshot(root), before, "{id}");
        assert!(stub.calls().is_empty(), "{id}: {:?}", stub.calls());
    };
    for id in [&insert, &patched] {
        holds(id, UNSENT);
    }
    holds(&deleted, UNSENT);
    holds("complete", BLOCKED);

    // Neither breaking what a hold with a call asks about nor repairing it
    // releases the record: a time, a link, a second link and a task list. What
    // is broken is named first, because no approval is given before the repair.
    let time = "Restore a time in calendarStart";
    for (path, id, broken, why, whole) in [
        (ONE, insert.as_str(), ALL_DAY.to_owned(), time, TIMED),
        (TWO, &patched, linked(ALL_DAY, "evt-patch"), time, &patch),
        (
            TWO,
            &patched,
            linked(TIMED, "evt-other"),
            "points at another event",
            &patch,
        ),
        (
            task,
            "complete",
            list("other"),
            "Restore its task and list links",
            &list("list"),
        ),
    ] {
        put(root, path, &broken);
        let calendar = id != "complete";
        // Nothing about a calendar change matters, because no repair sends it.
        holds(id, if calendar { UNSENT } else { why });
        put(root, path, whole);
        holds(id, if calendar { UNSENT } else { BLOCKED });
    }
    put(root, old, &patch);
    holds(&patched, UNSENT);
    fs::remove_file(root.join(old)).unwrap();
    holds(&patched, UNSENT);
    for (path, id) in [(ONE, insert.as_str()), (TWO, &patched)] {
        let note = fs::read(root.join(path)).unwrap();
        fs::remove_file(root.join(path)).unwrap();
        holds(id, UNSENT);
        fs::write(root.join(path), note).unwrap();
        holds(id, UNSENT);
    }

    // Damage is named, not only the block that would hold the record anyway.
    let ready = get(root, &record_path("complete"));
    let mut damaged = ready.clone();
    damaged["googleTaskListId"] = json!(" ");
    save(root, &record_path("complete"), &damaged);
    holds("complete", "invalid ready task list");
    damaged = ready.clone();
    damaged["op"] = json!("upsert");
    save(root, &record_path("complete"), &damaged);
    holds("complete", "payload.title of the task upsert is missing");
    save(root, &record_path("complete"), &ready);

    // A call that failed before is held as it was, and cannot be released.
    for (error, why) in [
        (
            "simulated auth failure",
            "is authBlocked and has no receipt",
        ),
        ("something else", "google confirm --intent"),
    ] {
        let mut record = get(root, &record_path("complete"));
        let ready = record.clone();
        record["status"] = json!("authBlocked");
        record["attempts"] = json!(1);
        record["lastError"] = json!(error);
        save(root, &record_path("complete"), &record);
        holds("complete", why);
        record.as_object_mut().unwrap().remove("lastError");
        save(root, &record_path("complete"), &record);
        // No release either: the desktop app would send the ready record.
        shipped_refused(root, &["google", "retry", "complete"], NO_RETRY);
        save(root, &record_path("complete"), &ready);
    }

    // Publishing is refused, with the fingerprint of the preview as well.
    let plan = shipped(root, PREVIEW);
    shipped_refused(root, &publish_reviewed(&plan), WAITS);

    // What needs no call still works: a confirmed effect settles, and a
    // preparation that never landed is dropped.
    let mut record = get(root, &record_path("complete"));
    record["status"] = json!("syncing");
    record["attempts"] = json!(1);
    record["lastError"] = json!("provider_outcome_unknown: test");
    save(root, &record_path("complete"), &record);
    let intent = name_of(root, "complete");
    let intent = intent.split_once('=').unwrap().1.to_owned();
    let confirm = [
        "google",
        "confirm",
        "--intent",
        &intent,
        "--remote-id=x",
        "complete",
    ];
    let out = shipped_cli(root, &confirm).output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    let mut prepared = task_delete("prepared", "y");
    prepared["op"] = json!("complete");
    prepared["status"] = json!("prepared");
    prepared["taskPath"] = json!(old);
    put(
        root,
        old,
        "---\ntitle: T\nstatus: active\ngoogleTaskId: y\ngoogleTaskListId: list\n---\n",
    );
    save(root, &record_path("prepared"), &prepared);
    let names = ["complete", "prepared"].map(|id| name_of(root, id));
    let settle = [SETTLE_ONLY, &["--", &names[0], &names[1]]].concat();
    let report = shipped(root, &settle);
    assert_eq!(report["synced"], json!(["complete"]), "{report}");
    assert_eq!(report["discarded"], json!(["prepared"]), "{report}");
    assert!(stub.calls().is_empty());
}

// An approval covers one call for the record as it was, for one hour.
#[cfg(unix)]
#[test]
fn gws_approval_ends_with_the_hour_the_record_or_the_call() {
    use gws_stub::*;
    let stub = Stub::new();
    let tmp = live(&json!({"notes":{}}), &stub);
    let root = tmp.path();
    let id = &queue_task(root, ONE);
    let name = name_of(root, id);
    let intent = name.split_once('=').unwrap().1;
    shipped(root, &["google", "approve", "--intent", intent, "--", id]);
    let approved = get(root, &record_path(id));
    let at = |minutes: i64| {
        let time = chrono::Utc::now() - chrono::Duration::minutes(minutes);
        json!(time.to_rfc3339())
    };
    // The view and the drain give the same reason.
    let holds = |record: &Value, why: &str| {
        save(root, &record_path(id), record);
        let before = snapshot(root);
        let name = name_of(root, id);
        let view = shipped(root, &[VIEW, &["--", &name]].concat());
        let report = shipped(root, &[DRAIN, &["--", &name]].concat());
        let row = &view["records"][0];
        assert_eq!(row["outcome"], "hold", "{row}");
        assert_eq!(row["reason"], report["held"][id], "{report}");
        let reason = row["reason"].as_str().unwrap();
        assert!(reason.contains(BLOCKED) && reason.contains(why), "{reason}");
        assert_eq!(snapshot(root), before);
    };
    for (approval, why) in [
        (Value::Null, "It has none"),
        (json!(true), "no longer the one"),
        // One that was copied from another record names another change.
        (
            json!({"intent":"0".repeat(64),"approvedAt":at(0)}),
            "no longer the one",
        ),
    ] {
        let mut record = approved.clone();
        record["sendApproval"] = approval;
        holds(&record, why);
    }
    let mut other = approved.clone();
    other["payload"]["title"] = json!("Other");
    holds(&other, "no longer the one");
    for time in [at(61), at(-5), json!("yesterday"), Value::Null] {
        let mut record = approved.clone();
        record["sendApproval"]["approvedAt"] = time;
        holds(&record, "not from the last hour");
    }
    // google retry stays refused, and a drain that only settles makes no call.
    let mut current = approved.clone();
    current["sendApproval"]["approvedAt"] = at(59);
    save(root, &record_path(id), &current);
    shipped_refused(
        root,
        &["google", "retry", id],
        "cannot be retried in state ready",
    );
    let name = name_of(root, id);
    let settled = shipped(root, &[SETTLE_ONLY, &["--", &name]].concat());
    assert!(settled["held"][id].is_string(), "{settled}");
    assert_eq!(get(root, &record_path(id)), current);
    assert!(stub.calls().is_empty(), "{:?}", stub.calls());

    // A call that Google refuses uses the approval up all the same.
    stub.mode("rate");
    let drain = [DRAIN, &["--", &name]].concat();
    assert_eq!(shipped(root, &drain)["failed"], json!([id]));
    assert_eq!(stub.calls().len(), 1);
    let failed = get(root, &record_path(id));
    assert!(failed["sendApproval"].is_null(), "{failed}");
    stub.mode("ok");
    let report = shipped(root, &drain);
    assert!(report["held"][id].is_string(), "{report}");
    assert_eq!(get(root, &record_path(id)), failed);
    assert_eq!(stub.calls().len(), 1);
}

// `google end` as people run it, with the current intent of the record.
#[cfg(unix)]
fn end_args<'a>(id: &'a str, intent: &'a str, stated: bool) -> Vec<&'a str> {
    let mut args = vec!["google", "end", "--intent", intent];
    if stated {
        args.push("--not-applied");
    }
    args.extend(["--", id]);
    args
}
#[cfg(unix)]
const NEEDS: &str = "is not an insert that was never called";
#[cfg(unix)]
fn end_refused(root: &Path, id: &str, stated: bool, why: &str) {
    let name = name_of(root, id);
    let intent = name.split_once('=').unwrap().1;
    let args = end_args(id, intent, stated);
    shipped_refused(root, &args, why);
    let out = shipped_cli(root, &args).output().unwrap();
    let error = String::from_utf8(out.stderr).unwrap();
    // The person states it after a check, so no text offers it to paste.
    assert!(!error.contains("--not-applied"), "{error}");
}
// The record is moved as it is, and nothing else changes.
#[cfg(unix)]
fn ends(root: &Path, id: &str, stated: bool) {
    let name = name_of(root, id);
    let intent = name.split_once('=').unwrap().1;
    let calls = call_count(root);
    let mut expected = snapshot(root);
    let file = format!(".maru/today/outbox-ended/{id}.json");
    let record = expected.remove(&root.join(record_path(id))).unwrap();
    expected.insert(root.join(&file), record);
    expected.insert(root.join(&file).parent().unwrap().into(), vec![]);
    let report = shipped(root, &end_args(id, intent, stated));
    assert_eq!(report, json!({"ended":id,"recordFile":file}));
    assert_eq!(snapshot(root), expected);
    assert_eq!(call_count(root), calls);
}

// Ending frees what waited for the record. It undoes nothing: the next plan
// queues the change again as long as the note calls for it.
#[cfg(unix)]
#[test]
fn an_ended_record_holds_nothing_and_its_change_can_be_planned_again() {
    use gws_stub::*;
    for provider in ["fixture", "gws"] {
        let stub = Stub::new();
        let case = json!({"notes":{(ONE):TIMED,(TWO):TIMED}});
        let tmp = fixture(&case);
        let root = tmp.path();
        let plan = shipped(root, PREVIEW);
        shipped(root, &publish_reviewed(&plan));
        if provider == "gws" {
            go_live(root, &stub);
        }
        let id_of = |path: &str| pending_for(root, path)["id"].as_str().unwrap().to_owned();
        let (id, waits) = (id_of(ONE), id_of(TWO));
        let mut record = pending_for(root, ONE);
        record["status"] = json!("syncing");
        record["attempts"] = json!(1);
        record["lastError"] = json!("provider_outcome_unknown: test");
        save(root, &record_path(&id), &record);
        let next = name_of(root, &waits);
        let view = shipped(root, &[VIEW, &["--", &next]].concat());
        assert_eq!(view["records"][0]["outcome"], "hold", "{view}");

        // Refusals change nothing, and the first one that applies is named.
        shipped_refused(root, &end_args("other", "x", true), "unknown outbox id");
        shipped_refused(
            root,
            &end_args(&id, "x", true),
            "changed since its intent was shown",
        );
        end_refused(root, &id, false, NEEDS);
        let taken = format!(".maru/today/outbox-ended/{id}.json");
        put(root, &taken, "{}");
        end_refused(root, &id, true, "already exists");
        fs::remove_file(root.join(&taken)).unwrap();
        save(root, &record_path(&id), &web(record.clone()));
        shipped_refused(root, &end_args(&id, "x", true), LEAVE);
        save(root, &record_path(&id), &record);

        ends(root, &id, true);
        assert!(!root.join(RECEIPTS).exists(), "{provider}");
        assert_eq!(names(root), std::slice::from_ref(&next), "{provider}");
        // The preview is free again as well.
        let plan = shipped(root, PREVIEW);
        assert_eq!(plan["counts"]["inserts"], 1, "{plan}");
        assert!(
            (plan["held"].as_object().unwrap().keys()).all(|key| *key == waits),
            "{plan}"
        );
        let view = shipped(root, &[VIEW, &["--", &next]].concat());
        if provider == "gws" {
            // Only its own hold is left, and it can be ended as well.
            let why = view["records"][0]["reason"].as_str().unwrap();
            assert!(why.contains(UNSENT), "{view}");
            ends(root, &waits, true);
            assert_eq!(shipped(root, PREVIEW)["counts"]["inserts"], 2);
            assert_eq!(call_count(root), 0);
            continue;
        }
        assert_eq!(view["records"][0]["outcome"], "send", "{view}");
        let sent = shipped(root, &[DRAIN, &["--", &next]].concat());
        assert_eq!(sent["synced"], json!([waits]), "{sent}");
        assert_eq!(call_count(root), 1, "{provider}");

        // A settled record stays, and so does one whose receipt is only saved.
        end_refused_settled(root, &waits);
        let mut unsettled = get(root, &record_path(&waits));
        unsettled["status"] = json!("syncing");
        save(root, &record_path(&waits), &unsettled);
        end_refused(root, &waits, true, "already has a receipt");
        unsettled["calendar"]["summary"] = json!("Other");
        save(root, &record_path(&waits), &unsettled);
        end_refused(root, &waits, true, "reused with different input");

        unsettled["calendar"]["summary"] = json!("Initial");
        unsettled["status"] = json!("synced");
        save(root, &record_path(&waits), &unsettled);
        let plan = shipped(root, PREVIEW);
        shipped(root, &publish_reviewed(&plan));
        assert_ne!(pending_for(root, ONE)["id"], json!(id), "{provider}");
    }
}
#[cfg(unix)]
fn end_refused_settled(root: &Path, id: &str) {
    let status = shipped(root, STATUS);
    let rows = status.as_array().unwrap();
    let row = rows.iter().find(|r| r["id"] == id).unwrap();
    let intent = row["intent"].as_str().unwrap();
    shipped_refused(root, &end_args(id, intent, true), "already synced");
}

// Without the statement only an insert that was never called can be ended.
#[cfg(unix)]
#[test]
fn ending_a_record_needs_a_statement_for_what_it_may_have_left() {
    use gws_stub::*;
    const UNKNOWN: &str = "provider_outcome_unknown: test";
    const DENIED: &str = "simulated auth failure";
    let task = |id: &str| {
        format!(
            "---\ntitle: T\nstatus: active\ngoogleTaskId: {id}\ngoogleTaskListId: resolved\n---\n"
        )
    };
    let plain = || "---\ntitle: T\nstatus: active\n---\n".to_owned();
    let timed = || TIMED.to_owned();
    let event = |id: &str| linked(TIMED, id);
    let insert = |calendar: bool, saved: &str| {
        let mut record = insert_record(calendar, "one", ONE);
        record["googleTaskId"] = json!(saved);
        record
    };
    let op = |op: &str| {
        let mut record = task_delete("one", "x");
        record["op"] = json!(op);
        record
    };
    let removal = json!({"id":"one","op":"calendarDelete","taskPath":ONE,"googleTaskId":"x","calendarId":DEFAULT});
    let stub = Stub::new();
    for provider in ["fixture", "gws"] {
        for (n, (record, status, attempts, error, note, free)) in [
            (insert(true, ""), "ready", 0, None, timed(), true),
            (insert(false, ""), "ready", 0, None, plain(), true),
            (insert(true, ""), "prepared", 0, None, timed(), true),
            (insert(false, ""), "prepared", 0, None, plain(), true),
            (
                insert(true, ""),
                "prepared",
                0,
                Some(DENIED),
                timed(),
                false,
            ),
            // Something says that a call was tried, also one without effect.
            (insert(true, ""), "ready", 1, None, timed(), false),
            (insert(true, ""), "ready", 0, Some(""), timed(), false),
            (insert(true, ""), "ready", 0, Some(DENIED), timed(), false),
            (insert(true, ""), "authBlocked", 1, Some(""), timed(), false),
            (insert(false, ""), "retryNeeded", 0, None, plain(), false),
            (insert(false, ""), "syncing", 0, None, plain(), false),
            // The record can be the last trace of an item or of a change.
            (insert(true, "x"), "ready", 0, None, timed(), false),
            (insert(true, "x"), "ready", 0, None, event("x"), false),
            (insert(false, "x"), "ready", 0, None, plain(), false),
            (insert(false, "x"), "ready", 0, None, task("x"), false),
            (op("complete"), "ready", 0, None, task("x"), false),
            (op("reopen"), "ready", 0, None, plain(), false),
            (op("complete"), "prepared", 0, None, task("x"), false),
            (
                op("complete"),
                "prepared",
                1,
                Some(UNKNOWN),
                task("x"),
                false,
            ),
            (op("delete"), "ready", 0, None, plain(), false),
            (removal.clone(), "ready", 0, None, plain(), false),
            (removal.clone(), "syncing", 1, None, event("x"), false),
        ]
        .into_iter()
        .enumerate()
        {
            let at = format!("{provider} {n}");
            let tmp = fixture(&json!({"notes":{(ONE):note}}));
            let root = tmp.path();
            if provider == "gws" {
                go_live(root, &stub);
            }
            let mut record = record;
            record["status"] = json!(status);
            record["attempts"] = json!(attempts);
            if let Some(error) = error {
                record["lastError"] = json!(error);
            }
            save(root, &record_path("one"), &record);
            if !free {
                end_refused(root, "one", false, NEEDS);
            }
            ends(root, "one", !free);
            assert!(names(root).is_empty(), "{at}");
            // The end leaves the notes, so the next plan goes by them.
            let plan = shipped(root, PREVIEW);
            assert_eq!(
                plan["counts"]["adopted"],
                usize::from(note.contains("calendarEventId")),
                "{at}: {plan}"
            );
        }
        assert!(stub.calls().is_empty(), "{provider}");
    }

    // A failed move leaves nothing behind, not even the folder for it.
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    save(tmp.path(), &record_path("one"), &insert(true, ""));
    let set = |mode| {
        use std::os::unix::fs::PermissionsExt;
        let outbox = tmp.path().join(".maru/today/outbox");
        fs::set_permissions(outbox, fs::Permissions::from_mode(mode)).unwrap();
    };
    set(0o555);
    let writable = fs::write(tmp.path().join(record_path("probe")), "").is_ok();
    // The permissions do not bind root.
    if !writable {
        let before = snapshot(tmp.path());
        end_refused(
            tmp.path(),
            "one",
            true,
            "Check permissions on .maru/today/outbox and",
        );
        assert_eq!(snapshot(tmp.path()), before);
    }
    set(0o755);
}

// Another editor can complete a note while a drain looks at its preparation.
// Whatever the drain sees, it drops the record or holds it, and never calls.
#[cfg(unix)]
#[test]
fn gws_note_that_lands_during_a_drain_is_not_sent() {
    use gws_stub::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    let stub = Stub::new();
    let path = "tasks/active/task.md";
    let note = |status: &str| {
        format!("---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n")
    };
    let tmp = live(&json!({"notes":{(path):note("active")}}), &stub);
    let root = tmp.path();
    let mut prepared = task_delete("prepared", "x");
    prepared["op"] = json!("complete");
    prepared["status"] = json!("prepared");
    prepared["taskPath"] = json!(path);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Outside the note folders, so no scan sees the half-written file.
            let next = root.join("next.md");
            while !stop.load(Ordering::Relaxed) {
                for status in ["done", "active"] {
                    fs::write(&next, note(status)).unwrap();
                    fs::rename(&next, root.join(path)).unwrap();
                }
            }
        });
        let runs = std::panic::catch_unwind(|| {
            for _ in 0..200 {
                save(root, &record_path("prepared"), &prepared);
                let name = name_of(root, "prepared");
                let report = shipped(root, &[DRAIN, &["--", &name]].concat());
                assert!(stub.calls().is_empty(), "{report}");
                if report["discarded"] != json!(["prepared"]) {
                    let reason = report["held"]["prepared"].as_str().unwrap();
                    assert!(reason.contains(BLOCKED), "{report}");
                    assert_eq!(get(root, &record_path("prepared")), prepared);
                }
            }
        });
        stop.store(true, Ordering::Relaxed);
        if let Err(panic) = runs {
            std::panic::resume_unwind(panic);
        }
    });
}

// The same for an approved change while another record no longer matches its
// receipt, which holds every call. The note is read once for both.
#[cfg(unix)]
#[test]
fn gws_note_that_lands_during_a_drain_waits_for_a_changed_record() {
    use gws_stub::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    let stub = Stub::new();
    let path = "tasks/active/task.md";
    let note = |status: &str| {
        format!("---\ntitle: T\nstatus: {status}\ngoogleTaskId: x\ngoogleTaskListId: list\n---\n")
    };
    let tmp = live(&json!({"notes":{(path):note("done")}}), &stub);
    let root = tmp.path();
    let mut prepared = task_delete("prepared", "x");
    prepared["op"] = json!("complete");
    prepared["status"] = json!("prepared");
    prepared["taskPath"] = json!(path);
    save(root, &record_path("prepared"), &prepared);
    let name = name_of(root, "prepared");
    let intent = name.split_once('=').unwrap().1;
    let approve = ["google", "approve", "--intent", intent, "--", "prepared"];
    shipped(root, &approve);
    let prepared = get(root, &record_path("prepared"));
    let mut changed = task_delete("m", "task-m");
    save(root, &record_path("m"), &changed);
    let queued = name_of(root, "m");
    let receipt = json!({"intent":queued.split_once('=').unwrap().1,"result":"task-m"});
    save(
        root,
        GWS_RECEIPTS,
        &json!({"schema":"atask.gws-receipts.v1","receipts":{"m":receipt}}),
    );
    changed["googleTaskListId"] = json!("other");
    save(root, &record_path("m"), &changed);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let next = root.join("next.md");
            while !stop.load(Ordering::Relaxed) {
                for status in ["done", "active"] {
                    fs::write(&next, note(status)).unwrap();
                    fs::rename(&next, root.join(path)).unwrap();
                }
            }
        });
        let runs = std::panic::catch_unwind(|| {
            for _ in 0..200 {
                save(root, &record_path("prepared"), &prepared);
                let report = shipped(root, &[DRAIN, &["--", &name]].concat());
                assert!(stub.calls().is_empty(), "{report}");
                if report["discarded"] != json!(["prepared"]) {
                    let reason = report["held"]["prepared"].as_str().unwrap();
                    assert!(reason.contains("no longer matches its receipt"), "{report}");
                    assert_eq!(get(root, &record_path("prepared")), prepared);
                }
            }
        });
        stop.store(true, Ordering::Relaxed);
        if let Err(panic) = runs {
            std::panic::resume_unwind(panic);
        }
    });
}

// The archive check of docs/release.md, run as it is printed there.
#[cfg(unix)]
#[test]
fn the_release_check_finds_the_test_switch_and_unreadable_archives() {
    let doc = include_str!("../docs/release.md");
    let (_, check) = doc.split_once("check_switch() (").unwrap();
    let (body, _) = check.split_once("\n)\n").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let pack = |name: &str, binary: &str| {
        fs::write(tmp.path().join("atask"), binary).unwrap();
        let made = Command::new("tar")
            .args(["-czf", name, "atask"])
            .current_dir(tmp.path())
            .status();
        assert!(made.unwrap().success());
    };
    pack("clean", "a binary");
    pack("empty", "");
    pack("switch", &format!("a binary {LIVE_SEND}"));
    fs::write(tmp.path().join("broken"), "x").unwrap();
    let run = |last: &str| {
        let script = format!("f() ({body}\n)\nf clean clean clean {last}");
        let mut sh = Command::new("sh");
        let out = sh.args(["-c", &script]).current_dir(tmp.path()).output();
        let out = out.unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(
        run("clean"),
        (true, "no test switch in 4 archives\n".into())
    );
    for (last, why) in [
        ("switch", "the test switch may be in switch"),
        ("broken", "cannot read atask in broken"),
        ("empty", "cannot read atask in empty"),
        ("missing", "cannot read atask in missing"),
        ("", "expected 4 archives, not 3"),
    ] {
        assert_eq!(run(last), (false, format!("{why}\n")), "{last}");
    }
}

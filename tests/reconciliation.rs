//! All commands run against isolated, synthetic workspaces.
use atask_core::Workspace;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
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
const OUTBOX: &str = ".maru/today/outbox";
const PREVIEW: &[&str] = &["calendar", "sync", "--dry-run"];
const PUBLISH: &[&str] = &["calendar", "sync", "--simulate"];
const DRAIN: &[&str] = &["google", "drain"];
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
    parse(&fs::read_to_string(root.join(path)).unwrap())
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
fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atask"));
    cmd.arg("--workspace")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}
fn ok(root: &Path, args: &[&str]) -> Value {
    let out = cli(root, args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
fn held(root: &Path, id: &str, why: &str) -> Value {
    let record = record_path(id);
    let before = fs::read(root.join(&record)).unwrap();
    let report = ok(root, DRAIN);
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
        for k in ["destination", "actions", "counts"] {
            assert_eq!(plan[k], case["expected"][k], "{k}");
        }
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
        &["complete", path, "--expected-revision", &hash(note)],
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

#[test]
fn duplicate_inserts_never_reach_provider_even_after_commit_before_binding() {
    for (op, collection) in [("calendarUpsert", "events"), ("upsert", "tasks")] {
        for interrupted in [false, true] {
            let tmp = fixture(&parse(INITIAL));
            let root = tmp.path();
            let path = "tasks/active/focus.md";
            let note = fs::read_to_string(root.join(path)).unwrap();
            let first = record_path("first");
            let second = record_path("second");
            let mut record =
                json!({"id":"first","op":op,"taskPath":path,"status":"ready","googleTaskId":""});
            if op == "calendarUpsert" {
                record["calendarId"] = json!("team");
                record["calendar"] = json!({"summary":"Focus block","startIso":"2026-07-21T10:00:00+09:00","endIso":"2026-07-21T11:00:00+09:00","timeZone":"Asia/Seoul"});
            } else {
                record["payload"] = json!({"title":"Focus block","notes":""});
            }
            save(root, &first, &record);
            if interrupted {
                ok(root, DRAIN);
                record["status"] = json!("syncing");
                save(root, &first, &record);
                put(root, path, &note);
                if root.join(LEDGER).exists() {
                    fs::remove_file(root.join(LEDGER)).unwrap();
                }
            }
            record["status"] = json!("ready");
            record["id"] = json!("second");
            save(root, &second, &record);
            let before = snapshot(root);
            for _ in 0..2 {
                refused(root, DRAIN, "first and second");
                assert_eq!(
                    get(root, STATE)["calls"].as_array().unwrap().len(),
                    usize::from(interrupted)
                );
                assert_eq!(snapshot(root), before);
            }
            fs::remove_file(root.join(second)).unwrap();
            ok(root, DRAIN);
            ok(root, DRAIN);
            let state = get(root, STATE);
            let result = get(root, &first);
            let id = result["googleTaskId"].as_str().unwrap();
            assert_eq!(state["calls"].as_array().unwrap().len(), 1);
            assert_eq!(state[collection].as_object().unwrap().len(), 1);
            assert!(state[collection].get(id).is_some());
            assert!(fs::read_to_string(root.join(path)).unwrap().contains(id));
            if op == "calendarUpsert" {
                let ledger = get(root, LEDGER);
                assert_eq!(ledger["events"].as_object().unwrap().len(), 1);
                assert_eq!(ledger["events"][id]["relPath"], path);
                assert_eq!(ledger["events"][id]["calendarId"], DEFAULT);
            } else {
                assert!(!root.join(LEDGER).exists())
            }
        }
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
        assert_eq!(plan["actions"], case["expected"]["actions"]);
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
fn sync_supersedes_only_unsent_moved_upserts() {
    for patch in [false, true] {
        let tmp = pair();
        let root = tmp.path();
        if patch {
            let mut entry = parse(TRACKED)["ledger"]["events"]["evt-a"].clone();
            entry["relPath"] = json!(ONE);
            save(root, LEDGER, &json!({"schema":1,"events":{"evt-a":entry}}));
            put(
                root,
                ONE,
                &TIMED.replace("title:", "calendarEventId: evt-a\ntitle:"),
            );
        }
        ok(root, PUBLISH);
        let record = pending_for(root, ONE);
        let id = record["id"].as_str().unwrap();
        move_one(root);
        let report = held(root, id, "calendar sync --simulate");
        assert_eq!(report["synced"].as_array().unwrap().len(), 1);
        assert_eq!(get(root, STATE)["calls"].as_array().unwrap().len(), 1);
        let before = snapshot(root);
        let preview = ok(root, PREVIEW);
        assert_eq!(preview["superseded"], json!([id]));
        assert_eq!(snapshot(root), before);
        let plan = ok(root, PUBLISH);
        assert_eq!(plan["superseded"], preview["superseded"]);
        assert_eq!(
            plan["actions"][0]["action"],
            if patch { "patch" } else { "insert" }
        );
        assert_eq!(plan["actions"][0]["relPath"], MOVED);
        assert!(!root.join(record_path(id)).exists());
        ok(root, DRAIN);
        converged(root, 2, 2);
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
    assert_eq!(plan["actions"], json!([{"relPath":ONE,"action":"insert"}]));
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
    held(root, "obsolete", "YAML merge");
    assert_eq!(before, snapshot(root));
}

#[test]
fn prepared_deletes_only_replay_landed_and_authorized_effects_once() {
    let tmp = fixture(&parse(TRACKED));
    let root = tmp.path();
    let mut state = get(root, STATE);
    state["tasks"] = json!({"gone":{},"present":{}});
    state["events"] = json!({"evt-c":{},"evt-d":{},"evt-a":{},"foreign":{}});
    save(root, STATE, &state);
    for (id, path) in [
        ("gone", "tasks/active/gone.md"),
        ("present", "tasks/active/a.md"),
    ] {
        save(
            root,
            &record_path(id),
            &json!({
                "id":id,"op":"delete","taskPath":path,"googleTaskId":id,"status":"prepared","attempts":0
            }),
        );
    }
    for (id, path) in [
        ("evt-c", "tasks/active/c.md"),
        ("evt-d", "calendar/d.md"),
        ("evt-a", "tasks/active/a.md"),
        ("foreign", "calendar/foreign.md"),
    ] {
        save(
            root,
            &record_path(id),
            &json!({
                "id":id,"op":"calendarDelete","taskPath":path,"googleTaskId":id,
                "calendarId":DEFAULT,"status":"prepared","attempts":0
            }),
        );
    }
    let report = ok(root, DRAIN);
    assert_eq!(report["synced"], json!(["evt-c", "evt-d", "gone"]));
    assert!(
        report["held"]["present"]
            .as_str()
            .unwrap()
            .contains("did not land")
    );
    assert_eq!(get(root, &record_path("present"))["status"], "prepared");
    assert!(
        report["held"]["foreign"]
            .as_str()
            .unwrap()
            .contains("ledger-owned")
    );
    assert!(
        report["held"]["evt-a"]
            .as_str()
            .unwrap()
            .contains("live note")
    );
    let saved = get(root, STATE);
    assert_eq!(saved["calls"].as_array().unwrap().len(), 3);
    assert_eq!(saved["tasks"], json!({"present":{}}));
    assert_eq!(saved["events"], json!({"evt-a":{},"foreign":{}}));
    let ledger = get(root, LEDGER);
    for id in ["evt-c", "evt-d"] {
        assert!(ledger["events"].get(id).is_none());
    }
    assert!(ledger["events"].get("evt-a").is_some());
    assert!(
        !fs::read_to_string(root.join("calendar/d.md"))
            .unwrap()
            .contains("calendarEventId")
    );
    for id in ["evt-c", "evt-d", "gone"] {
        let file = record_path(id);
        let mut record = get(root, &file);
        assert_eq!(record["status"], "synced");
        record["status"] = json!("prepared");
        save(root, &file, &record);
    }
    assert_eq!(ok(root, DRAIN)["synced"], report["synced"]);
    let before = snapshot(root);
    assert_eq!(ok(root, DRAIN)["synced"], json!([]));
    assert_eq!(get(root, STATE), saved);
    assert_eq!(snapshot(root), before);
}

#[test]
fn reopening_before_drain_holds_stale_completions_without_a_call() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    let note = include_str!("fixtures/active.md");
    put(root, ONE, note);
    let done = ok(root, &["complete", ONE, "--expected-revision", &hash(note)]);
    let mut record = pending_for(root, ONE);
    let id = record["id"].as_str().unwrap().to_owned();
    ok(
        root,
        &[
            "reopen",
            done["path"].as_str().unwrap(),
            "--expected-revision",
            done["revision"].as_str().unwrap(),
        ],
    );
    held(root, &id, "stale task transition");
    record["status"] = json!("syncing");
    save(root, &record_path(&id), &record);
    move_one(root);
    held(root, &id, "stale task transition");
    assert_eq!(get(root, STATE)["calls"], json!([]));
}

#[test]
fn malformed_prepared_and_upsert_notes_name_the_repair_target() {
    let tmp = fixture(&parse(INITIAL));
    let root = tmp.path();
    put(root, "tasks/active/focus.md", "---\nstatus: [\n---\n");
    for (op, status) in [("complete", "prepared"), ("upsert", "ready")] {
        let mut record = task_upsert("old");
        record["op"] = json!(op);
        record["status"] = json!(status);
        save(root, &record_path("patch"), &record);
        let report = held(root, "patch", "repair YAML frontmatter");
        assert!(
            report["held"]["patch"]
                .as_str()
                .unwrap()
                .contains("tasks/active/focus.md")
        );
    }
    assert_eq!(get(root, STATE)["calls"], json!([]));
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
fn persisted_insert_recovers_only_local_bindings_without_a_patch() {
    for status in ["syncing", "retryNeeded", "authBlocked"] {
        for linked in [false, true] {
            let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
            let root = tmp.path();
            let record = persisted_insert(root, status);
            let id = record["id"].as_str().unwrap();
            if linked {
                put(
                    root,
                    ONE,
                    &TIMED.replace("title:", "calendarEventId: desktop-event\ntitle:"),
                );
            }
            if status != "syncing" {
                ok(root, &["google", "retry", id]);
            }
            let queued = get(root, &record_path(id));
            let before = get(root, STATE);
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
            assert_eq!(get(root, STATE), before);
            let entry = &get(root, LEDGER)["events"]["desktop-event"];
            assert_eq!(entry["relPath"], ONE);
            assert_eq!(entry["payload"], record["calendar"]);
            assert!(
                fs::read_to_string(root.join(ONE))
                    .unwrap()
                    .contains("calendarEventId: desktop-event")
            );
            // Crash again after the ledger write, before the status change.
            save(root, &record_path(id), &queued);
            assert_eq!(ok(root, DRAIN)["synced"], json!([id]));
            assert_eq!(get(root, STATE), before);
            converged(root, 0, 1);
        }
    }
}

#[test]
fn persisted_id_with_a_verified_empty_id_receipt_settles_once() {
    let tmp = pair();
    let root = tmp.path();
    ok(root, PUBLISH);
    let mut record = pending_for(root, ONE);
    interrupt_one(root, &record);
    let id = record["id"].as_str().unwrap().to_owned();
    let state = get(root, STATE);
    record["googleTaskId"] = state["receipts"][&id]["result"].clone();
    record["status"] = json!("syncing");
    record["lastError"] =
        json!("provider_outcome_unknown: verify the external result before retry");
    save(root, &record_path(&id), &record);
    let mut changed = state.clone();
    changed["events"][record["googleTaskId"].as_str().unwrap()]["summary"] =
        json!("Changed elsewhere");
    save(root, STATE, &changed);
    let other = pending_for(root, TWO);
    let other_path = record_path(other["id"].as_str().unwrap());
    fs::remove_file(root.join(&other_path)).unwrap();
    let before = snapshot(root);
    held(root, &id, "not ledger-owned");
    assert_eq!(snapshot(root), before);
    save(root, STATE, &state);
    save(root, &other_path, &other);
    assert_eq!(ok(root, DRAIN)["synced"].as_array().unwrap().len(), 2);
    assert_eq!(
        get(root, LEDGER)["events"][record["googleTaskId"].as_str().unwrap()]["relPath"],
        ONE
    );
    converged(root, 2, 2);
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
        let report = held(root, id, "google drain");
        assert_eq!(report["held"].as_object().unwrap().len(), 2);
        assert_eq!(snapshot(root), before);
        fs::rename(root.join(MOVED), root.join(ONE)).unwrap();
        if status == "retryNeeded" {
            ok(root, &["google", "retry", id]);
        }
        if status == "ready" {
            // The bare ready record lacks evidence distinguishing it from an unowned patch.
            held(root, id, "not ledger-owned");
            put(
                root,
                ONE,
                &TIMED.replace("title:", "calendarEventId: desktop-event\ntitle:"),
            );
            let before = snapshot(root);
            held(root, id, "not ledger-owned");
            assert_eq!(snapshot(root), before);
            continue;
        }
        ok(root, DRAIN);
        move_one(root);
        ok(root, PUBLISH);
        converged(root, 1, 2);
    }
}

#[test]
fn missing_or_conflicting_insert_evidence_never_authorizes_a_provider_patch() {
    let tmp = fixture(&json!({"notes":{(ONE):TIMED}}));
    let root = tmp.path();
    let record = persisted_insert(root, "syncing");
    let id = record["id"].as_str().unwrap();
    let state = get(root, STATE);
    for event in [json!(null), json!({"summary":"unrelated"})] {
        let mut other = state.clone();
        other["events"]["desktop-event"] = event;
        save(root, STATE, &other);
        let before = snapshot(root);
        held(root, id, "not ledger-owned");
        assert_eq!(snapshot(root), before);
    }
    save(root, STATE, &state);
    put(
        root,
        ONE,
        &TIMED.replace("title:", "calendarEventId: different\ntitle:"),
    );
    held(root, id, "another event");
    assert_eq!(get(root, STATE), state);
    assert!(!root.join(LEDGER).exists());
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
        plan["actions"],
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
    for kind in ["unsent", "sent", "syncing", "uncertain", "receipt"] {
        let tmp = queued_delete();
        let root = tmp.path();
        let mut deletion = pending_for(root, ONE);
        let id = deletion["id"].as_str().unwrap().to_owned();
        match kind {
            "sent" => deletion["attempts"] = json!(1),
            "syncing" => deletion["status"] = json!("syncing"),
            "uncertain" => deletion["lastError"] = json!("provider_outcome_unknown: interrupted"),
            "receipt" => {
                let ledger = get(root, LEDGER);
                ok(root, DRAIN);
                save(root, LEDGER, &ledger);
            }
            _ => (),
        }
        save(root, &record_path(&id), &deletion);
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

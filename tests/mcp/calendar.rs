use super::{Server, cli};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::TempDir;

const CONFIG: &str = include_str!("../fixtures/calendar/workspace.config.yaml");
const STATE: &str = "atask-fixture.json";
const OUTBOX: &str = ".maru/today/outbox";

fn read(root: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap()
}

fn fixture() -> TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let case: Value =
        serde_json::from_str(include_str!("../fixtures/calendar/no-ledger.json")).unwrap();
    for (path, note) in case["notes"].as_object().unwrap() {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, note.as_str().unwrap()).unwrap();
    }
    fs::create_dir(root.join(".maru")).unwrap();
    fs::write(root.join(".maru/atask.lock"), "").unwrap();
    fs::write(
        root.join("workspace.config.yaml"),
        CONFIG.replacen(
            "task_management:",
            "task_management:\n  gws_binary: fake-gws",
            1,
        ),
    )
    .unwrap();
    let state = json!({"schema":"atask.fake.v1","calls":[], "bridge":{
        "complete":true,"start":"2026-07-22T00:00:00Z","end":"2026-07-23T00:00:00Z",
        "sources":{"src":[{"items":[{"id":"new","start":"2026-07-22T12:00:00Z","end":"2026-07-22T14:00:00Z"}]}]},
        "destination":[{"items":[]}]
    }});
    fs::write(root.join(STATE), state.to_string()).unwrap();
    workspace
}

#[test]
fn calendar_previews_and_replay_match_the_cli() {
    let workspace = fixture();
    let root = workspace.path();
    let mut server = Server::new(root);
    let original = read(root, STATE);
    let plan = cli(root, &["calendar", "sync", "--dry-run"]);
    assert_eq!(plan["counts"]["inserts"], 1);
    assert_eq!(
        server.call(
            "atask_calendar_sync",
            json!({"mode":"dry-run","destination":"team"})
        ),
        plan
    );
    assert_eq!(
        server.call("atask_calendar_bridge", json!({})),
        cli(root, &["calendar", "bridge", "--dry-run"])
    );
    for (dest, cause) in [("shared", "read_only"), ("other", "not_default")] {
        let refusal = server.refused(
            "atask_calendar_sync",
            json!({"mode":"simulate","destination":dest}),
        );
        assert!(refusal.contains(cause), "{refusal}");
    }
    assert!(!root.join(OUTBOX).exists());
    assert_eq!(read(root, STATE), original);
    let refusal = server.refused(
        "atask_calendar_sync",
        json!({"mode":"simulate","plan":"other"}),
    );
    assert!(refusal.contains("reviewed"), "{refusal}");
    assert!(!root.join(OUTBOX).exists());
    let refusal = server.refused(
        "atask_calendar_sync",
        json!({"mode":"dry-run","plan":plan["fingerprint"]}),
    );
    assert!(refusal.contains("Leave plan out"), "{refusal}");
    let queued = server.call(
        "atask_calendar_sync",
        json!({"mode":"simulate","plan":plan["fingerprint"]}),
    );
    assert_eq!(queued["counts"], plan["counts"]);
    let pending = server.call("atask_google_status", json!({}));
    assert_eq!(pending, cli(root, &["google", "status"]));
    assert_eq!(pending.as_array().unwrap().len(), 1);
    let id = pending[0]["id"].as_str().unwrap();
    // A record of a web action says so here too, because MCP has no drain view.
    assert_eq!(pending[0].get("webHold"), Some(&Value::Null));
    let file = Path::new(OUTBOX).join(format!("{id}.json"));
    let queued = fs::read(root.join(&file)).unwrap();
    let mut web = read(root, file.to_str().unwrap());
    web["webActionId"] = json!("8a3c5f0e-7a51-4c0b-9b1e-2f6d0c4b9a17");
    fs::write(root.join(&file), web.to_string()).unwrap();
    let listed = server.call("atask_google_status", json!({}));
    assert_eq!(listed[0]["status"], "ready");
    let why = listed[0]["webHold"].as_str().unwrap();
    assert!(why.contains("belongs to a web action"), "{why}");
    fs::write(root.join(&file), queued).unwrap();
    let mut state = read(root, STATE);
    assert_eq!(state["calls"], json!([]));
    state["failOnce"] = json!([id]);
    fs::write(root.join(STATE), state.to_string()).unwrap();
    let failed = server.call("atask_google_drain", json!({}));
    assert_eq!(failed["failed"], json!([id]));
    assert_eq!(
        server.call("atask_google_retry", json!({"id":id})),
        json!({"requeued":id})
    );
    assert_eq!(
        server.call("atask_google_drain", json!({}))["synced"],
        json!([id])
    );
    assert_eq!(
        server.call("atask_google_drain", json!({})),
        cli(root, &["google", "drain"])
    );
    let final_state = read(root, STATE);
    assert_eq!(final_state["calls"].as_array().unwrap().len(), 2);
    assert_eq!(final_state["events"].as_object().unwrap().len(), 1);
    assert_eq!(
        cli(root, &["calendar", "sync", "--dry-run"])["counts"]["inserts"],
        0
    );
}

#[test]
fn uncertain_records_stay_held_and_mcp_cannot_run_a_configured_client() {
    let workspace = fixture();
    let root = workspace.path();
    let mut server = Server::new(root);
    fs::create_dir_all(root.join(OUTBOX)).unwrap();
    let file = root.join(OUTBOX).join("first.json");
    let record = json!({
        "id":"first","op":"complete","status":"authBlocked","googleTaskId":"existing",
        "taskPath":"tasks/active/focus.md","lastError":"provider_outcome_unknown: interruption"
    })
    .to_string();
    fs::write(&file, &record).unwrap();
    let refusal = server.refused("atask_google_retry", json!({"id":"first"}));
    assert!(refusal.contains("uncertain"), "{refusal}");
    let held = server.call("atask_google_drain", json!({}));
    assert_eq!(held, cli(root, &["google", "drain"]));
    assert!(
        held["held"]["first"]
            .as_str()
            .unwrap()
            .contains("uncertain")
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), record);
    assert_eq!(read(root, STATE)["calls"], json!([]));

    // Switch config in the same session. A local, inert file stands in for
    // the explicitly configured executable. The refusal precedes replay.
    let stub = root.join("unused-client");
    fs::write(&stub, "").unwrap();
    let config = json!({"task_management":{"provider":"gws","gws_binary":stub}});
    fs::write(root.join("workspace.config.yaml"), config.to_string()).unwrap();
    let refusal = server.refused("atask_google_drain", json!({}));
    assert!(refusal.contains("offline fixture"), "{refusal}");
    assert_eq!(fs::read_to_string(file).unwrap(), record);
    assert!(!root.join(".maru/today/gws-receipts.json").exists());
}

// Publishing a plan with the real client approves its records, and no MCP tool
// gives an approval. The preview stays available.
#[test]
fn a_calendar_plan_is_not_published_with_the_real_client() {
    let workspace = fixture();
    let root = workspace.path();
    let mut server = Server::new(root);
    let stub = root.join("unused-client");
    fs::write(&stub, "").unwrap();
    let config = root.join("workspace.config.yaml");
    let live = fs::read_to_string(&config).unwrap().replacen(
        "gws_binary: fake-gws",
        &format!("provider: gws\n  gws_binary: {}", stub.display()),
        1,
    );
    fs::write(&config, live).unwrap();
    let plan = server.call("atask_calendar_sync", json!({"mode":"dry-run"}));
    assert_eq!(plan["counts"]["inserts"], 1, "{plan}");
    assert_eq!(plan, cli(root, &["calendar", "sync", "--dry-run"]));
    let refusal = server.refused(
        "atask_calendar_sync",
        json!({"mode":"dry-run","plan":plan["fingerprint"]}),
    );
    assert!(refusal.contains("Leave plan out"), "{refusal}");
    assert!(!refusal.contains("simulate"), "{refusal}");
    let reviewed = json!({"mode":"simulate","plan":plan["fingerprint"]});
    for args in [json!({"mode":"simulate"}), reviewed] {
        let refusal = server.refused("atask_calendar_sync", args);
        assert!(
            refusal.contains("MCP publishes a calendar plan only on an offline fixture"),
            "{refusal}"
        );
    }
    assert!(!root.join(OUTBOX).exists());
}

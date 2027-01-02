use atask_core::{Change, Clock, Workspace};
use atask_frontmatter::Document;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const ACTIVE: &str = "tasks/active/task.md";
const ARCHIVE: &str = "tasks/archive/task.md";
const NOTE: &str = include_str!("fixtures/active.md");
const DONE: &str = include_str!("fixtures/done.md");
const TODAY: &str = ".maru/today/2026-07-21.json";
const LOG: &str = ".maru/tasks-log.md";
const OUTBOX: &str = ".maru/today/outbox";
const EVENTS: &str = ".maru/today/events/2026-07.jsonl";
const FIXED_DAY: &str = "--day=2026-07-21";

fn hash(input: &str) -> String {
    format!("{:x}", Sha256::digest(input))
}
fn put(root: &Path, path: &str, raw: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, raw).unwrap();
}
fn get(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join(path)).unwrap()
}
fn fixture(note: &str) -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    put(tmp.path(), ACTIVE, note);
    put(
        tmp.path(),
        TODAY,
        include_str!("fixtures/today.json").trim_end(),
    );
    put(tmp.path(), LOG, include_str!("fixtures/tasks-log.md"));
    put(
        tmp.path(),
        ".maru/today/revisions/2026-07-21/previous.json",
        include_str!("fixtures/today.json"),
    );
    tmp
}
fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atask"));
    // Each test owns the temporary root and drops it after the child exits.
    cmd.env("HOME", root)
        .env("USERPROFILE", root)
        .arg("--workspace")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}
fn ok(root: &Path, args: &[&str]) -> Value {
    let result = cli(root, args).output().unwrap();
    assert!(
        result.status.success(),
        "{:?}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}
fn refused(root: &Path, args: &[&str], why: &str) {
    let result = cli(root, args).output().unwrap();
    assert!(!result.status.success());
    let msg = String::from_utf8_lossy(&result.stderr);
    assert!(msg.contains(why), "{msg}");
}
fn clock(minute: u8) -> Clock {
    Clock {
        now: format!("2026-07-21T09:{minute:02}:00+09:00")
            .parse()
            .unwrap(),
        day: "2026-07-21".parse().unwrap(),
    }
}

#[test]
fn round_trips_and_minimal_patches() {
    let mixed = "---\r\n# header\r\nnested:\r\n  status: keep\r\n'uk': |\r\n  status: keep\r\n\"status\":  'open'   # keep\r\ntitle: \"A # B\" # title\r\n---\r\nBody\n---\r\n끝";
    for raw in [
        NOTE,
        DONE,
        mixed,
        "# Bare\n",
        "---\n---",
        "",
        "---\n# keep\n---\nbody",
    ] {
        let mut doc = Document::parse(raw).unwrap();
        doc.patch("missing", None).unwrap();
        assert_eq!(doc.raw().as_bytes(), raw.as_bytes());
    }
    let mut doc = Document::parse(mixed).unwrap();
    doc.patch("status", Some("open")).unwrap();
    assert_eq!(doc.raw(), mixed);
    doc.patch("status", Some("in-progress")).unwrap();
    doc.patch("title", Some("새 제목")).unwrap();
    doc.patch("done", Some("2026-07-21")).unwrap();
    assert_eq!(
        doc.raw(),
        mixed
            .replace("'open'", "in-progress")
            .replace("\"A # B\"", "\"새 제목\"")
            .replace("\r\n---\r\nBody", "\r\ndone: 2026-07-21\r\n---\r\nBody")
    );
    doc.patch("title", None).unwrap();
    assert!(doc.raw().contains("\r\n# title\r\n"));
    assert!(Document::parse("---\nstatus: x\n").is_err());
    let mut multiline = Document::parse("---\ntitle: |\n  long\n---\n").unwrap();
    assert!(multiline.patch("title", Some("short")).is_err());
}

#[test]
fn two_processes_block_then_one_conflicts() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let lock = Workspace::open(root).unwrap().lock().unwrap();
    let mut children = ["first", "second"].map(|title| {
        cli(
            root,
            &[
                "update",
                ACTIVE,
                "--title",
                title,
                "--expected-revision",
                &hash(NOTE),
            ],
        )
        .spawn()
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(150));
    for child in &mut children {
        assert!(child.try_wait().unwrap().is_none());
    }
    assert_eq!(get(root, ACTIVE), NOTE);
    drop(lock);
    let results = children.map(|c| c.wait_with_output().unwrap());
    assert_eq!(results.iter().filter(|o| o.status.success()).count(), 1);
    let loser = results.iter().find(|o| !o.status.success()).unwrap();
    assert!(String::from_utf8_lossy(&loser.stderr).contains("task conflict"));
    assert!(
        ["first", "second"]
            .iter()
            .any(|s| get(root, ACTIVE) == NOTE.replace("Ship", s))
    );
}

// Independently open the proposed desktop lock target. Reusing Workspace::lock
// here would hide a change in which filesystem object the CLI actually locks.
fn desktop_peer_handle(root: &Path) -> fs::File {
    #[cfg(unix)]
    let handle = fs::File::open(root.join(".maru"));
    #[cfg(not(unix))]
    let handle = fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".maru/atask.lock"));
    handle.unwrap()
}

#[test]
fn desktop_lock_holder_wins_and_cli_reports_conflict() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let revision = hash(NOTE);
    assert_eq!(ok(root, &["show", ACTIVE])["revision"], revision);
    let peer = desktop_peer_handle(root);
    peer.lock().unwrap();
    let mut cli_edit = cli(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            &revision,
            FIXED_DAY,
        ],
    )
    .spawn()
    .unwrap();

    // Even a body-only edit invalidates the pending completion and its outbox.
    let current = get(root, ACTIVE);
    assert_eq!(hash(&current), revision);
    let saved = format!("{current}\nDesktop body edit\n");
    put(root, ACTIVE, &saved);
    let after_edit = records(root);
    assert!(cli_edit.try_wait().unwrap().is_none());
    drop(peer);

    let result = cli_edit.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("task conflict: revision changed"), "{error}");
    assert!(error.contains("Run atask show"), "{error}");
    assert_eq!(get(root, ACTIVE), saved);
    assert_eq!(records(root), after_edit);
    assert!(!root.join(ARCHIVE).exists());
    assert!(!root.join(OUTBOX).exists());
}

#[test]
fn cli_wins_and_a_locked_desktop_peer_rejects_stale_revision() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let workspace = Workspace::open(root).unwrap();
    let revision = workspace.show(ACTIVE).unwrap().revision;
    let lock = workspace.lock().unwrap();
    let peer = desktop_peer_handle(root);
    let moving = cli(
        root,
        &["move", ACTIVE, "backlog", "--expected-revision", &revision],
    )
    .spawn()
    .unwrap();
    assert!(matches!(peer.try_lock(), Err(fs::TryLockError::WouldBlock)));
    drop(lock);
    let winner = moving.wait_with_output().unwrap();
    assert!(winner.status.success(), "{winner:?}");
    let moved: Value = serde_json::from_slice(&winner.stdout).unwrap();
    assert_eq!(moved["path"], "tasks/backlog/task.md");
    assert_eq!(moved["revision"], revision);
    let after_move = records(root);

    // Model the delayed peer using the CLI core's locked compare-and-write.
    // A byte-preserving move still invalidates an edit at the original path.
    let conflict = workspace
        .change(ACTIVE, &revision, Change::Complete, &clock(0))
        .unwrap_err()
        .to_string();
    assert!(conflict.contains("task conflict:"), "{conflict}");
    assert!(conflict.contains("moved or removed"), "{conflict}");
    assert!(conflict.contains("Run atask list"), "{conflict}");
    assert!(!root.join(ACTIVE).exists());
    assert_eq!(get(root, "tasks/backlog/task.md"), NOTE);
    assert_eq!(records(root), after_move);
}

fn records(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn visit(root: &Path, here: &Path, files: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(here).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files)
            } else if path.file_name().unwrap() != "atask.lock" {
                files.push((
                    path.strip_prefix(root).unwrap().display().to_string(),
                    fs::read(path).unwrap(),
                ));
            }
        }
    }
    let mut result = Vec::new();
    visit(root, root, &mut result);
    result.sort();
    result
}

#[test]
fn protected_and_stale_writes_change_no_records() {
    for policy in ["true", "'true'", "false"] {
        let note = NOTE.replace(
            "title:",
            &format!("maruCompletionRequired: {policy}\ntitle:"),
        );
        let tmp = fixture(&note);
        let root = tmp.path();
        if policy == "false" {
            put(
                root,
                &format!(".maru/task-completion/policies/{}.json", hash("task-1")),
                r#"{"taskId":"task-1","required":true,"revision":"r1"}"#,
            );
        }
        let before = records(root);
        let rev = hash(&note);
        refused(
            root,
            &["complete", ACTIVE, "--expected-revision", &rev, FIXED_DAY],
            "Maru desktop",
        );
        refused(
            root,
            &["move", ACTIVE, "archive", "--expected-revision", &rev],
            "Maru desktop",
        );
        refused(
            root,
            &[
                "update",
                ACTIVE,
                "--status",
                "done",
                "--expected-revision",
                &rev,
            ],
            "use complete",
        );
        refused(
            root,
            &[
                "complete",
                ACTIVE,
                "--expected-revision",
                "stale",
                FIXED_DAY,
            ],
            "task conflict",
        );
        assert_eq!(records(root), before);
    }
}

fn outbox(root: &Path) -> Vec<Value> {
    let mut rows = vec![];
    for entry in fs::read_dir(root.join(OUTBOX)).unwrap() {
        let path = entry.unwrap().path();
        let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let id = v.as_object_mut().unwrap().remove("id").unwrap();
        assert_eq!(path.file_stem().unwrap().to_str(), id.as_str());
        rows.push(v);
    }
    rows.sort_by_key(|r| r["op"].to_string());
    rows
}

#[test]
fn desktop_complete_reopen() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let ws = Workspace::open(root).unwrap();
    let done = ws
        .change(ACTIVE, &hash(NOTE), Change::Complete, &clock(0))
        .unwrap();
    assert_eq!(done.path, ARCHIVE);
    assert_eq!(get(root, ARCHIVE), DONE);
    assert_eq!(done.revision, hash(DONE));
    assert_eq!(
        get(root, TODAY),
        include_str!("fixtures/completed.json").trim_end()
    );
    let mut expected: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/outbox.json")).unwrap();
    assert_eq!(outbox(root), expected[..1]);
    let file = fs::read_dir(root.join(OUTBOX))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    record["status"] = "synced".into();
    fs::write(file, serde_json::to_vec(&record).unwrap()).unwrap();
    expected[0]["status"] = "synced".into();
    let active = ws
        .change(ARCHIVE, &done.revision, Change::Reopen, &clock(1))
        .unwrap();
    assert_eq!(active.path, ACTIVE);
    assert_eq!(get(root, ACTIVE), NOTE);
    assert_eq!(active.revision, hash(NOTE));
    assert_eq!(outbox(root), expected);
    assert_eq!(
        get(root, TODAY),
        include_str!("fixtures/reopened.json").trim_end()
    );
    let lines = |s: &str| {
        s.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        lines(&get(root, EVENTS)),
        lines(include_str!("fixtures/events.jsonl"))
    );
    assert_eq!(get(root, LOG), include_str!("fixtures/tasks-log.md"));
    assert_eq!(
        get(root, ".maru/today/revisions/2026-07-21/previous.json"),
        include_str!("fixtures/today.json")
    );
}

#[test]
fn every_command_preserves_existing_or_absent_task_log() {
    for existing in [true, false] {
        let tmp = fixture(NOTE);
        let root = tmp.path();
        let log = root.join(LOG);
        if !existing {
            fs::remove_file(&log).unwrap();
        }
        let run = |args: &[&str]| {
            let output = ok(root, args);
            if existing {
                assert_eq!(
                    fs::read(&log).unwrap(),
                    include_bytes!("fixtures/tasks-log.md"),
                    "{args:?}"
                );
            } else {
                assert!(!log.try_exists().unwrap(), "{args:?}");
            }
            output
        };
        run(&["list"]);
        run(&["show", ACTIVE]);
        let mut row = run(&["create", "Check task log"]);
        for (command, options) in [
            ("update", &["--title", "Edited"][..]),
            ("move", &["backlog"][..]),
            ("complete", &[FIXED_DAY][..]),
            ("reopen", &[FIXED_DAY][..]),
        ] {
            let mut args = vec![
                command,
                row["path"].as_str().unwrap(),
                "--expected-revision",
                row["revision"].as_str().unwrap(),
            ];
            args.extend_from_slice(options);
            row = run(&args);
        }
    }
}

#[test]
fn pending_completion_is_not_synced() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let done = ok(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            &hash(NOTE),
            "--day",
            "2026-07-21",
        ],
    );
    refused(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            &hash(NOTE),
            FIXED_DAY,
        ],
        "task conflict",
    );
    ok(
        root,
        &[
            "reopen",
            ARCHIVE,
            "--expected-revision",
            done["revision"].as_str().unwrap(),
            "--day",
            "2026-07-21",
        ],
    );
    assert_eq!(outbox(root).len(), 1);
    assert_eq!(outbox(root)[0]["status"], "ready");
    assert_eq!(get(root, ACTIVE), NOTE);
}

#[test]
fn canonical_status_and_collision_safe_moves() {
    let legacy = NOTE.replace("status: active", "status: open");
    let tmp = fixture(&legacy);
    let root = tmp.path();
    assert_eq!(ok(root, &["list"])[0]["status"], "active");
    assert_eq!(ok(root, &["show", ACTIVE])["revision"], hash(&legacy));
    refused(
        root,
        &[
            "update",
            ACTIVE,
            "--status",
            "open",
            "--expected-revision",
            &hash(&legacy),
        ],
        "invalid value",
    );
    let edited = ok(
        root,
        &[
            "update",
            ACTIVE,
            "--status",
            "active",
            "--expected-revision",
            &hash(&legacy),
        ],
    );
    assert_eq!(get(root, ACTIVE), NOTE);
    put(root, "tasks/backlog/task.md", "occupied");
    let moved = ok(
        root,
        &[
            "move",
            ACTIVE,
            "backlog",
            "--expected-revision",
            edited["revision"].as_str().unwrap(),
        ],
    );
    assert_eq!(moved["path"], "tasks/backlog/task-2.md");
    assert_eq!(get(root, "tasks/backlog/task.md"), "occupied");
    assert_eq!(get(root, "tasks/backlog/task-2.md"), NOTE);
    let created = ok(
        root,
        &[
            "create",
            "Quote: #1\nmaruCompletionRequired: true",
            "--status",
            "in-progress",
        ],
    );
    let raw = get(root, created["path"].as_str().unwrap());
    let doc = Document::parse(&raw).unwrap();
    assert!(doc.field("maruCompletionRequired").is_none());
    assert_eq!(doc.field("status").unwrap(), "in-progress");
}

#[test]
fn workspace_and_path_checks() {
    let invalid = tempfile::tempdir().unwrap();
    assert!(Workspace::open(invalid.path()).is_err());
    assert!(records(invalid.path()).is_empty());
    let tmp = fixture(NOTE);
    let ws = Workspace::open(tmp.path()).unwrap();
    assert!(ws.show("tasks/active/../active/task.md").is_err());
    assert!(ws.show("tasks/active/../../elsewhere.md").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(invalid.path(), tmp.path().join("tasks/archive")).unwrap();
        assert!(
            ws.change(ACTIVE, &hash(NOTE), Change::Complete, &clock(0))
                .is_err()
        );
        assert!(records(invalid.path()).is_empty());
        assert!(!tmp.path().join(OUTBOX).exists());
        assert_eq!(get(tmp.path(), ACTIVE), NOTE);
    }
}

fn assert_publication_failure(output: std::process::Output, stage: &str) {
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.starts_with("atask: "), "{error}");
    for expected in [
        stage,
        ACTIVE,
        ARCHIVE,
        "atask show",
        OUTBOX,
        // The cause follows on the same `atask: ` line (CLI Output Standard v1).
        "before retrying: ",
    ] {
        assert!(error.contains(expected), "missing {expected:?} in {error}");
    }
}

#[cfg(unix)]
#[test]
fn publication_errors_explain_partial_writes_and_lock_failures() {
    use std::os::unix::fs::PermissionsExt;

    for (dir, stage, status) in [
        (".maru", "workspace lock", None),
        ("tasks/active", "write task note", Some("prepared")),
        ("tasks", "create destination directory", Some("ready")),
        ("tasks/archive", "move task note", Some("ready")),
    ] {
        let tmp = fixture(NOTE);
        let root = tmp.path();
        let blocked = root.join(dir);
        fs::create_dir_all(&blocked).unwrap();
        let original = fs::metadata(&blocked).unwrap().permissions();
        let mode = if status.is_none() { 0o000 } else { 0o555 };
        fs::set_permissions(&blocked, fs::Permissions::from_mode(mode)).unwrap();
        // Privileged runners can bypass the permission bits.
        let denied = if status.is_none() {
            fs::File::open(&blocked).is_err()
        } else {
            tempfile::tempfile_in(&blocked).is_err()
        };
        let output = cli(
            root,
            &[
                "complete",
                ACTIVE,
                "--expected-revision",
                &hash(NOTE),
                FIXED_DAY,
            ],
        )
        .output();
        fs::set_permissions(&blocked, original).unwrap();
        if !denied {
            continue;
        }
        let output = output.unwrap();
        if let Some(status) = status {
            assert_publication_failure(output, stage);
            let entries = outbox(root);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["status"], status);
        } else {
            assert!(!output.status.success());
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(
                error.contains(stage) && error.contains("permissions"),
                "{error}"
            );
            assert!(!root.join(OUTBOX).exists());
        }
        if status == Some("ready") {
            assert!(get(root, ACTIVE).contains("status: done"));
        } else {
            assert_eq!(get(root, ACTIVE), NOTE);
        }
        assert!(!root.join(ARCHIVE).exists());
        assert!(!root.join(EVENTS).exists());
    }
}

#[test]
fn prepare_failure_precedes_note_and_event_failure_follows_ready() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let ws = Workspace::open(root).unwrap();
    put(root, OUTBOX, "blocked");
    let output = cli(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            &hash(NOTE),
            FIXED_DAY,
        ],
    )
    .output()
    .unwrap();
    assert_publication_failure(output, "prepare outbox");
    assert_eq!(get(root, ACTIVE), NOTE);
    assert!(!root.join(ARCHIVE).exists());
    assert!(!root.join(EVENTS).exists());
    fs::remove_file(root.join(OUTBOX)).unwrap();
    put(root, ".maru/today/events", "blocked");
    let task = ws
        .change(ACTIVE, &hash(NOTE), Change::Complete, &clock(0))
        .unwrap();
    assert_eq!(task.path, ARCHIVE);
    assert_eq!(get(root, ARCHIVE), DONE);
    assert_eq!(outbox(root)[0]["status"], "ready");
    assert_eq!(
        get(root, TODAY),
        include_str!("fixtures/completed.json").trim_end()
    );
}

fn warning_fixture() -> TempDir {
    let tmp = fixture(NOTE);
    put(
        tmp.path(),
        "workspace.config.yaml",
        "task_management:\n  gws_binary: fake-gws\n",
    );
    put(
        tmp.path(),
        "atask-fixture.json",
        r#"{"schema":"atask.fake.v1","calls":[]}"#,
    );
    tmp
}

fn saved_warning(root: &Path, op: &str, from: &str, to: &str, status: &str) -> String {
    let result = cli(
        root,
        &[
            op,
            from,
            "--expected-revision",
            &hash(&get(root, from)),
            "--day",
            "2026-07-21",
        ],
    )
    .output()
    .unwrap();
    let warning = String::from_utf8(result.stderr).unwrap();
    assert!(result.status.success(), "{warning}");
    let saved: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(saved["path"], to);
    assert_eq!(saved["status"], status);
    assert_eq!(saved["revision"], hash(&get(root, to)));
    assert_eq!(ok(root, &["show", to]), saved);
    assert!(!root.join(from).exists());

    let records = outbox(root);
    let mut matching = records.iter().filter(|r| r["op"] == op);
    assert_eq!(matching.next().unwrap()["status"], "ready");
    assert!(matching.next().is_none());
    let drain = &["google", "drain"];
    assert_eq!(ok(root, drain)["synced"].as_array().unwrap().len(), 1);
    assert!(ok(root, drain)["synced"].as_array().unwrap().is_empty());
    let provider: Value = serde_json::from_str(&get(root, "atask-fixture.json")).unwrap();
    assert_eq!(
        provider["calls"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|call| call["op"] == op)
            .count(),
        1
    );

    for private in ["Ship", "Body", "task-1", "g-1", "list-1", from, to] {
        assert!(!warning.contains(private), "{warning}");
    }
    assert!(
        warning.contains("task saved")
            && warning.contains("atask show")
            && warning.contains("returned path"),
        "{warning}"
    );
    warning
}

#[test]
fn saved_transition_warns_when_event_log_is_unavailable() {
    let tmp = warning_fixture();
    let root = tmp.path();
    put(root, ".maru/today/events", "blocked");
    let warning = saved_warning(root, "complete", ACTIVE, ARCHIVE, "done");
    assert!(
        warning.contains("event unavailable: ") && warning.contains("write access"),
        "{warning}"
    );
    assert_eq!(get(root, ".maru/today/events"), "blocked");
    let today: Value = serde_json::from_str(&get(root, TODAY)).unwrap();
    assert_eq!(today["yesterday"][0]["status"], "done");
}

// The folder can be written but not opened, so only its sync fails.
#[cfg(unix)]
#[test]
fn saved_transition_does_not_call_a_saved_snapshot_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = warning_fixture();
    let today = tmp.path().join(".maru/today");
    let mode = |mode| fs::set_permissions(&today, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o300);
    if fs::read_dir(&today).is_ok() {
        return; // root opens every folder
    }
    let warning = saved_warning(tmp.path(), "complete", ACTIVE, ARCHIVE, "done");
    mode(0o700);
    assert!(warning.contains("Today snapshot saved"), "{warning}");
    assert!(!warning.contains("unchanged"), "{warning}");
    for part in ["Permission denied", "permissions of .maru/today"] {
        assert!(warning.contains(part), "{warning}");
    }
    let today: Value = serde_json::from_str(&get(tmp.path(), TODAY)).unwrap();
    assert_eq!(today["yesterday"][0]["status"], "done");
}

// Only the sync of its folder fails, so the note is there.
#[cfg(unix)]
#[test]
fn a_written_note_is_not_called_missing_or_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = warning_fixture();
    let bucket = tmp.path().join("tasks/active");
    let mode = |mode| fs::set_permissions(&bucket, fs::Permissions::from_mode(mode)).unwrap();
    let before = fs::read_dir(&bucket).unwrap().count();
    mode(0o300);
    if fs::read_dir(&bucket).is_ok() {
        return; // root opens every folder
    }
    let output = cli(tmp.path(), &["create", "New"]).output().unwrap();
    mode(0o700);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("was created"), "{error}");
    assert!(!error.contains("cannot create"), "{error}");
    assert_eq!(fs::read_dir(&bucket).unwrap().count(), before + 1);

    let revision = hash(&get(tmp.path(), ACTIVE));
    let args = [
        "update",
        ACTIVE,
        "--expected-revision",
        &revision,
        "--title",
        "Changed",
    ];
    mode(0o300);
    let output = cli(tmp.path(), &args).output().unwrap();
    mode(0o700);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("already has the change"), "{error}");
    assert!(!error.contains("cannot write"), "{error}");
    assert!(get(tmp.path(), ACTIVE).contains("title: Changed"));
}

#[test]
fn saved_transition_warns_when_today_snapshot_is_stale() {
    let tmp = warning_fixture();
    let root = tmp.path();
    ok(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            &hash(NOTE),
            "--day",
            "2026-07-21",
        ],
    );
    ok(root, &["google", "drain"]);
    let stale = get(root, TODAY).replace("2026-07-21", "2026-07-20");
    put(root, TODAY, &stale);
    let warning = saved_warning(root, "reopen", ARCHIVE, ACTIVE, "active");
    assert!(
        warning.contains("Today snapshot unchanged: wrong logical day")
            && warning.contains("refresh Today"),
        "{warning}"
    );
    assert_eq!(get(root, TODAY), stale);
    let event: Value = serde_json::from_str(get(root, EVENTS).lines().last().unwrap()).unwrap();
    assert_eq!(event["kind"], "task_reopened");
}

#[test]
fn ambiguous_policy_cannot_be_interpreted_as_absent() {
    for header in [
        "﻿---\nmaruCompletionRequired: true",
        "---\nmaruCompletionRequired: true\nmaruCompletionRequired: false",
        "---\n<<: {maruCompletionRequired: true}",
        "---\nmaruCompletionRequired: [",
    ] {
        let raw = format!("{header}\nstatus: active\ngoogleTaskId: g-1\n---\nBody");
        let tmp = fixture(&raw);
        let root = tmp.path();
        let before = records(root);
        assert!(
            Workspace::open(root)
                .unwrap()
                .change(ACTIVE, &hash(&raw), Change::Complete, &clock(0))
                .is_err()
        );
        assert_eq!(records(root), before);
    }
}

#[test]
fn local_transition_preserves_nested_paths_and_leaves_unrelated_day_alone() {
    let raw = "---\r\ntaskId: local\r\nstatus: open # retain\r\n---\r\n# Local\r\nbody";
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let nested = "tasks/active/sub/local.md";
    put(root, nested, raw);
    let ws = Workspace::open(root).unwrap();
    let done = ws
        .change(nested, &hash(raw), Change::Complete, &clock(0))
        .unwrap();
    assert_eq!(done.path, "tasks/archive/sub/local.md");
    assert!(!root.join(OUTBOX).exists());
    assert_eq!(
        get(root, TODAY),
        include_str!("fixtures/today.json").trim_end()
    );
    let reopened = ws
        .change(&done.path, &done.revision, Change::Reopen, &clock(1))
        .unwrap();
    assert_eq!(reopened.path, nested);
    assert_eq!(
        get(root, nested),
        raw.replace("status: open", "status: active")
    );
    assert!(!root.join(OUTBOX).exists());
}

#[test]
fn unknown_status_uses_bucket_defaults_and_can_be_repaired() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    for (bucket, expected) in [
        ("active", "active"),
        ("calendar", "active"),
        ("backlog", "backlog"),
        ("archive", "done"),
    ] {
        for (i, value) in ["waiting", "null", "3", "", "false"].iter().enumerate() {
            let path = format!("tasks/{bucket}/legacy-{i}.md");
            let raw = format!("---\nstatus: {value} # preserve\n---\n# Body");
            put(root, &path, &raw);
            let row = ok(root, &["show", &path]);
            assert_eq!(row["status"], expected);
            assert_eq!(get(root, &path), raw);
            if bucket == "active" {
                ok(
                    root,
                    &[
                        "update",
                        &path,
                        "--status",
                        "active",
                        "--expected-revision",
                        &hash(&raw),
                    ],
                );
                let patched = get(root, &path);
                let doc = Document::parse(&patched).unwrap();
                assert_eq!(doc.field("status").unwrap().as_str(), Some("active"));
                if value.is_empty() {
                    assert_eq!(patched, raw.replace("  # preserve", "  active # preserve"));
                }
                assert!(patched.ends_with("# preserve\n---\n# Body"));
            }
        }
    }
    assert_eq!(ok(root, &["list"]).as_array().unwrap().len(), 21);
    let raw = "---\nstatus:\n---\n";
    put(root, ACTIVE, raw);
    ok(
        root,
        &[
            "update",
            ACTIVE,
            "--status",
            "active",
            "--expected-revision",
            &hash(raw),
        ],
    );
    assert_eq!(get(root, ACTIVE), "---\nstatus: active\n---\n");
}

#[test]
fn malformed_yaml_is_reported_without_losing_valid_rows() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let path = "tasks/active/broken.md";
    let raw = "---\nstatus: [\n---\n# Body\n";
    put(root, path, raw);
    let before = records(root);
    let out = cli(root, &["list"]).output().unwrap();
    assert!(out.status.success());
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path"], ACTIVE);
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(
        warning.contains(path) && warning.contains("frontmatter"),
        "{warning}"
    );
    refused(
        root,
        &[
            "update",
            path,
            "--status",
            "active",
            "--expected-revision",
            &hash(raw),
        ],
        path,
    );
    assert_eq!(records(root), before);
}

#[test]
#[cfg(unix)]
fn list_keeps_rows_when_a_subdirectory_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = fixture(NOTE);
    let root = tmp.path();
    let blocked = root.join("tasks/active/blocked");
    fs::create_dir(&blocked).unwrap();
    let original = fs::metadata(&blocked).unwrap().permissions();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    // Privileged runners can still read mode-000 directories.
    let denied = fs::read_dir(&blocked).is_err();
    let result = cli(root, &["list"]).output();
    fs::set_permissions(&blocked, original).unwrap();
    let out = result.unwrap();
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path"], ACTIVE);
    if denied {
        let warning = String::from_utf8(out.stderr).unwrap();
        assert!(
            warning.contains("blocked") && warning.contains("permissions"),
            "{warning}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn list_skips_non_utf8_task_names_without_lossy_lookup() {
    use std::os::unix::ffi::OsStringExt;

    let tmp = fixture(NOTE);
    let root = tmp.path();
    let mut name = b"invalid-".to_vec();
    name.push(u8::MAX);
    name.extend_from_slice(b".md");
    let bad = std::ffi::OsString::from_vec(name);
    fs::write(root.join("tasks/active").join(bad), NOTE).unwrap();
    let out = cli(root, &["list"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path"], ACTIVE);
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(
        warning.contains("invalid-") && warning.contains("UTF-8"),
        "{warning}"
    );
}

#[test]
fn unchanged_calendar_status_keeps_the_path() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let path = "tasks/calendar/cal.md";
    put(root, path, NOTE);
    let updated = ok(
        root,
        &[
            "update",
            path,
            "--title",
            "Edited",
            "--status",
            "active",
            "--expected-revision",
            &hash(NOTE),
        ],
    );
    assert_eq!(updated["path"], path);
    assert_eq!(get(root, path), NOTE.replace("Ship", "Edited"));
    assert!(!root.join("tasks/active/cal.md").exists());
    let moved = ok(
        root,
        &[
            "update",
            path,
            "--status",
            "backlog",
            "--expected-revision",
            updated["revision"].as_str().unwrap(),
        ],
    );
    assert_eq!(moved["path"], "tasks/backlog/cal.md");
}

#[test]
fn existing_execution_claim_blocks_all_edits_without_writes() {
    let protected = NOTE.replace("title:", "maruCompletionRequired: true\ntitle:");
    for raw in [protected.as_str(), NOTE] {
        let tmp = fixture(raw);
        let root = tmp.path();
        put(root, ARCHIVE, DONE);
        put(
            root,
            ".maru/task-execution/task-1.json",
            r#"{"taskId":"task-1","taskPath":"tasks/active/task.md","lifecycle":"released"}"#,
        );
        let before = records(root);
        let rev = hash(raw);
        for args in [
            vec![
                "update",
                ACTIVE,
                "--status",
                "backlog",
                "--expected-revision",
                &rev,
            ],
            vec![
                "update",
                ACTIVE,
                "--title",
                "New",
                "--expected-revision",
                &rev,
            ],
            vec!["move", ACTIVE, "backlog", "--expected-revision", &rev],
            vec!["complete", ACTIVE, "--expected-revision", &rev, FIXED_DAY],
        ] {
            refused(root, &args, "execution claim");
        }
        refused(
            root,
            &[
                "reopen",
                ARCHIVE,
                "--expected-revision",
                &hash(DONE),
                FIXED_DAY,
            ],
            "execution claim",
        );
        assert_eq!(records(root), before);
    }
}

#[test]
fn cancellation_via_details_preserves_today() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let ws = Workspace::open(root).unwrap();
    let before = get(root, TODAY);
    let update = |path, rev: &str, status| {
        ws.change(
            path,
            rev,
            Change::Update {
                title: None,
                status: Some(status),
            },
            &clock(0),
        )
        .unwrap()
    };
    let cancelled = update(ACTIVE, &hash(NOTE), atask_core::Status::Cancelled);
    assert_eq!(cancelled.path, ARCHIVE);
    assert_eq!(
        get(root, ARCHIVE),
        NOTE.replace("status: active", "status: cancelled")
    );
    assert_eq!(get(root, TODAY), before);
    let active = update(ARCHIVE, &cancelled.revision, atask_core::Status::Active);
    assert_eq!(active.path, ACTIVE);
    assert_eq!(get(root, TODAY), before);
    assert!(!root.join(EVENTS).exists());
    assert!(!root.join(OUTBOX).exists());
}

#[test]
fn failures_identify_bad_values_and_recovery_steps() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let rev = hash(NOTE);
    refused(
        root,
        &["show", "tasks/active/missing.md"],
        "tasks/active/missing.md",
    );
    refused(
        root,
        &["move", ACTIVE, "wrong", "--expected-revision", &rev],
        "active, backlog, archive, calendar",
    );
    refused(
        root,
        &[
            "complete",
            ACTIVE,
            "--expected-revision",
            "stale",
            FIXED_DAY,
        ],
        "show",
    );
    refused(root, &["create", "  "], "non-empty");
    refused(
        root,
        &[
            "update",
            ACTIVE,
            "--status",
            "waiting",
            "--expected-revision",
            &rev,
        ],
        "active, in-progress, done, cancelled",
    );
    for id in ["42", "' task-1 '"] {
        let raw = NOTE.replace("task-1", id);
        put(root, ACTIVE, &raw);
        let output = cli(
            root,
            &[
                "complete",
                ACTIVE,
                "--expected-revision",
                &hash(&raw),
                FIXED_DAY,
            ],
        )
        .output()
        .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(
            error.contains("taskId") && !error.contains("maruCompletionRequired"),
            "{error}"
        );
        assert_eq!(get(root, ACTIVE), raw);
    }
}

// Issue #12: a list or map googleTaskId is a link nobody can read. The note
// still changes, nothing is queued, and the CLI says so. Missing, empty and
// valid IDs keep today's records and provider calls, and stay silent.
#[test]
fn unreadable_google_task_id_warns_and_other_ids_keep_outbox_behavior() {
    let cases = [
        ("valid", Some("googleTaskId: g-1"), 1, false),
        ("missing", None, 0, false),
        ("empty", Some("googleTaskId: \"\""), 0, false),
        ("list", Some("googleTaskId: [g-1, g-2]"), 0, true),
        ("map", Some("googleTaskId: {id: g-1}"), 0, true),
    ];
    for (case, line, queued, warns) in cases {
        let note = match line {
            Some(line) => NOTE.replace("googleTaskId: g-1", line),
            None => NOTE.replace("googleTaskId: g-1\n", ""),
        };
        let tmp = warning_fixture();
        let root = tmp.path();
        put(root, ACTIVE, &note);
        let run = |op: &str, from: &str, to: &str, status: &str| {
            let result = cli(
                root,
                &[
                    op,
                    from,
                    "--expected-revision",
                    &hash(&get(root, from)),
                    "--day",
                    "2026-07-21",
                ],
            )
            .output()
            .unwrap();
            let stderr = String::from_utf8(result.stderr).unwrap();
            assert!(result.status.success(), "{case} {op}: {stderr}");
            let saved: Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(saved["path"], to, "{case} {op}");
            assert_eq!(saved["status"], status, "{case} {op}");
            assert_eq!(saved["revision"], hash(&get(root, to)), "{case} {op}");
            if warns {
                assert!(
                    stderr.contains("googleTaskId")
                        && stderr.contains("Restore a single ID or remove the field"),
                    "{case} {op}: {stderr}"
                );
                for private in ["Ship", "Body", "task-1", "g-1", "g-2", "list-1", from, to] {
                    assert!(!stderr.contains(private), "{case} {op}: {stderr}");
                }
            } else {
                assert!(!stderr.contains("googleTaskId"), "{case} {op}: {stderr}");
            }
            let records = if root.join(OUTBOX).exists() {
                outbox(root)
            } else {
                vec![]
            };
            assert_eq!(
                records.iter().filter(|r| r["op"] == op).count(),
                queued,
                "{case} {op}"
            );
            ok(root, &["google", "drain"]);
            let provider: Value = serde_json::from_str(&get(root, "atask-fixture.json")).unwrap();
            assert_eq!(
                provider["calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|call| call["op"] == op)
                    .count(),
                queued,
                "{case} {op}"
            );
        };
        run("complete", ACTIVE, ARCHIVE, "done");
        run("reopen", ARCHIVE, ACTIVE, "active");
    }
}

// Issue #18: without --day, the logical day is the desktop's: the civil date
// of `now - dayStart` in the configured time zone.
fn settings_home(timezone: Option<&str>, day_start: Option<&str>) -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let mut today = serde_json::Map::new();
    if let Some(start) = day_start {
        today.insert("dayStart".into(), start.into());
    }
    let mut tasks = serde_json::Map::new();
    tasks.insert("today".into(), today.into());
    if let Some(tz) = timezone {
        tasks.insert("timezone".into(), tz.into());
    }
    put(
        tmp.path(),
        ".maru/settings.json",
        &serde_json::json!({ "tasks": tasks }).to_string(),
    );
    tmp
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn logical(root: &Path, home: &Path, now: &str) -> String {
    let ws = Workspace::open(root).unwrap();
    Clock::logical(&ws, Some(home), now.parse().unwrap())
        .unwrap()
        .day
        .to_string()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn default_day_matches_the_desktop_logical_day() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let seoul = settings_home(Some("Asia/Seoul"), Some("03:30"));
    for (now, day) in [
        // One minute before and exactly at the day start.
        ("2026-07-21T03:29:00+09:00", "2026-07-20"),
        ("2026-07-21T03:30:00+09:00", "2026-07-21"),
        // Late on July 21 UTC, Seoul crosses its logical day boundary.
        ("2026-07-21T15:30:00Z", "2026-07-21"),
        ("2026-07-21T18:29:00Z", "2026-07-21"),
        ("2026-07-21T18:30:00Z", "2026-07-22"),
        ("2026-07-21T23:00:00Z", "2026-07-22"),
        // Both sides of UTC midnight are the same Seoul logical day.
        ("2026-07-21T23:59:59Z", "2026-07-22"),
        ("2026-07-22T00:00:00Z", "2026-07-22"),
        ("2026-08-01T04:00:00Z", "2026-08-01"),
    ] {
        assert_eq!(logical(root, seoul.path(), now), day, "{now}");
    }

    // An empty `paths:` loads with default paths on the desktop, so the
    // override applies.
    put(
        root,
        "workspace.config.yaml",
        "version: 1\npaths:\ntask_management:\n  timezone: America/New_York\n",
    );
    assert_eq!(
        logical(root, seoul.path(), "2026-03-08T07:29:00Z"),
        "2026-03-07"
    );
    // A loadable workspace override wins over the user setting.
    put(
        root,
        "workspace.config.yaml",
        "version: 1\npaths:\n  tasks: tasks\ntask_management:\n  timezone: America/New_York\n",
    );
    for (now, day) in [
        // Spring forward on 2026-03-08: 02:00 EST jumps to 03:00 EDT.
        ("2026-03-08T07:29:00Z", "2026-03-07"),
        ("2026-03-08T07:30:00Z", "2026-03-08"),
        // At the same instant as in Seoul above, the month still differs.
        ("2026-08-01T04:00:00Z", "2026-07-31"),
    ] {
        assert_eq!(logical(root, seoul.path(), now), day, "{now}");
    }
    // Fall back on 2026-11-01: 01:30 happens twice and both are the new day.
    let early = settings_home(Some("Asia/Seoul"), Some("01:30"));
    for (now, day) in [
        ("2026-11-01T05:29:00Z", "2026-10-31"),
        ("2026-11-01T05:30:00Z", "2026-11-01"),
        ("2026-11-01T06:30:00Z", "2026-11-01"),
    ] {
        assert_eq!(logical(root, early.path(), now), day, "{now}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn day_settings_drive_both_transition_events() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let home = settings_home(Some("America/New_York"), Some("03:30"));
    put(
        root,
        ".maru/workspace-state.json",
        r#"{"tasks":{"defaultView":"list"}}"#,
    );
    // mso takes precedence over the unused outlook entry, as on the desktop.
    put(
        root,
        "workspace.config.yaml",
        "version: 1\npaths: {}\nio: {providers: {mso: {}, outlook: null}}\ntask_management: {timezone: Asia/Seoul}\n",
    );
    for (op, path) in [("complete", ACTIVE), ("reopen", ARCHIVE)] {
        let result = cli(
            root,
            &[op, path, "--expected-revision", &hash(&get(root, path))],
        )
        .env("HOME", home.path())
        .output()
        .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    let mut kinds = Vec::new();
    for entry in fs::read_dir(root.join(".maru/today/events")).unwrap() {
        let path = entry.unwrap().path();
        for line in fs::read_to_string(&path).unwrap().lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let ts = chrono::DateTime::parse_from_rfc3339(event["ts"].as_str().unwrap()).unwrap();
            // Seoul is UTC+09:00, with a logical day starting at 03:30.
            let day = ts.naive_utc() + chrono::Duration::minutes(330);
            assert_eq!(event["day"], day.date().to_string());
            assert_eq!(
                path.file_name().unwrap().to_str().unwrap(),
                day.format("%Y-%m.jsonl").to_string()
            );
            kinds.push(event["kind"].as_str().unwrap().to_owned());
        }
    }
    kinds.sort();
    assert_eq!(kinds, ["task_completed", "task_reopened"]);
}

// Exercise both CLI transitions against the same refusal. Check the files
// before retrying with an explicit day on that very workspace.
fn day_refusal(home: &Path, cause: &str, setup: impl Fn(&Path)) {
    for (op, source, dest, note, kind) in [
        ("complete", ACTIVE, ARCHIVE, NOTE, "task_completed"),
        ("reopen", ARCHIVE, ACTIVE, DONE, "task_reopened"),
    ] {
        let tmp = fixture(note);
        let root = tmp.path();
        if source != ACTIVE {
            fs::create_dir_all(root.join("tasks/archive")).unwrap();
            fs::rename(root.join(ACTIVE), root.join(source)).unwrap();
        }
        setup(root);
        let before = records(root);
        let command = || {
            let mut cmd = cli(root, &[op, source, "--expected-revision", &hash(note)]);
            cmd.env("HOME", home);
            cmd
        };
        let output = command().output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{op} accepted {cause}");
        assert!(
            error.contains(cause) && error.contains("--day"),
            "{op}: {error}"
        );
        assert_eq!(records(root), before);
        assert!(!root.join(".maru/atask.lock").exists());

        let output = command().args(["--day", "2026-07-21"]).output().unwrap();
        assert!(output.status.success(), "{op}: {output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["path"],
            dest
        );
        assert!(!root.join(source).exists());
        assert!(root.join(dest).is_file());
        let event: Value = serde_json::from_str(&get(root, EVENTS)).unwrap();
        assert_eq!(event["day"], "2026-07-21");
        assert_eq!(event["kind"], kind);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn day_settings_require_readable_regular_files_and_a_valid_home() {
    let missing = tempfile::tempdir().unwrap();
    day_refusal(missing.path(), "settings.json", |_| {});
    day_refusal(Path::new(""), "HOME", |_| {});
    day_refusal(Path::new("relative"), "HOME", |_| {});
    for (zone, start, cause) in [
        (None, Some("03:30"), "tasks.timezone"),
        (Some("Asia/Seoul"), None, "tasks.today.dayStart"),
        (Some("Mars/Olympus"), Some("03:30"), "time zone"),
    ] {
        let home = settings_home(zone, start);
        day_refusal(home.path(), cause, |_| {});
    }
    for start in ["3:30", "24:00", "+1:30", "03:+5"] {
        let home = settings_home(Some("Asia/Seoul"), Some(start));
        day_refusal(home.path(), "HH:MM", |_| {});
    }
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".maru/settings.json");
    fs::create_dir_all(&path).unwrap();
    day_refusal(home.path(), "regular file", |_| {});
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "{").unwrap();
    day_refusal(home.path(), "JSON", |_| {});

    // Keep the path below the Unix socket name limit even on macOS.
    let socket_home = tempfile::tempdir_in("/tmp").unwrap();
    fs::create_dir(socket_home.path().join(".maru")).unwrap();
    let _socket =
        std::os::unix::net::UnixDatagram::bind(socket_home.path().join(".maru/settings.json"))
            .unwrap();
    day_refusal(socket_home.path(), "regular file", |_| {});
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn day_settings_preserve_metadata_and_read_errors() {
    use std::os::unix::fs::PermissionsExt;

    // ENOTDIR is deterministic even for a privileged test process.
    let bad = tempfile::tempdir().unwrap();
    fs::write(bad.path().join(".maru"), "not a directory").unwrap();
    let error = fs::metadata(bad.path().join(".maru/settings.json")).unwrap_err();
    day_refusal(bad.path(), &error.to_string(), |_| {});

    let parent = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(parent.path()).unwrap();
    put(
        home.path(),
        ".maru/settings.json",
        r#"{"tasks":{"timezone":"Asia/Seoul","today":{"dayStart":"03:30"}}}"#,
    );
    let file = home.path().join(".maru/settings.json");
    for target in [
        parent.path().to_owned(),
        home.path().to_owned(),
        home.path().join(".maru"),
        file.clone(),
    ] {
        let original = fs::metadata(&target).unwrap().permissions();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged runners can still read through mode 000.
        if let Err(error) = fs::read(&file) {
            day_refusal(home.path(), &error.to_string(), |_| {});
        }
        if target != file {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o100)).unwrap();
            if let Err(error) = fs::read_dir(&target) {
                day_refusal(home.path(), &error.to_string(), |_| {});
            }
        }
        fs::set_permissions(&target, original).unwrap();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn day_settings_refuse_ambiguous_workspace_inputs() {
    let home = settings_home(Some("Asia/Seoul"), Some("03:30"));
    for raw in [
        r#"{"tasks":{"today":{"dayStart":"01:30"}}}"#,
        r#"{"tasks":{"timezone":"America/New_York"}}"#,
        r#"{"tasks":null}"#,
        r#"{"tasks":{"today":null}}"#,
        "{",
    ] {
        day_refusal(home.path(), "workspace-state.json", |root| {
            put(root, ".maru/workspace-state.json", raw);
        });
    }
    for (yaml, cause) in [
        (
            "task_management: {timezone: Asia/Seoul}",
            "workspace.config.yaml",
        ),
        ("version: -1\npaths: {}", "workspace.config.yaml"),
        ("version: 1\npaths: [", "workspace.config.yaml"),
        (
            "version: 1\npaths: {}\nskills: {nested: {[a, b]: 1}}\ntask_management: {timezone: America/New_York}",
            "desktop JSON",
        ),
        (
            "version: 1\npaths: {}\nio: {providers: {mso: null, outlook: {}}}\ntask_management: {timezone: America/New_York}",
            "io.providers.mso",
        ),
        (
            "version: 1\npaths: {}\nio: {providers: {outlook: false}}",
            "io.providers.outlook",
        ),
        (
            "version: 1\npaths: {}\ntask_management: {timezone: Nowhere/Else}",
            "time zone",
        ),
        (
            "version: 1\npaths: {}\ntasks: {tz: Nowhere/Else}",
            "tasks.tz",
        ),
    ] {
        day_refusal(home.path(), cause, |root| {
            put(root, "workspace.config.yaml", yaml)
        });
    }
    for name in ["workspace.config.yaml", ".maru/workspace-state.json"] {
        day_refusal(home.path(), name, |root| {
            fs::create_dir(root.join(name)).unwrap()
        });
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn day_settings_require_explicit_day_on_other_platforms() {
    let home = settings_home(Some("Asia/Seoul"), Some("03:30"));
    day_refusal(home.path(), "macOS and Linux", |_| {});
}

// Only Today transitions read the desktop settings. Title and bucket edits
// work in a home without them.
#[test]
fn update_and_move_need_no_day_settings() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let empty = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = cli(root, args)
            .env("HOME", empty.path())
            .env("USERPROFILE", empty.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let row = run(&[
        "update",
        ACTIVE,
        "--expected-revision",
        &hash(NOTE),
        "--title",
        "Edited",
    ]);
    let row = run(&[
        "move",
        row["path"].as_str().unwrap(),
        "--expected-revision",
        row["revision"].as_str().unwrap(),
        "backlog",
    ]);
    assert_eq!(row["path"], "tasks/backlog/task.md");
}

// CLI Output Standard v1 (see docs/cli-output.md): JSON results on stdout,
// one `atask: <what>: <why>` line on stderr for a failure with exit 1, usage
// errors exit 2, help on stdout within 80 columns.
#[test]
fn output_follows_the_cli_output_standard() {
    let tmp = fixture(NOTE);
    let root = tmp.path();

    for args in [&["list"][..], &["show", ACTIVE][..]] {
        let out = cli(root, args).output().unwrap();
        assert!(out.status.success());
        assert!(!out.stdout.contains(&0x1b), "{args:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap();
    }

    for args in [
        &["show", "tasks/active/missing.md"][..],
        &["complete", ACTIVE, "--expected-revision", "stale"][..],
    ] {
        let out = cli(root, args).output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(stderr.starts_with("atask: "), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(
            !stderr.contains("Caused by") && !stderr.contains("Error:"),
            "{stderr}"
        );
    }

    for args in [&["bogus"][..], &["show"][..], &["complete", ACTIVE][..]] {
        let out = cli(root, args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }

    let help = |args: &[&str]| {
        let out = cli(root, &[args, &["--help"]].concat()).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let overview = help(&[]);
    for command in [
        "manifest", "calendar", "google", "list", "show", "create", "update", "move", "complete",
        "reopen",
    ] {
        let line = overview
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{command} ")))
            .unwrap_or_else(|| panic!("{command} missing: {overview}"));
        assert!(line.split_whitespace().count() > 1, "no summary: {line}");
    }
    for args in [
        &[][..],
        &["calendar"][..],
        &["calendar", "sync"][..],
        &["calendar", "bridge"][..],
        &["google"][..],
        &["google", "drain"][..],
        &["google", "retry"][..],
        &["google", "confirm"][..],
        &["google", "end"][..],
        &["list"][..],
        &["show"][..],
        &["create"][..],
        &["update"][..],
        &["complete"][..],
        &["reopen"][..],
        &["manifest"][..],
    ] {
        for line in help(args).lines() {
            assert!(line.chars().count() <= 80, "{args:?}: {line}");
        }
    }
}

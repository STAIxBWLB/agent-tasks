use atask_core::{Workspace, revision};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::Duration,
};
use tempfile::TempDir;

#[path = "mcp/calendar.rs"]
mod calendar;

const ACTIVE: &str = "tasks/active/task.md";
const ARCHIVE: &str = "tasks/archive/task.md";
const NOTE: &str = include_str!("fixtures/active.md");
const DAY: &str = "2026-07-21";

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atask"));
    cmd.current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .arg("--workspace")
        .arg(root);
    cmd
}

struct Server {
    child: Child,
    replies: Receiver<String>,
    id: u64,
}

impl Server {
    fn new(root: &Path) -> Self {
        let mut child = command(root)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            replies,
            id: 0,
        };
        let init = server.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name":"atask-test","version":"1"}
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
        server.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        server
    }

    fn send(&mut self, message: Value) {
        let input = self.child.stdin.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let line = self.replies.recv_timeout(Duration::from_secs(10)).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], self.id, "{response}");
        response
    }

    fn tool_text(&mut self, name: &str, args: Value, error: bool) -> String {
        let reply = self.request("tools/call", json!({"name":name,"arguments":args}));
        let result = &reply["result"];
        assert_eq!(result["isError"], error, "{name}: {reply}");
        let content = &result["content"][0];
        assert_eq!(content["type"], "text");
        content["text"].as_str().unwrap().to_owned()
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        serde_json::from_str(&self.tool_text(name, args, false)).unwrap()
    }

    fn refused(&mut self, name: &str, args: Value) -> String {
        self.tool_text(name, args, true)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        if std::thread::panicking() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn fixture(note: &str) -> TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("tasks/active")).unwrap();
    fs::create_dir(root.path().join(".maru")).unwrap();
    fs::write(root.path().join(ACTIVE), note).unwrap();
    root
}

fn cli(root: &Path, args: &[&str]) -> Value {
    let output = command(root).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn task_tools_match_cli_and_persist_the_reported_revisions() {
    let (workspace, reference) = (fixture(NOTE), fixture(NOTE));
    let root = workspace.path();
    let log = root.join(".maru/tasks-log.md");
    let original = include_bytes!("fixtures/tasks-log.md");
    fs::write(&log, original).unwrap();
    let mut server = Server::new(root);
    assert_eq!(server.call("atask_list", json!({})), cli(root, &["list"]));
    let mut row = server.call("atask_show", json!({"path":ACTIVE}));
    let mut expected = cli(reference.path(), &["show", ACTIVE]);
    assert_eq!(row, expected);

    for (op, flags, mut args) in [
        (
            "update",
            &["--title", "Reviewed", "--status", "in-progress"][..],
            json!({"title":"Reviewed","status":"in-progress"}),
        ),
        ("move", &["backlog"][..], json!({"bucket":"backlog"})),
        ("complete", &["--day", DAY][..], json!({})),
        ("reopen", &["--day", DAY][..], json!({})),
    ] {
        let tool = format!("atask_{op}");
        args["path"] = row["path"].clone();
        args["expectedRevision"] = row["revision"].clone();
        if matches!(op, "complete" | "reopen") {
            // No desktop settings in this temporary home. The explicit day bypasses them.
            let error = server.refused(&tool, args.clone());
            assert!(error.contains("--day"), "{error}");
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert!(error.contains("settings.json"), "{error}");
            assert_eq!(row, cli(root, &["show", row["path"].as_str().unwrap()]));
            args["day"] = json!(DAY);
        }
        let mut argv = vec![
            op,
            expected["path"].as_str().unwrap(),
            "--expected-revision",
            expected["revision"].as_str().unwrap(),
        ];
        argv.extend_from_slice(flags);
        expected = cli(reference.path(), &argv);
        row = server.call(&tool, args);
        assert_eq!(row, cli(root, &["show", row["path"].as_str().unwrap()]));
        // completedAt differs between processes. Each reopen uses its own saved revision.
        let mut comparable = row.clone();
        if op == "complete" {
            comparable["revision"] = expected["revision"].clone();
        }
        assert_eq!(comparable, expected, "{op}");
    }
    let events = fs::read_to_string(root.join(".maru/today/events/2026-07.jsonl")).unwrap();
    let kinds: Vec<_> = events
        .lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            assert_eq!(event["day"], DAY);
            event["kind"].clone()
        })
        .collect();
    assert_eq!(kinds, [json!("task_completed"), json!("task_reopened")]);
    let mut queued = fs::read_dir(root.join(".maru/today/outbox")).unwrap();
    let file = queued.next().unwrap().unwrap().path();
    assert!(queued.next().is_none());
    let record: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(record["op"], "complete");
    assert_eq!(record["status"], "ready");

    // Compare each create against its own file because task IDs are generated.
    let created = server.call("atask_create", json!({"title":"New work"}));
    let other = cli(reference.path(), &["create", "New work"]);
    assert_eq!(created["status"], other["status"]);
    assert_eq!(created["title"], other["title"]);
    assert_eq!(
        created,
        cli(root, &["show", created["path"].as_str().unwrap()])
    );
    assert_eq!(server.call("atask_list", json!({})), cli(root, &["list"]));
    assert_eq!(fs::read(log).unwrap(), original);
}

#[test]
fn task_tools_refuse_unsafe_stale_protected_and_claimed_edits() {
    let protected = NOTE.replace("title:", "maruCompletionRequired: true\ntitle:");
    let workspace = fixture(&protected);
    let root = workspace.path();
    let mut server = Server::new(root);
    let rev = revision(protected.as_bytes());
    for (tool, args, cause) in [
        (
            "atask_show",
            json!({"path":"tasks/active/../active/task.md"}),
            "invalid task path",
        ),
        (
            "atask_create",
            json!({"title":"Forbidden","status":"done"}),
            "cannot create",
        ),
        (
            "atask_update",
            json!({"path":ACTIVE,"expectedRevision":revision(NOTE.as_bytes()),"title":"Stale"}),
            "task conflict",
        ),
        (
            "atask_update",
            json!({"path":ACTIVE,"expectedRevision":rev,"status":"done"}),
            "use complete",
        ),
        (
            "atask_move",
            json!({"path":ACTIVE,"expectedRevision":rev,"bucket":"archive"}),
            "Maru desktop",
        ),
        (
            "atask_complete",
            json!({"path":ACTIVE,"expectedRevision":rev,"day":DAY}),
            "Maru desktop",
        ),
    ] {
        let message = server.refused(tool, args);
        assert!(message.contains(cause), "{tool}: {message}");
    }
    fs::create_dir(root.join(".maru/task-execution")).unwrap();
    fs::write(
        root.join(".maru/task-execution/task-1.json"),
        r#"{"taskId":"task-1","lifecycle":"released"}"#,
    )
    .unwrap();
    let message = server.refused(
        "atask_update",
        json!({"path":ACTIVE,"expectedRevision":rev,"title":"Claimed"}),
    );
    assert!(message.contains("execution claim"), "{message}");
    assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), protected);
    assert!(!root.join(ARCHIVE).exists());
    assert_eq!(cli(root, &["list"]).as_array().unwrap().len(), 1);
    assert!(!root.join(".maru/today").exists());
}

#[test]
fn stdio_edit_waits_on_the_cli_lock_and_rechecks_the_revision() {
    let workspace = fixture(NOTE);
    let root = workspace.path();
    let mut server = Server::new(root);
    let lock = Workspace::open(root).unwrap().lock().unwrap();
    server.send(json!({
        "jsonrpc":"2.0","id":"waiting","method":"tools/call",
        "params":{"name":"atask_update","arguments":{
            "path":ACTIVE,"expectedRevision":revision(NOTE.as_bytes()),"title":"Lost"
        }}
    }));
    assert_eq!(
        server.replies.recv_timeout(Duration::from_millis(150)),
        Err(RecvTimeoutError::Timeout)
    );
    assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), NOTE);
    let winning = format!("{NOTE}\nCompeting edit\n");
    fs::write(root.join(ACTIVE), &winning).unwrap();
    drop(lock);
    let line = server
        .replies
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], "waiting");
    assert_eq!(reply["result"]["isError"], true);
    let error = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(error.contains("task conflict: revision changed"), "{error}");
    assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), winning);
}

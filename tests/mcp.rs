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
        let mut server = Self::bare(root);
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

    /// A session that has sent nothing, not even initialize.
    fn bare(root: &Path) -> Self {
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
        Self {
            child,
            replies,
            id: 0,
        }
    }

    fn reply(&mut self) -> Value {
        let line = self.replies.recv_timeout(Duration::from_secs(10)).unwrap();
        serde_json::from_str(&line).unwrap()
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
fn discovery_and_manifest_agree_without_task_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let mut server = Server::new(tmp.path());
    let manifest = cli(tmp.path(), &["manifest", "--json"]);
    assert_eq!(server.call("atask_manifest", json!({})), manifest);
    let list = server.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 13);
    // Approving, confirming and ending a record are for a person at a terminal
    // (issue #52), so no agent gets a tool for them.
    let google = tools.iter().filter_map(|t| t["name"].as_str());
    let google: Vec<_> = google.filter(|n| n.contains("google")).collect();
    assert_eq!(
        google,
        [
            "atask_google_status",
            "atask_google_retry",
            "atask_google_drain"
        ]
    );
    let advertised: Vec<_> = tools
        .iter()
        .map(|tool| {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            assert!(schema["properties"].is_object());
            assert!(schema["properties"].get("workspace").is_none());
            if matches!(
                tool["name"].as_str().unwrap(),
                "atask_update" | "atask_move" | "atask_complete" | "atask_reopen"
            ) {
                assert!(
                    schema["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("expectedRevision"))
                );
            }
            json!({"name":tool["name"],"readOnly":tool["annotations"]["readOnlyHint"]})
        })
        .collect();
    assert_eq!(manifest["mcp"]["tools"], json!(advertised));
    assert!(tmp.path().read_dir().unwrap().next().is_none());
}

#[test]
fn malformed_calls_and_notifications_never_write_or_break_the_stream() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let mut server = Server::new(root);
    let create = json!({"name":"atask_create","arguments":{"title":"Unwanted"}});
    server.send(json!({"jsonrpc":"2.0","method":"tools/call","params":create}));
    assert_eq!(server.request("ping", json!({}))["result"], json!({}));
    assert_eq!(
        server.request("unknown", json!({}))["error"]["code"],
        -32601
    );
    for params in [
        json!({"name":"atask_update","arguments":{"path":ACTIVE,"title":"No revision"}}),
        json!({"name":"atask_move","arguments":{"path":ACTIVE,"bucket":"archive"}}),
        json!({"name":"atask_complete","arguments":{"path":ACTIVE,"day":DAY}}),
        json!({"name":"atask_reopen","arguments":{"path":ARCHIVE,"day":DAY}}),
        json!({"name":"atask_create","arguments":{"title":"Wrong root","workspace":".."}}),
        json!({"name":"atask_create","workspace":"..","arguments":{"title":"Wrong root"}}),
        json!({"name":"atask_create","arguments":{"title":"Bad status","status":null}}),
        json!({"name":"atask_calendar_sync","arguments":{"mode":"publish"}}),
        json!({"name":"atask_calendar_sync","arguments":{}}),
        json!({"name":"atask_list","arguments":[]}),
        json!({"name":"atask_delete"}),
    ] {
        let response = server.request("tools/call", params);
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    let write = json!({"jsonrpc":"2.0","id":"ignored","method":"tools/call","params":create});
    let input = server.child.stdin.as_mut().unwrap();
    writeln!(input, "{{").unwrap();
    writeln!(input, "{}{write}", " ".repeat(1024 * 1024 + 1)).unwrap();
    input.flush().unwrap();
    for code in [-32700, -32600] {
        let line = server
            .replies
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert!(reply["id"].is_null());
    }
    assert_eq!(
        server
            .call("atask_list", json!({}))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), NOTE);
    assert!(root.join(".maru").read_dir().unwrap().next().is_none());
}

// D1 (#35): string and integer ids are answered under their own id. Null,
// boolean and non-integer numeric ids are refused with -32600 and a null id,
// and run nothing.
#[test]
fn request_ids_are_answered_as_sent_or_refused_with_a_null_id() {
    let tmp = fixture(NOTE);
    let root = tmp.path();
    let mut server = Server::new(root);
    let create = json!({"name":"atask_create","arguments":{"title":"Unwanted"}});
    for id in [json!(null), json!(1.5), json!(true)] {
        server.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":create}));
        let reply = server.reply();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(reply["id"].is_null(), "{reply}");
    }
    // 1.0 is a JSON number written as a fraction; it is not read as an
    // integer, so it is refused too. Send it as raw text to keep the form.
    let input = server.child.stdin.as_mut().unwrap();
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","id":1.0,"method":"tools/call","params":{create}}}"#
    )
    .unwrap();
    input.flush().unwrap();
    let reply = server.reply();
    assert_eq!(reply["error"]["code"], -32600, "{reply}");
    assert!(reply["id"].is_null(), "{reply}");
    for id in [json!(7), json!("seven")] {
        server.send(json!({"jsonrpc":"2.0","id":id,"method":"ping"}));
        let reply = server.reply();
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["result"], json!({}), "{reply}");
    }
    assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), NOTE);
    assert!(root.join(".maru").read_dir().unwrap().next().is_none());
    assert_eq!(cli(root, &["list"]).as_array().unwrap().len(), 1);
}

// D2 (#35): the server keeps no session state. tools/list and tools/call are
// answered before initialize exactly as after it, with the same guards.
#[test]
fn tools_answer_the_same_with_or_without_initialize() {
    let mut lists = vec![];
    let mut stale = vec![];
    for initialize in [false, true] {
        let tmp = fixture(NOTE);
        let root = tmp.path();
        let mut server = if initialize {
            Server::new(root)
        } else {
            Server::bare(root)
        };
        lists.push(server.request("tools/list", json!({}))["result"].clone());
        let before = cli(root, &["list"]).as_array().unwrap().len();
        let created = server.call("atask_create", json!({"title":"Written once"}));
        let path = created["path"].as_str().unwrap().to_owned();
        assert_eq!(cli(root, &["list"]).as_array().unwrap().len(), before + 1);
        assert!(root.join(&path).is_file(), "{created}");
        let note = fs::read_to_string(root.join(ACTIVE)).unwrap();
        stale.push(server.refused(
            "atask_update",
            json!({"path":ACTIVE,"expectedRevision":"stale","title":"Lost"}),
        ));
        assert_eq!(fs::read_to_string(root.join(ACTIVE)).unwrap(), note);
    }
    assert_eq!(lists[0], lists[1]);
    assert_eq!(stale[0], stale[1]);
}

#[cfg(unix)]
#[test]
fn launch_link_is_pinned_and_note_links_are_refused() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let selected = fixture(NOTE);
    let other = fixture(&NOTE.replace("Ship", "Other"));
    let link = tmp.path().join("workspace");
    symlink(selected.path(), &link).unwrap();
    let mut server = Server::new(&link);
    fs::remove_file(&link).unwrap();
    symlink(other.path(), &link).unwrap();
    let row = server.call("atask_show", json!({"path":ACTIVE}));
    assert_eq!(row, cli(selected.path(), &["show", ACTIVE]));
    let alias = "tasks/active/link.md";
    symlink(other.path().join(ACTIVE), selected.path().join(alias)).unwrap();
    let refusal = server.refused("atask_show", json!({"path":alias}));
    assert!(refusal.contains("unsafe workspace path"), "{refusal}");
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

// Reopening looks for the synced completion, so it reads every record. A list or
// calendar that is no text must not pass for a missing one there either.
#[test]
fn reopening_refuses_an_outbox_record_with_a_list_that_is_no_text() {
    const OUTBOX: &str = ".maru/today/outbox";
    let state = |root: &Path| {
        let mut rows: Vec<_> = fs::read_dir(root.join(OUTBOX))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows.sort_by_key(|e| e.path());
        let rows: Vec<_> = rows
            .iter()
            .map(|e| (e.path(), fs::read(e.path()).unwrap()))
            .collect();
        let events = fs::read(root.join(".maru/today/events/2026-07.jsonl")).unwrap();
        (fs::read(root.join(ARCHIVE)).ok(), rows, events)
    };
    // The bad value is in the completion itself, beside it or in both.
    for (own, other) in [(true, false), (false, true), (true, true)] {
        for key in ["googleTaskListId", "calendarId"] {
            for wrong in [json!(5), json!(["@default"]), json!({"id":"L"})] {
                let tmp = fixture(NOTE);
                let root = tmp.path();
                let done = cli(
                    root,
                    &[
                        "complete",
                        ACTIVE,
                        "--day",
                        DAY,
                        "--expected-revision",
                        &revision(NOTE.as_bytes()),
                    ],
                );
                let hash = done["revision"].as_str().unwrap();
                let file = fs::read_dir(root.join(OUTBOX))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                record["status"] = json!("synced");
                let good = record.clone();
                let mut bad = record;
                bad[key] = wrong.clone();
                let write = |path: &Path, row: &Value| fs::write(path, row.to_string()).unwrap();
                write(&file, if own { &bad } else { &good });
                let beside = root.join(OUTBOX).join("beside.json");
                if other {
                    let mut row = bad.clone();
                    row["id"] = json!("beside");
                    row["op"] = json!("upsert");
                    row["status"] = json!("ready");
                    write(&beside, &row);
                }
                let before = state(root);
                let args = ["reopen", ARCHIVE, "--day", DAY, "--expected-revision", hash];
                let output = command(root).args(args).output().unwrap();
                assert!(!output.status.success(), "{output:?}");
                let said = String::from_utf8(output.stderr).unwrap();
                let mut server = Server::new(root);
                let edit = json!({"path":ARCHIVE,"day":DAY,"expectedRevision":hash});
                let tool = server.refused("atask_reopen", edit.clone());
                for said in [said, tool] {
                    let why = format!("invalid {key} in outbox record ");
                    assert!(said.contains(&why), "{said}");
                    assert!(said.contains("neither text nor null"), "{said}");
                }
                assert_eq!(state(root), before);
                // None at all is no damage.
                let mut none = good.clone();
                none[key] = Value::Null;
                write(&file, &none);
                if other {
                    let mut row = none.clone();
                    row["id"] = json!("beside");
                    row["op"] = json!("upsert");
                    row.as_object_mut().unwrap().remove(key);
                    write(&beside, &row);
                }
                let active = server.call("atask_reopen", edit);
                assert_eq!(active["path"], ACTIVE);
                let rows = fs::read_dir(root.join(OUTBOX)).unwrap().count();
                assert_eq!(rows, 2 + usize::from(other));
            }
        }
    }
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

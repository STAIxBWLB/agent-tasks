//! One registry drives discovery, the Suite manifest and input validation.
use anyhow::{Context, Result, bail, ensure};
use atask_core::{Change, Clock, Status, Workspace};
use serde_json::{Value, json};
use std::path::Path;

struct Tool {
    name: &'static str,
    description: &'static str,
    read_only: bool,
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "atask_list",
        description: "List task rows and their current revisions.",
        read_only: true,
        required: &[],
        optional: &[],
    },
    Tool {
        name: "atask_show",
        description: "Read one workspace-relative task path and revision.",
        read_only: true,
        required: &["path"],
        optional: &[],
    },
    Tool {
        name: "atask_create",
        description: "Create an active, in-progress or backlog task. Defaults to active.",
        read_only: false,
        required: &["title"],
        optional: &["status"],
    },
    Tool {
        name: "atask_update",
        description: "Edit a title or status. Use complete or reopen for Today transitions.",
        read_only: false,
        required: &["path", "expectedRevision"],
        optional: &["title", "status"],
    },
    Tool {
        name: "atask_move",
        description: "Move a note to a bucket without changing its contents.",
        read_only: false,
        required: &["path", "expectedRevision", "bucket"],
        optional: &[],
    },
    Tool {
        name: "atask_complete",
        description: "Complete and archive a task, recording its Today transition.",
        read_only: false,
        required: &["path", "expectedRevision"],
        optional: &["day"],
    },
    Tool {
        name: "atask_reopen",
        description: "Reopen a completed task and record its Today transition.",
        read_only: false,
        required: &["path", "expectedRevision"],
        optional: &["day"],
    },
    Tool {
        name: "atask_calendar_sync",
        description: "Preview with dry-run or enqueue locally with simulate. Neither sends events. With provider: gws only the preview is available here: a person publishes a reviewed plan with the CLI.",
        read_only: false,
        required: &["mode"],
        optional: &["destination", "plan"],
    },
    Tool {
        name: "atask_calendar_bridge",
        description: "Preview calendar bridge operations from fixture pages (dry-run only).",
        read_only: true,
        required: &[],
        optional: &["destination"],
    },
    Tool {
        name: "atask_google_status",
        description: "List local outbox records, states, errors and holds of desktop web actions.",
        read_only: true,
        required: &[],
        optional: &[],
    },
    Tool {
        name: "atask_google_retry",
        description: "Release one eligible outbox record for the next drain.",
        read_only: false,
        required: &["id"],
        optional: &[],
    },
    Tool {
        name: "atask_google_drain",
        description: "Settle and replay due records in the offline fixture only.",
        read_only: false,
        required: &[],
        optional: &[],
    },
    Tool {
        name: "atask_manifest",
        description: "Read the tool manifest without opening a workspace.",
        read_only: true,
        required: &[],
        optional: &[],
    },
];

pub fn manifest() -> Value {
    let tools: Vec<_> = TOOLS
        .iter()
        .map(|t| json!({"name":t.name,"readOnly":t.read_only}))
        .collect();
    json!({
        "name": "atask", "version": env!("CARGO_PKG_VERSION"),
        "mcp": {"server":"atask","shared":false,"tools":tools}
    })
}

fn property(key: &str) -> Value {
    match key {
        "expectedRevision" => {
            json!({"type":"string","description":"Use the revision from the latest list or show."})
        }
        "path" => {
            json!({"type":"string","description":"Workspace-relative task path with forward slashes."})
        }
        "day" => {
            json!({"type":"string","description":"Explicit Today logical day (YYYY-MM-DD). Otherwise use desktop settings."})
        }
        "plan" => {
            json!({"type":"string","description":"Only with simulate, which provider gws refuses: the fingerprint of the reviewed dry-run plan."})
        }
        "mode" => json!({"type":"string","enum":["dry-run","simulate"]}),
        "bucket" => json!({"type":"string","enum":["active","backlog","archive","calendar"]}),
        "status" => {
            json!({"type":"string","enum":["active","in-progress","backlog","done","cancelled"]})
        }
        _ => json!({"type":"string"}),
    }
}

pub(super) fn list() -> Value {
    let tools: Vec<_> = TOOLS
        .iter()
        .map(|tool| {
            let properties: Value = tool
                .required
                .iter()
                .chain(tool.optional)
                .map(|key| (key.to_string(), property(key)))
                .collect();
            json!({
                "name": tool.name, "description": tool.description,
                "inputSchema": {
                    "type":"object", "properties":properties, "required":tool.required,
                    "additionalProperties":false
                },
                "annotations":{"readOnlyHint":tool.read_only, "openWorldHint":false}
            })
        })
        .collect();
    json!({"tools":tools})
}

// Reject misspelled options, nulls and workspace overrides rather than silently
// dropping them. In particular, a mistyped day must never become an implicit one.
pub(super) fn validate(name: &str, args: &Value) -> Result<()> {
    let tool = TOOLS
        .iter()
        .find(|t| t.name == name)
        .context("Unknown tool. Check tools/list")?;
    let fields = args.as_object().context("arguments must be an object")?;
    for &key in tool.required {
        ensure!(fields.contains_key(key), "{name} requires {key}");
    }
    for (key, value) in fields {
        ensure!(
            tool.required.contains(&key.as_str()) || tool.optional.contains(&key.as_str()),
            "Unexpected argument {key} for {name}"
        );
        ensure!(value.is_string(), "{key} must be a string");
        if let Some(choices) = property(key)["enum"].as_array() {
            ensure!(
                choices.contains(value),
                "Invalid {key}. Choose one of {}",
                json!(choices)
            );
        }
    }
    Ok(())
}

pub(super) fn call(root: &Path, name: &str, args: &Value) -> Result<Value> {
    let field = |key: &str| args[key].as_str();
    let required = |key: &str| field(key).with_context(|| format!("{name} requires {key}"));
    let status = || field("status").map(str::parse::<Status>).transpose();
    let destination = field("destination");

    // Open afresh for each call. Never cache a revision, lock, clock or config.
    let ws = match name {
        "atask_manifest" => return Ok(manifest()),
        "atask_calendar_sync"
        | "atask_calendar_bridge"
        | "atask_google_status"
        | "atask_google_drain"
        | "atask_google_retry" => Workspace::open_fixture(root)?,
        _ => Workspace::open(root)?,
    };
    let edit = |change, clock| {
        ws.change(
            required("path")?,
            required("expectedRevision")?,
            change,
            &clock,
        )
    };
    let row = match name {
        "atask_list" => return Ok(serde_json::to_value(ws.list()?)?),
        "atask_show" => ws.show(required("path")?)?,
        "atask_create" => ws.create(required("title")?, status()?.unwrap_or(Status::Active))?,
        "atask_update" => edit(
            Change::Update {
                title: field("title"),
                status: status()?,
            },
            Clock::default(),
        )?,
        "atask_move" => edit(Change::Move(required("bucket")?), Clock::default())?,
        "atask_complete" | "atask_reopen" => {
            let day = field("day")
                .map(str::parse)
                .transpose()
                .context("Invalid day. Use YYYY-MM-DD")?;
            let change = if name == "atask_complete" {
                Change::Complete
            } else {
                Change::Reopen
            };
            edit(change, Clock::for_day(&ws, day)?)?
        }
        "atask_calendar_sync" => {
            let simulate = required("mode")? == "simulate";
            return Ok(serde_json::to_value(ws.calendar_sync_fixture(
                destination,
                simulate,
                field("plan"),
            )?)?);
        }
        "atask_calendar_bridge" => return ws.calendar_bridge(destination),
        "atask_google_status" => return Ok(serde_json::to_value(ws.status()?)?),
        "atask_google_retry" => {
            let id = required("id")?;
            ws.retry(id)?;
            return Ok(json!({"requeued":id}));
        }
        "atask_google_drain" => return Ok(serde_json::to_value(ws.drain_fixture()?)?),
        _ => bail!("Unknown tool. Check tools/list"),
    };
    Ok(serde_json::to_value(row)?)
}

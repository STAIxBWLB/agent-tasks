//! Synchronous stdio MCP for one workspace. Only JSON-RPC goes to stdout.
mod tools;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    path::Path,
};
pub use tools::manifest;

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: usize = 1024 * 1024;

pub fn run(root: &Path) -> Result<()> {
    // Pin a launch-time symlink to its target, even if the link later changes.
    let root = root
        .canonicalize()
        .context("Cannot resolve the MCP workspace. Check --workspace")?;
    serve(&root, io::stdin().lock(), io::stdout().lock())
}

fn serve(root: &Path, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let reply = if line.len() > MAX_LINE {
            // Never treat a suffix of an oversized frame as a second request.
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            error(&Value::Null, -32600, "Request exceeds the 1 MiB line limit")
        } else if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        } else {
            match serde_json::from_slice(&line) {
                Ok(request) => match respond(root, &request) {
                    Some(response) => response,
                    None => continue,
                },
                Err(_) => error(&Value::Null, -32700, "Invalid JSON"),
            }
        };
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn respond(root: &Path, request: &Value) -> Option<Value> {
    let invalid = || Some(error(&Value::Null, -32600, "Invalid JSON-RPC request"));
    let Some(method) = request["method"].as_str() else {
        return invalid();
    };
    if request["jsonrpc"] != "2.0"
        || request.get("result").is_some()
        || request.get("error").is_some()
    {
        return invalid();
    }
    // Notifications, including a tools/call with no id, never run a tool.
    let id = request.get("id")?;
    // D1 (#35): every declared MCP version requires a string or integer id
    // and forbids null. Any other id (null, boolean, array, object, or a
    // number not read as a 64-bit integer, such as 1.5, 1.0 or 1e3) gets
    // -32600 with a null id, since it cannot be echoed safely. String and
    // integer ids are answered as sent.
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return invalid();
    }
    if request.get("params").is_some_and(|p| !p.is_object()) {
        return Some(error(id, -32602, "params must be an object"));
    }
    let params = &request["params"];
    // D2 (#35): the server is stateless. In every declared version the
    // lifecycle MUST (initialization is the first interaction) and SHOULD NOT
    // (no requests but ping before initialize is answered) constrain the
    // order a client uses; none requires the server to refuse. So tools/list
    // and tools/call are answered with or without initialize, with the same
    // tool guards.
    let result = match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| VERSIONS.contains(v))
                .unwrap_or(VERSIONS[0]);
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"atask","version":env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => tools::list(),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Some(error(id, -32602, "tools/call requires a tool name"));
            };
            if params.as_object().is_some_and(|fields| {
                fields
                    .keys()
                    .any(|key| !matches!(key.as_str(), "name" | "arguments" | "_meta"))
            }) {
                return Some(error(id, -32602, "Use name and arguments in tools/call"));
            }
            let empty = json!({});
            let args = params.get("arguments").unwrap_or(&empty);
            if let Err(reason) = tools::validate(name, args) {
                return Some(error(id, -32602, &reason.to_string()));
            }
            // Keep business refusals visible to the caller as tool results.
            let (failed, text) = match tools::call(root, name, args) {
                Ok(value) => (false, value.to_string()),
                Err(reason) => (true, format!("{reason:#}")),
            };
            json!({"content":[{"type":"text","text":text}],"isError":failed})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

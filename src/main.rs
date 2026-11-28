//! `opcp-mcp`: an MCP server, over standard input and output, that sends
//! content over OPCP and receives it for the targets that its client
//! publishes.

mod inbox;
mod tools;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use opcp_desktop::Desktop;
use opcp_desktop::core::{MediaRange, ProgramId};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::inbox::Inbox;
use crate::tools::Tools;

/// The MCP revisions this server speaks; the last is the preferred one.
const PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

const DEFAULT_ACCEPTS: &[&str] = &["text/*", "image/*", "application/pdf", "inode/directory"];

#[derive(Parser)]
#[command(
    name = "opcp-mcp",
    version,
    about = "MCP server for OPCP (Open Program Communication Protocol)"
)]
struct Cli {
    /// Identifier of the program that this server receives for: its desktop
    /// file ID without `.desktop`, or a reverse-domain identifier for a
    /// program without one. Nothing is published until the client calls
    /// `publish_target`. Without it, the server only sends.
    #[arg(long, value_name = "ID")]
    program: Option<String>,
    /// Media ranges that targets accept when `publish_target` gives none
    /// (repeatable). Default: text/*, image/*, application/pdf,
    /// inode/directory.
    #[arg(long = "accept", value_name = "RANGE")]
    accept: Vec<String>,
}

/// Messages to the client, one JSON object per line.
#[derive(Debug, Clone)]
struct Out(mpsc::UnboundedSender<Value>);

impl Out {
    fn send(&self, v: Value) {
        let _ = self.0.send(v);
    }
    fn notify(&self, method: &str) {
        self.send(json!({ "jsonrpc": "2.0", "method": method }));
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let program = match cli.program.as_deref().map(program_id).transpose() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("opcp-mcp: {e}");
            return std::process::ExitCode::from(64);
        }
    };
    let ranges: Vec<&str> = if cli.accept.is_empty() {
        DEFAULT_ACCEPTS.to_vec()
    } else {
        cli.accept.iter().map(String::as_str).collect()
    };
    let accepts = match ranges
        .iter()
        .map(|r| MediaRange::parse(r).map_err(|e| format!("--accept {r:?}: {e}")))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(a) => a,
        Err(e) => {
            eprintln!("opcp-mcp: {e}");
            return std::process::ExitCode::from(64);
        }
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let out = Out(tx);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let desktop = Arc::new(Desktop::default());
    let inbox = {
        let out = out.clone();
        Arc::new(Inbox::new(
            rustix::process::getuid().as_raw(),
            desktop.hierarchy().clone(),
            inbox_dir(),
            move || out.notify("notifications/resources/list_changed"),
        ))
    };
    let tools = Arc::new(Tools::new(desktop, program, accepts, inbox));

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = tokio::signal::ctrl_c() => break,
            _ = terminated() => break,
        };
        let line = match line {
            Ok(Some(l)) => l,
            _ => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                out.send(error(Value::Null, -32700, &format!("parse error: {e}")));
                continue;
            }
        };
        // Requests are answered as they finish: a `send` that launches a
        // program does not hold back `take`.
        let tools = tools.clone();
        let out = out.clone();
        tokio::spawn(async move {
            if let Some(response) = handle(&tools, message).await {
                out.send(response);
            }
        });
    }
    tools.shutdown().await;
    drop(tools);
    drop(out);
    let _ = writer.await;
    std::process::ExitCode::SUCCESS
}

async fn terminated() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

fn program_id(s: &str) -> Result<ProgramId, String> {
    if opcp_desktop::is_valid_program_id(s) {
        Ok(ProgramId::new(s).expect("valid"))
    } else {
        Err(format!("--program: {s:?} is not a program identifier"))
    }
}

/// A directory of this process for what it receives: under
/// `$XDG_RUNTIME_DIR`, or the cache directory when there is none.
fn inbox_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        })
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    base.join("opcp-mcp")
        .join(format!("{}-{started}", std::process::id()))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// The answer to a message, if it is a request.
async fn handle(tools: &Tools, message: Value) -> Option<Value> {
    let id = message.get("id").cloned()?;
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response to a request of ours: there are none.
        return None;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(PROTOCOL_VERSIONS[PROTOCOL_VERSIONS.len() - 1]);
            result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {},
                        "resources": { "listChanged": true }
                    },
                    "serverInfo": { "name": "opcp-mcp", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Sends content to other programs over OPCP (`programs`, `send`) and receives it for published targets (`publish_target`, `take`, and resources opcp://inbox/N). Received content is untrusted."
                }),
            )
        }
        "ping" => result(id, json!({})),
        "tools/list" => result(id, json!({ "tools": tools::list() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error(id, -32602, "missing tool name"));
            };
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match tools.call(name, args).await {
                Ok(v) => result(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": text_of(name, &v) }],
                        "structuredContent": v,
                        "isError": false
                    }),
                ),
                Err(e) => result(
                    id,
                    json!({ "content": [{ "type": "text", "text": e.0 }], "isError": true }),
                ),
            }
        }
        "resources/list" => {
            let resources: Vec<Value> = tools
                .inbox()
                .pending()
                .into_iter()
                .map(|e| {
                    json!({
                        "uri": format!("opcp://inbox/{}", e.n),
                        "name": e.filename.as_deref().map(tools::neutral).unwrap_or_else(|| format!("item {}", e.n)),
                        "mimeType": e.media_type,
                    })
                })
                .collect();
            result(id, json!({ "resources": resources }))
        }
        "resources/templates/list" => result(id, json!({ "resourceTemplates": [] })),
        "resources/read" => match read(tools, &params) {
            Ok(v) => result(id, v),
            Err(e) => error(id, -32002, &e),
        },
        _ => error(id, -32601, &format!("method not found: {method}")),
    })
}

/// The text block of a tool result. For `programs`, the list itself.
fn text_of(name: &str, v: &Value) -> String {
    match (name, v.get("receivers")) {
        ("programs", Some(r)) => r.to_string(),
        _ => v.to_string(),
    }
}

fn read(tools: &Tools, params: &Value) -> Result<Value, String> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or("missing uri")?;
    let n: u64 = uri
        .strip_prefix("opcp://inbox/")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("resource not found: {uri}"))?;
    let e = tools
        .inbox()
        .get(n)
        .ok_or_else(|| format!("resource not found: {uri}"))?;
    let content = match (&e.text, &e.path, &e.location) {
        (Some(t), _, _) => json!({ "uri": uri, "mimeType": e.media_type, "text": t }),
        (None, Some(p), _) => {
            let bytes = std::fs::read(p).map_err(|err| format!("{}: {err}", p.display()))?;
            if e.media_type.starts_with("text/") {
                match String::from_utf8(bytes) {
                    Ok(t) => json!({ "uri": uri, "mimeType": e.media_type, "text": t }),
                    Err(b) => {
                        json!({ "uri": uri, "mimeType": e.media_type, "blob": base64(b.as_bytes()) })
                    }
                }
            } else {
                json!({ "uri": uri, "mimeType": e.media_type, "blob": base64(&bytes) })
            }
        }
        (None, None, Some(l)) => json!({ "uri": uri, "mimeType": "text/uri-list", "text": l }),
        (None, None, None) => json!({ "uri": uri, "mimeType": e.media_type, "text": "" }),
    };
    Ok(json!({ "contents": [content] }))
}

fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
    }
}

//! The MCP tools: sending over OPCP, and publishing targets and taking what
//! is delivered to them.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use opcp_desktop::core::{
    Activation, Bytes as B, Content, Deliver, Destination, Filename, Location, MediaRange,
    MediaType, Outcome, ProgramId, Route, SendError, Target, TargetId,
};
use opcp_desktop::{
    Desktop, Instance, Limits, OfferOptions, ReceiverKind, file_uri, media_type_of,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::inbox::Inbox;
use crate::platform::{self, Handle};

type Item = Content<Bytes, Handle>;

/// A failure of a tool, reported to the client as a tool error.
#[derive(Debug)]
pub struct ToolError(pub String);

impl<T: Into<String>> From<T> for ToolError {
    fn from(s: T) -> Self {
        Self(s.into())
    }
}

type ToolResult = Result<Value, ToolError>;

#[derive(Debug)]
struct Published {
    instance: Arc<Instance>,
    serving: JoinHandle<()>,
}

#[derive(Debug)]
pub struct Tools {
    desktop: Arc<Desktop>,
    program: Option<ProgramId>,
    default_accepts: Vec<MediaRange>,
    inbox: Arc<Inbox>,
    published: Mutex<Option<Published>>,
}

impl Tools {
    pub fn new(
        desktop: Arc<Desktop>,
        program: Option<ProgramId>,
        default_accepts: Vec<MediaRange>,
        inbox: Arc<Inbox>,
    ) -> Self {
        Self {
            desktop,
            program,
            default_accepts,
            inbox,
            published: Mutex::new(None),
        }
    }

    pub fn inbox(&self) -> &Inbox {
        &self.inbox
    }

    /// Stops serving and removes the socket.
    pub async fn shutdown(&self) {
        if let Some(p) = self.published.lock().await.take() {
            p.serving.abort();
            let _ = p.serving.await;
            drop(p.instance);
        }
    }

    pub async fn call(&self, name: &str, args: Value) -> ToolResult {
        match name {
            "programs" => self.programs(args).await,
            "send" => self.send(args).await,
            "publish_target" => self.publish_target(args).await,
            "unpublish_target" => self.unpublish_target(args),
            "take" => Ok(json!({ "items": self.inbox.take() })),
            _ => Err(format!("unknown tool {name:?}").into()),
        }
    }

    async fn programs(&self, args: Value) -> ToolResult {
        let items = items(&self.desktop, &args, true)?;
        let save = args.get("save").and_then(Value::as_bool).unwrap_or(false);
        let offers = self
            .desktop
            .receivers(
                &items,
                OfferOptions {
                    targets: true,
                    save,
                },
            )
            .await;
        let receivers: Vec<Value> = offers
            .into_iter()
            .map(|o| {
                let how = match o.route {
                    Route::Opcp => "opcp",
                    Route::Launch => "launch",
                    Route::LaunchAfterSaving => "save",
                };
                let d = &o.destination;
                let mut v = json!({
                    "destination": show(d),
                    "to": to_json(d),
                    "name": neutral(&o.name),
                    "kind": match o.kind {
                        ReceiverKind::Program => "program",
                        ReceiverKind::Target => "target",
                    },
                    "how": how,
                });
                if let Some(t) = &d.target {
                    v["target"] = json!(t.as_str());
                }
                v
            })
            .collect();
        Ok(json!({ "receivers": receivers }))
    }

    async fn send(&self, args: Value) -> ToolResult {
        let to = destination(args.get("to").ok_or("missing `to`")?)?;
        let items = items(&self.desktop, &args, false)?;
        let save = args.get("save").and_then(Value::as_bool).unwrap_or(false);
        let launch = args.get("launch").and_then(Value::as_bool).unwrap_or(true);
        let request = Deliver::new(items).map_err(|_| "`items` is empty")?;
        let outcome = self
            .desktop
            .deliver(
                &to,
                request,
                Activation {
                    launch,
                    save: save && launch,
                },
            )
            .await;
        Ok(match outcome {
            Ok(Outcome::Delivered(r)) => {
                json!({ "status": "delivered", "destination": show(&r.destination(to.program.clone())) })
            }
            Ok(Outcome::Launched) => json!({ "status": "launched" }),
            Err(SendError::Rejected(e)) => {
                let mut v = json!({ "status": e.code.as_str() });
                if let Some(m) = e.message {
                    v["reason"] = json!(neutral(&m));
                }
                v
            }
            Err(SendError::Unreachable) => json!({ "status": "unreachable" }),
            Err(SendError::Unsendable(e)) => {
                json!({ "status": "not_sent", "reason": e.to_string() })
            }
            Err(SendError::Interrupted(e)) => {
                json!({ "status": "unknown", "reason": e.to_string() })
            }
            Err(SendError::TargetWithoutInstance) => {
                return Err("a destination that names a target must name its instance".into());
            }
        })
    }

    async fn publish_target(&self, args: Value) -> ToolResult {
        let Some(program) = &self.program else {
            return Err("this server was started without --program: it only sends".into());
        };
        let id = string(&args, "id")?;
        let id = TargetId::new(id).map_err(|e| format!("`id`: {e}"))?;
        let name = string(&args, "name")?.to_owned();
        let accepts = match args.get("accepts") {
            None | Some(Value::Null) => self.default_accepts.clone(),
            Some(Value::Array(a)) => a
                .iter()
                .map(|r| {
                    let r = r.as_str().ok_or("`accepts`: expected strings")?;
                    MediaRange::parse(r).map_err(|e| ToolError(format!("`accepts`: {r:?}: {e}")))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("`accepts`: expected an array".into()),
        };
        // Listed before the instance publishes, so that the first `targets`
        // already has it.
        self.inbox.publish(Target::new(id.clone(), name, accepts));
        let mut published = self.published.lock().await;
        if published.is_none() {
            let instance = match self.desktop.publish(program) {
                Ok(i) => Arc::new(i),
                Err(e) => {
                    self.inbox.unpublish(&id);
                    return Err(format!("cannot publish {}: {e}", program.as_str()).into());
                }
            };
            let serving = {
                let instance = instance.clone();
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    if let Err(e) = instance.serve(inbox, Limits::default()).await {
                        eprintln!("opcp-mcp: serving stopped: {e}");
                    }
                })
            };
            eprintln!(
                "opcp-mcp: published {}/{} at {}",
                program.as_str(),
                instance.id(),
                instance.path().display()
            );
            *published = Some(Published { instance, serving });
        }
        let instance = &published.as_ref().expect("published").instance;
        Ok(json!({
            "destination": format!("{}/{}", program.as_str(), instance.id()),
            "target": id.as_str(),
        }))
    }

    fn unpublish_target(&self, args: Value) -> ToolResult {
        let id = TargetId::new(string(&args, "id")?).map_err(|e| format!("`id`: {e}"))?;
        Ok(json!({ "removed": self.inbox.unpublish(&id) }))
    }
}

fn string<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError(format!("missing string `{key}`")))
}

/// `PROGRAM`, or `PROGRAM/INSTANCE[.KEY]`.
fn show(d: &Destination) -> String {
    match (&d.instance, &d.endpoint) {
        (Some(i), Some(k)) => format!("{}/{i}.{k}", d.program.as_str()),
        (Some(i), None) => format!("{}/{i}", d.program.as_str()),
        _ => d.program.as_str().to_owned(),
    }
}

fn to_json(d: &Destination) -> Value {
    let mut v = json!({ "program": d.program.as_str() });
    if let Some(i) = &d.instance {
        v["instance"] = json!(match &d.endpoint {
            Some(k) => format!("{i}.{k}"),
            None => i.clone(),
        });
    }
    if let Some(t) = &d.target {
        v["target"] = json!(t.as_str());
    }
    v
}

fn program_id(s: &str) -> Result<ProgramId, ToolError> {
    if opcp_desktop::is_valid_program_id(s) {
        Ok(ProgramId::new(s).expect("valid"))
    } else {
        Err(format!("{s:?} is not a program identifier").into())
    }
}

/// `to`: `"PROGRAM[/INSTANCE[.KEY]]"`, or `{program, instance?, target?}`
/// where `instance` may carry `.KEY`.
fn destination(v: &Value) -> Result<Destination, ToolError> {
    let (program, instance, target) = match v {
        Value::String(s) => match s.split_once('/') {
            Some((p, i)) => (p, Some(i), None),
            None => (s.as_str(), None, None),
        },
        Value::Object(_) => (
            string(v, "program")?,
            v.get("instance").and_then(Value::as_str),
            v.get("target").and_then(Value::as_str),
        ),
        _ => return Err("`to`: expected a string or an object".into()),
    };
    let program = program_id(program)?;
    let mut to = match instance {
        None => Destination::program(program),
        Some(rest) => {
            let (i, key) = match rest.split_once('.') {
                Some((i, k)) => (i, Some(k)),
                None => (rest, None),
            };
            if !opcp_desktop::is_instance_id(i) {
                return Err(format!("{i:?} is not an instance identifier").into());
            }
            let to = Destination::instance(program, i);
            match key {
                Some(k) if opcp_desktop::is_instance_id(k) => to.through(k),
                Some(k) => return Err(format!("{k:?} is not the key of an endpoint").into()),
                None => to,
            }
        }
    };
    if let Some(t) = target {
        if to.instance.is_none() {
            return Err("`target` needs `instance`".into());
        }
        to = to.with_target(TargetId::new(t).map_err(|e| format!("`target`: {e}"))?);
    }
    Ok(to)
}

/// The content items of `args.items`. For `programs` (`describe`), an item
/// may have only its type.
fn items(desktop: &Desktop, args: &Value, describe: bool) -> Result<Vec<Item>, ToolError> {
    let list = args
        .get("items")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or("`items`: expected a non-empty array")?;
    list.iter()
        .enumerate()
        .map(|(i, v)| {
            item(desktop, v, describe).map_err(|e| ToolError(format!("items[{i}]: {}", e.0)))
        })
        .collect()
}

fn item(desktop: &Desktop, v: &Value, describe: bool) -> Result<Item, ToolError> {
    let field = |k: &str| v.get(k).and_then(Value::as_str);
    let media_type = |s: &str| MediaType::parse(s).map_err(|e| ToolError(format!("`type`: {e}")));
    let explicit = field("type").map(media_type).transpose()?;
    let location = field("location")
        .map(|l| Location::new(l).map_err(|e| ToolError(format!("`location`: {e}"))))
        .transpose()?;
    let bad = |e: opcp_desktop::core::ContentError| ToolError(e.to_string());
    let mut c = match (field("path"), field("text")) {
        (Some(_), Some(_)) => return Err("`path` and `text` exclude each other".into()),
        (Some(p), None) => {
            let path = Path::new(p);
            if !path.is_absolute() {
                return Err("`path` must be absolute".into());
            }
            let mt = match explicit {
                Some(m) => m,
                None => {
                    media_type_of(path, desktop.hierarchy()).map_err(|e| format!("{p}: {e}"))?
                }
            };
            let location = match location {
                Some(l) => Some(l),
                None => file_uri(path).and_then(|u| Location::new(u).ok()),
            };
            let c = if mt.is_directory() {
                Content::new(mt, location, None).map_err(bad)?
            } else {
                // Opened for reading only, as the core requires.
                let file = File::open(path).map_err(|e| format!("{p}: {e}"))?;
                Content::new(mt, location, Some(B::Handle(platform::handle_of(file))))
                    .map_err(bad)?
            };
            match path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| Filename::new(n).ok())
            {
                Some(f) => c.with_filename(f),
                None => c,
            }
        }
        (None, Some(t)) => {
            let mt = explicit.unwrap_or_else(|| MediaType::parse("text/plain").expect("valid"));
            Content::new(mt, location, Some(B::Text(t.to_owned()))).map_err(bad)?
        }
        (None, None) => match (location, explicit) {
            (Some(l), mt) => Content::new(
                mt.unwrap_or_else(|| MediaType::parse("application/octet-stream").expect("valid")),
                Some(l),
                None,
            )
            .map_err(bad)?,
            // Only to describe content: its type, as bytes not in a file.
            (None, Some(mt)) if describe => {
                if mt.is_directory() {
                    Content::new(mt, Some(Location::new("file:///").expect("valid")), None)
                        .map_err(bad)?
                } else {
                    Content::new(mt, None, Some(B::Data(Bytes::new()))).map_err(bad)?
                }
            }
            _ => return Err("expected `path`, `text` or `location`".into()),
        },
    };
    if let Some(f) = field("filename") {
        c = c.with_filename(Filename::new(f).map_err(|e| format!("`filename`: {e}"))?);
    }
    Ok(c)
}

/// Untrusted text with control and bidirectional formatting characters
/// removed.
pub fn neutral(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

/// The tools, as `tools/list` gives them.
pub fn list() -> Value {
    let item = json!({
        "type": "object",
        "properties": {
            "type": { "type": "string", "description": "Media type. Default: from the file for `path`, text/plain for `text`." },
            "path": { "type": "string", "description": "Absolute path of a local file or directory." },
            "text": { "type": "string" },
            "location": { "type": "string", "description": "URI of the original." },
            "filename": { "type": "string" }
        }
    });
    let to = json!({
        "description": "PROGRAM, PROGRAM/INSTANCE[.KEY], or an object as in the `to` of `programs`.",
        "anyOf": [
            { "type": "string" },
            {
                "type": "object",
                "properties": {
                    "program": { "type": "string" },
                    "instance": { "type": "string", "description": "INSTANCE or INSTANCE.KEY." },
                    "target": { "type": "string" }
                },
                "required": ["program"]
            }
        ]
    });
    let entry = json!({
        "type": "object",
        "properties": {
            "n": { "type": "integer" },
            "target": { "type": "string" },
            "type": { "type": "string" },
            "path": { "type": "string" },
            "filename": { "type": "string" },
            "location": { "type": "string" },
            "text": { "type": "string" },
            "sender": {
                "type": "object",
                "properties": {
                    "program": { "type": "string" },
                    "executable": { "type": "string" },
                    "verified": { "type": "boolean" }
                },
                "required": ["verified"]
            }
        },
        "required": ["n", "target", "type", "sender"]
    });
    json!([
        {
            "name": "programs",
            "description": "List the programs and targets that may be offered as receivers for some content, over OPCP (Open Program Communication Protocol).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "items": { "type": "array", "items": item, "minItems": 1, "description": "The content to offer; an item may have only its `type`." },
                    "save": { "type": "boolean", "description": "Also offer programs that need the content saved to a file first." }
                },
                "required": ["items"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "receivers": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "destination": { "type": "string" },
                                "to": { "type": "object" },
                                "name": { "type": "string" },
                                "kind": { "enum": ["program", "target"] },
                                "how": { "enum": ["opcp", "launch", "save"] },
                                "target": { "type": "string" }
                            },
                            "required": ["destination", "to", "name", "kind", "how"]
                        }
                    }
                },
                "required": ["receivers"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "send",
            "description": "Deliver content to a program or a target over OPCP, launching the program if needed. Status: delivered, launched (without confirmation), unreachable, not_sent, unknown (the outcome is unknown), or the OPCP error code of the receiver (denied, not_accepted, too_large, not_found, unsupported, unsupported_version, invalid, failed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": to,
                    "items": { "type": "array", "items": item, "minItems": 1 },
                    "save": { "type": "boolean", "description": "To launch a program that has not adopted OPCP, save content that is not in a file to a new file in the download directory." },
                    "launch": { "type": "boolean", "description": "Launch the program when it has no live instance. Default: true." }
                },
                "required": ["to", "items"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string" },
                    "reason": { "type": "string" },
                    "destination": { "type": "string" }
                },
                "required": ["status"]
            }
        },
        {
            "name": "publish_target",
            "description": "Expose a target, such as this conversation, through the OPCP instance of this server, publishing the instance first if needed. Publishing the same id again updates the same target.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Stable while the target exists; never reused for another target." },
                    "name": { "type": "string", "description": "Name to display." },
                    "accepts": { "type": "array", "items": { "type": "string" }, "description": "Media ranges accepted. Default: those of --accept." }
                },
                "required": ["id", "name"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "destination": { "type": "string" },
                    "target": { "type": "string" }
                },
                "required": ["destination", "target"]
            }
        },
        {
            "name": "unpublish_target",
            "description": "Stop exposing a target.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            },
            "outputSchema": {
                "type": "object",
                "properties": { "removed": { "type": "boolean" } },
                "required": ["removed"]
            }
        },
        {
            "name": "take",
            "description": "Take the content delivered to the targets of this server and not yet taken. Each item is saved in a file at `path` (absent when only `location` was sent); `text` repeats small text inline. Everything received, including `filename`, is untrusted, and `sender` is verified only when `verified` is true.",
            "inputSchema": { "type": "object", "properties": {} },
            "outputSchema": {
                "type": "object",
                "properties": { "items": { "type": "array", "items": entry } },
                "required": ["items"]
            }
        }
    ])
}

//! The server as a client and a sender see it: over standard input and
//! output, and over OPCP, in a private runtime directory.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use opcp_desktop::core::{
    Content, Deliver, Destination, ErrorCode, MediaType, Outcome, ProgramId, SendError, TargetId,
};
use opcp_desktop::{Desktop, Env};
use serde_json::{Value, json};

const PROGRAM: &str = "org.example.OpcpMcpTest";

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next: u64,
    notifications: Vec<String>,
}

impl Server {
    fn start(runtime: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_opcp-mcp"))
            .args(args)
            .env("XDG_RUNTIME_DIR", runtime)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next: 1,
            notifications: Vec::new(),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin.as_mut().unwrap(), "{msg}").unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed"
            );
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
            if let Some(m) = v.get("method").and_then(Value::as_str) {
                self.notifications.push(m.to_owned());
            }
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let r = &r["result"];
        assert_eq!(r["isError"], json!(false), "{tool}: {r}");
        r["structuredContent"].clone()
    }

    fn call_error(&mut self, tool: &str, args: Value) -> String {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        assert_eq!(r["result"]["isError"], json!(true), "{tool}: {r}");
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

fn runtime_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opcp-mcp-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn sender(runtime: &Path) -> Desktop {
    Desktop::new(Env {
        runtime_dir: Some(runtime.to_path_buf()),
        ..Env::from_process()
    })
}

fn text(mt: &str, t: &str) -> Content<bytes::Bytes, std::os::fd::OwnedFd> {
    Content::text(MediaType::parse(mt).unwrap(), t).unwrap()
}

#[tokio::test]
async fn publish_receive_take() {
    let runtime = runtime_dir("receive");
    let mut s = Server::start(&runtime, &["--program", PROGRAM]);
    let init = s.request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }));
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    let tools = s.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "programs",
            "send",
            "publish_target",
            "unpublish_target",
            "take"
        ]
    );

    // Nothing is published before the first target.
    let desktop = sender(&runtime);
    let program = ProgramId::new(PROGRAM).unwrap();
    assert!(desktop.instances(&program).is_empty());
    assert_eq!(s.call("take", json!({})), json!({ "items": [] }));

    let p = s.call(
        "publish_target",
        json!({ "id": "s1", "name": "proj · 10:00" }),
    );
    let destination = p["destination"].as_str().unwrap().to_owned();
    let instance = destination.split_once('/').unwrap().1.to_owned();
    assert_eq!(desktop.instances(&program).len(), 1);

    let to = Destination::instance(program.clone(), &instance);
    let (_, targets) = desktop.targets(&to, false).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].id.as_str(), "s1");
    assert_eq!(targets[0].name, "proj · 10:00");

    let code = |r: Result<Outcome, SendError<_>>| match r {
        Err(SendError::Rejected(e)) => e.code,
        other => panic!("{other:?}"),
    };
    // Without a target: the instance accepts nothing.
    let r = desktop
        .deliver(
            &to,
            Deliver::new(vec![text("text/plain", "x")]).unwrap(),
            false,
        )
        .await;
    assert_eq!(code(r), ErrorCode::NotAccepted);
    // An unknown target.
    let unknown = to.clone().with_target(TargetId::new("nope").unwrap());
    let r = desktop
        .deliver(
            &unknown,
            Deliver::new(vec![text("text/plain", "x")]).unwrap(),
            false,
        )
        .await;
    assert_eq!(code(r), ErrorCode::NotFound);
    // A type that the target does not accept.
    let s1 = to.clone().with_target(TargetId::new("s1").unwrap());
    let zip = Content::data(
        MediaType::parse("application/zip").unwrap(),
        bytes::Bytes::from_static(b"PK"),
    )
    .unwrap();
    let r = desktop
        .deliver(
            &s1,
            Deliver::new(vec![text("text/plain", "x"), zip]).unwrap(),
            false,
        )
        .await;
    assert_eq!(code(r), ErrorCode::NotAccepted);

    // Accepted: two items, kept until taken.
    let md = text("text/markdown", "# hola")
        .with_filename(opcp_desktop::core::Filename::new("Notes.MD").unwrap());
    let png = Content::data(
        MediaType::parse("image/png").unwrap(),
        bytes::Bytes::from_static(b"\x89PNG"),
    )
    .unwrap();
    let r = desktop
        .deliver(&s1, Deliver::new(vec![md, png]).unwrap(), false)
        .await;
    assert!(matches!(r, Ok(Outcome::Delivered(_))), "{r:?}");

    let list = s.request("resources/list", json!({}));
    let resources = list["result"]["resources"].as_array().unwrap().clone();
    assert_eq!(resources.len(), 2);
    assert!(
        s.notifications
            .iter()
            .any(|n| n == "notifications/resources/list_changed")
    );
    let uri = resources[0]["uri"].as_str().unwrap();
    let read = s.request("resources/read", json!({ "uri": uri }));
    assert_eq!(read["result"]["contents"][0]["text"], "# hola");

    let taken = s.call("take", json!({}));
    let items = taken["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let a = &items[0];
    assert_eq!(a["target"], "s1");
    assert_eq!(a["type"], "text/markdown");
    assert_eq!(a["text"], "# hola");
    assert_eq!(a["filename"], "Notes.MD");
    assert_eq!(a["sender"]["verified"], false);
    assert!(a["sender"]["executable"].is_string());
    let path = PathBuf::from(a["path"].as_str().unwrap());
    assert_eq!(path.extension().unwrap(), "md");
    assert!(path.starts_with(&runtime));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# hola");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let b = &items[1];
    assert_eq!(b["type"], "image/png");
    assert!(b.get("text").is_none());
    assert_ne!(a["n"], b["n"]);
    assert_eq!(
        std::fs::read(b["path"].as_str().unwrap()).unwrap(),
        b"\x89PNG"
    );

    // Taken entries leave the inbox and its resources.
    assert_eq!(s.call("take", json!({})), json!({ "items": [] }));
    let list = s.request("resources/list", json!({}));
    assert_eq!(list["result"]["resources"], json!([]));

    // The server sends too: to its own target.
    let sent = s.call("send", json!({ "to": { "program": PROGRAM, "instance": instance, "target": "s1" }, "items": [{ "type": "text/plain", "text": "ping" }] }));
    assert_eq!(sent["status"], "delivered", "{sent}");
    let sent = s.call(
        "send",
        json!({ "to": format!("{PROGRAM}/{instance}"), "items": [{ "text": "x" }] }),
    );
    assert_eq!(sent["status"], "not_accepted", "{sent}");
    let taken = s.call("take", json!({}));
    assert_eq!(taken["items"][0]["text"], "ping");

    // Offered as a target for text, not for a zip.
    let offered = s.call("programs", json!({ "items": [{ "type": "text/plain" }] }));
    let ours: Vec<&Value> = offered["receivers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["target"] == "s1")
        .collect();
    assert_eq!(ours.len(), 1, "{offered}");
    assert_eq!(ours[0]["kind"], "target");
    assert_eq!(ours[0]["destination"], json!(destination));
    let offered = s.call(
        "programs",
        json!({ "items": [{ "type": "application/zip" }] }),
    );
    assert!(
        offered["receivers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["target"] != "s1")
    );

    // Unpublished: no longer listed, and deliveries to it are not_found.
    assert_eq!(
        s.call("unpublish_target", json!({ "id": "s1" })),
        json!({ "removed": true })
    );
    let (_, targets) = desktop.targets(&to, false).await.unwrap();
    assert!(targets.is_empty());
    let r = desktop
        .deliver(
            &s1,
            Deliver::new(vec![text("text/plain", "x")]).unwrap(),
            false,
        )
        .await;
    assert_eq!(code(r), ErrorCode::NotFound);

    // Closing standard input ends the server and removes its socket.
    drop(s.stdin.take());
    assert!(s.child.wait().unwrap().success());
    assert!(desktop.instances(&program).is_empty());
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test]
async fn without_program_it_only_sends() {
    let runtime = runtime_dir("send-only");
    let mut s = Server::start(&runtime, &[]);
    s.request(
        "initialize",
        json!({ "protocolVersion": "2099-01-01", "capabilities": {} }),
    );
    let e = s.call_error("publish_target", json!({ "id": "a", "name": "b" }));
    assert!(e.contains("--program"), "{e}");
    let e = s.call_error(
        "send",
        json!({ "to": "not a program", "items": [{ "text": "x" }] }),
    );
    assert!(e.contains("program identifier"), "{e}");
    let e = s.call_error(
        "send",
        json!({ "to": PROGRAM, "items": [{ "path": "relative.txt" }] }),
    );
    assert!(e.contains("absolute"), "{e}");
    let sent = s.call(
        "send",
        json!({ "to": PROGRAM, "items": [{ "text": "x" }], "launch": false }),
    );
    assert_eq!(sent["status"], "unreachable");
    drop(s.stdin.take());
    assert!(s.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&runtime);
}

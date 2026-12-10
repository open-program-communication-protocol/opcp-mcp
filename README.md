# opcp-mcp

An MCP server, over standard input and output, that lets an MCP client send content to other programs over OPCP (Open Program Communication Protocol) and receive content as one of its targets, such as a conversation. It uses only standard MCP.

> Work in progress. It follows the drafts of the OPCP specification and the reference implementation, [opcp-rs](https://github.com/open-program-communication-protocol/opcp-rs), and changes with them. Linux only.

## Installing

With Rust 1.85 or later:

```
cargo install --locked --git https://github.com/open-program-communication-protocol/opcp-mcp
```

This puts `opcp-mcp` in `~/.cargo/bin`, which has to be in the `PATH` of the MCP client.

## Running

```
opcp-mcp [--program ID] [--accept RANGE]...
```

- `--program ID`: the program this server receives for: its desktop file ID without `.desktop`, or a reverse-domain identifier for a program without one. Nothing is published until the client calls `publish_target`. Without it, the server only sends.
- `--accept RANGE`: the media ranges that a target accepts when `publish_target` gives none (repeatable). Default: `text/*`, `image/*`, `application/pdf`, `inode/directory`.

Each process is one OPCP instance. The program has no manifest: other programs offer it only through the targets of its live instances. Content delivered without a target is answered `not_accepted`.

## Tools

Results are given as `structuredContent` and, as JSON, in the text block (for `programs`, the text block is the array itself).

- `programs({items: [{type, path?, text?, location?}], save?})` → `{receivers: [{destination, to, name, kind, how, target?}]}`. `destination` is `PROGRAM` or `PROGRAM/INSTANCE[.KEY]`; `to` is the same as an object for `send`; `kind` is `program` or `target`; `how` is `opcp`, `launch` or `save`.
- `send({to, items: [{type?, path? | text?, location?, filename?}], save?, launch?})` → `{status, reason?, destination?}`. `to` is `"PROGRAM[/INSTANCE[.KEY]]"` or `{program, instance?, target?}`, where `instance` may carry `.KEY`. `path` is absolute; its type defaults to that of the file, and that of `text` to `text/plain`. `status` is `delivered`, `launched` (without confirmation), `unreachable`, `not_sent`, `unknown` (the outcome is unknown), or the error code of the receiver.
- `publish_target({id, name, accepts?})` → `{destination, target}`. The first call publishes the instance. The same `id` again updates the same target; an `id` is never to be reused for another target while the server runs.
- `unpublish_target({id})` → `{removed}`.
- `take()` → `{items: [{n, target, type, path?, filename?, location?, text?, sender}]}`: what was delivered and not yet taken, which it marks as taken.

## Received content

- Each item is saved to a file named by the server in a private directory (`0700`, files `0600`) under `$XDG_RUNTIME_DIR/opcp-mcp/`. The received `filename` is never used as a path. Files stay after the server ends; the runtime directory is cleared when the user logs out.
- `path` is absent when only `location` was sent, as for a directory.
- `text` repeats inline a `text/*` item sent as text or data, valid UTF-8 and up to 64 KiB.
- `n` is unique while the server runs. Each pending item is also the resource `opcp://inbox/<n>`; `notifications/resources/list_changed` is sent when items arrive and when they are taken.
- `sender` is `{program, verified: true}` for a confined sender with a verified identity, and otherwise `{executable?, verified: false}`: the path of the executable is a fact about the process, never a program identifier.
- Only senders of the same user are admitted. Everything received, including `filename` and the names of targets, is untrusted.

## Configuration

Claude Code (`.mcp.json` or the `mcpServers` of a plugin):

```json
{
  "mcpServers": {
    "opcp": { "command": "opcp-mcp", "args": ["--program", "com.anthropic.ClaudeCode"] }
  }
}
```

Other clients take the same command and arguments in their own MCP configuration, with the identifier of their own program, or no `--program` to only send.

# hrn-desk

Native Obsidian Glass client for the `hrn` daemon, built on the local GPUI fork `../gpui-hrn`.

## Run

```
target\release\hrn-desk.exe                 # live: finds %LOCALAPPDATA%\harness\run.json
target\release\hrn-desk.exe --read-only     # live, never writes to the daemon
target\release\hrn-desk.exe --mock          # offline demo fleet
```

Flags: `--profile NAME` (HRN_PROFILE layout), `--no-blur`, `--select TAB` (id or title
fragment), `--view feed|terminal`, `--window X,Y,W,H`, `--smoke SECONDS [--smoke-report PATH]`
(read-only run that prints a JSON report and exits).

## Transcript

The Transcript view is the default for every tab with history. It takes turns from, in order:

1. typed `tab_events` of structured tabs (ACP / `-p` daemons),
2. the agent's own session log at the tab's `transcript_path` (antigravity
   `transcript_full.jsonl` or a Claude Code project JSONL), tailed from disk, so PTY tabs of the
   ec4ffe7 daemon get thinking, tool calls with output and exit codes, edit diffs and plans,
3. the flat `chat_history`.

Only the last 3 MiB of a session log are read on attach. The raw PTY stays one click away in the
Terminal segment.

`cargo run --release -p hrn-desk-core --example transcript_dump -- <path.jsonl>` prints what the
parser makes of a log.

## Keys

| Key | Action |
| --- | --- |
| Ctrl+K | palette: tabs, workspaces, transport switch, modes |
| j / k, Up / Down | next / previous tab |
| Alt+1..9 | jump to workspace |
| Ctrl+` | toggle terminal for PTY tabs |
| Enter / i | focus composer; Enter sends, Ctrl+Enter sends to the parent, Shift+Enter newline |
| Y / A / N | approve once / always / deny the tray approval |
| B | toggle blur |
| Esc | close palette, leave composer |
| Ctrl+Shift+C / V | copy / paste in the terminal |

## Layout

- `crates/hrn-desk-core`: wire types for both daemon generations, run.json discovery, loopback
  HTTP + SSE client, PTY WebSocket, normalized store and Inbox projection.
- `crates/hrn-desk-term`: `alacritty_terminal` grid painted on the GPUI glyph atlas, monochrome
  palette, IME input.
- `crates/hrn-desk-app`: the `hrn-desk` binary.

## Checks

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p hrn-desk-app
```

MIT licensed. GPUI (Apache-2.0) is used through `../gpui-hrn`.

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

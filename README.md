# hrn-desk

A native desktop client for the [`hrn`](https://github.com/hrn-rs/hrn) agent daemon. It shows the
whole fleet of agent tabs (Claude, Codex, AGY, hrn and plain shells) in one window: an inbox of
what needs you, a transcript per tab with thinking, tool calls, diffs and plans, approval and ask
cards you answer in place, and the raw terminal one click away.

It is built on [`gpui-hrn`](https://github.com/hrn-rs/gpui-hrn), a GPUI fork with Windows acrylic
backdrops and a GPU blur, and talks to the daemon over loopback HTTP, SSE and a PTY WebSocket.

![Transcript with an ask card](docs/screenshots/transcript.png)

![Settings](docs/screenshots/settings.png)

Both screenshots are the built-in `--mock` demo fleet.

## Requirements

- Windows 10 or 11 (the glass backdrop needs Windows 11 22H2+, older systems get an opaque window)
- Rust 1.97 or newer
- a running `hrn` daemon for live use; `--mock` needs nothing

## Build and run

```
cargo build --release -p hrn-desk-app
target\release\hrn-desk.exe                 # live: finds the daemon through %LOCALAPPDATA%\harness\run.json
target\release\hrn-desk.exe --read-only     # live, never writes to the daemon
target\release\hrn-desk.exe --mock          # offline demo fleet, writes nothing outside a temp dir
```

Flags: `--profile NAME` (HRN_PROFILE layout), `--no-blur`, `--select TAB` (id or title
fragment), `--view feed|terminal`, `--window X,Y,W,H`, `--smoke SECONDS [--smoke-report PATH]`
(read-only run that prints a JSON report and exits).

## Settings

Ctrl+, (or the gear at the bottom of the sidebar) opens Settings:

- General: default driver and approval mode for new tabs, a default model per driver, the
  Director and Sub-director driver and model, notifications. Fleet values are saved through the
  daemon (`PUT /v1/mux/config`); the approval mode is written to `[tools] approval_mode` of the hrn
  config, keeping comments and a `.bak` copy.
- Appearance: glass tint and gradient strength, kept in `%APPDATA%\hrn-desk\prefs.toml`.
- Connection: daemon address, version, protocol, capabilities, and the hrn binary and config paths.

## Transcript

The Transcript view is the default for every tab with history. It takes turns from, in order:

1. typed `tab_events` of structured tabs (ACP / `-p` daemons),
2. the agent's own session log at the tab's `transcript_path` (antigravity
   `transcript_full.jsonl` or a Claude Code project JSONL), tailed from disk, so PTY tabs get
   thinking, tool calls with output and exit codes, edit diffs and plans,
3. the flat `chat_history`.

Only the last 3 MiB of a session log are read on attach.

`cargo run --release -p hrn-desk-core --example transcript_dump -- <path.jsonl>` prints what the
parser makes of a log.

## Keys

| Key | Action |
| --- | --- |
| Ctrl+K | palette: tabs, workspaces, commands |
| Ctrl+, | settings |
| Ctrl+T | new tab |
| j / k, Up / Down | next / previous tab |
| Alt+1..9 | jump to workspace |
| Ctrl+` | toggle terminal for PTY tabs |
| Enter / i | focus composer; Enter sends, Ctrl+Enter sends to the parent, Shift+Enter newline |
| Y / A / N | approve once / always / deny the tray approval |
| B | toggle blur |
| Esc | close palette, settings or composer |
| Ctrl+Shift+C / V | copy / paste in the terminal |

## Layout

- `crates/hrn-desk-core`: wire types for both daemon generations, run.json discovery, loopback
  HTTP + SSE client, PTY WebSocket, normalized store and Inbox projection, settings files.
- `crates/hrn-desk-term`: `alacritty_terminal` grid painted on the GPUI glyph atlas, monochrome
  palette, IME input.
- `crates/hrn-desk-app`: the `hrn-desk` binary.

## Working on gpui-hrn alongside

`gpui` comes from the `hrn-rs/gpui-hrn` git tag pinned in `Cargo.toml`. To build against a sibling
checkout instead, without touching `Cargo.lock`, create `.cargo/config.toml` (git-ignored):

```toml
paths = ["../gpui-hrn"]
```

The checkout must be at the same version and dependency set as the pinned tag; cargo warns when
it is not. Cargo still loads the git source once, so run `cargo fetch` with network access before
working offline.

## Checks

```
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

`Cargo.lock` holds `libc` at 0.2.189 and `getrandom` 0.4 at 0.4.3: `xattr` 0.2, pulled in through
gpui's http client on Linux, does not build against newer `libc`. Keep them there when updating.

## License

MIT, see [LICENSE](LICENSE). GPUI and gpui-hrn are Apache-2.0.

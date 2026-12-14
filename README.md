# hrn-desk

Native GPU desktop client for the [`hrn`](https://github.com/hrn-rs/hrn) multi-agent daemon. One
window drives the whole `hrn mux` fleet: workspaces and tabs running Claude Code, Codex,
Antigravity (AGY), hrn and plain shells, an inbox of tabs that need a decision, a structured
transcript per tab, and the raw PTY one key away.

Rendering is [`gpui-hrn`](https://github.com/hrn-rs/gpui-hrn), a GPUI fork with Windows 11 system
backdrops. The daemon is reached over loopback HTTP, SSE and a PTY WebSocket.

![Transcript with an ask card](docs/assets/hrn_01_transcript_framed.png)

![Ctrl+, settings](docs/assets/hrn_04_settings_framed.png)

Both are the built-in `--mock` fleet on a physical display with Acrylic.

<table>
  <tr>
    <td><img src="docs/assets/hrn_desk_light.png" alt="Light theme, transcript"></td>
    <td><img src="docs/assets/hrn_desk_approval_light.png" alt="Light theme, approval card with a diff"></td>
  </tr>
  <tr>
    <td align="center"><sub>Light theme: transcript</sub></td>
    <td align="center"><sub>Light theme: tool approval with the pending diff</sub></td>
  </tr>
</table>

The light shots were taken over remote desktop, so the window base is opaque instead of Acrylic.

## Quickstart

Windows (PowerShell 5.1 or 7+):

```
irm https://raw.githubusercontent.com/hrn-rs/hrn-desk/main/install.ps1 | iex
```

Linux x86_64 and macOS on Apple silicon:

```
curl -fsSL https://raw.githubusercontent.com/hrn-rs/hrn-desk/main/install.sh | sh
```

Both download the release archive for your platform, check it against the release's
`SHA256SUMS.txt` and print `hrn-desk --version`. `hrn-desk` lands next to `hrn`: in
`%LOCALAPPDATA%\hrn\bin` (added to the User PATH) or `~/.local/bin`. Set `HRN_DESK_VERSION` (for
example `v0.1.4`) to pin a release, `HRN_DESK_INSTALL_DIR` for another directory and
`HRN_DESK_NO_MODIFY_PATH=1` to keep the PATH unchanged. Archives are named
`hrn-desk-<target>.zip` / `.tar.gz`, the same scheme as `hrn`.

Package managers: [hrn-rs/homebrew-tap](https://github.com/hrn-rs/homebrew-tap) (macOS, Linux)
and [hrn-rs/scoop-bucket](https://github.com/hrn-rs/scoop-bucket) (Windows).

```bash
brew install hrn-rs/tap/hrn-desk
```

```powershell
scoop bucket add hrn-rs https://github.com/hrn-rs/scoop-bucket
scoop install hrn-desk
```

Scoop also adds the Start Menu shortcut `hrn desk`. Upgrade with `brew upgrade hrn-desk` or
`scoop update hrn-desk`.

install.ps1 and install.sh also add a launcher: `hrn desk.lnk` in the Start Menu on Windows (icon from the
exe, rewritten on every reinstall), and `~/.local/share/applications/hrn-desk.desktop` with a
256px icon in `~/.local/share/icons/hicolor` on Linux. Skip it with `HRN_DESK_NO_SHORTCUT=1`, or
with `-NoShortcut` / `--no-shortcut` when you run the script from a file
(`curl ... | sh -s -- --no-shortcut`).

When no daemon is running, the desk starts `hrn daemon` in the background at launch (Settings >
Connection > Auto-start local daemon, on by default). It looks for `hrn` on `PATH`, then in
`~/.cargo/bin`, `%LOCALAPPDATA%\hrn\bin` and `~/.local/bin`. The daemon keeps running after the
desk closes. If it stops later, the desk shows a Start hrn daemon button; without an `hrn`
binary it shows the install commands instead. The desk never starts a daemon with `--mock`,
`--read-only`, `--addr` / `HRN_DESK_ADDR` or `--run-file`.

On Linux the binary needs the X11/Wayland, xkbcommon, fontconfig and Vulkan runtime libraries your
desktop already ships. Other platforms: build from source below.

## Transport to the daemon

- Discovery: `run.json` in `%LOCALAPPDATA%\harness` (then `$XDG_DATA_HOME/harness`,
  `~/.local/share/harness`), per profile with `--profile`, the same lookup `hrn` uses.
- State: one global mux SSE stream plus per-tab typed event streams resumed with `after_seq`. A
  daemon with `mux_events_replay` resumes the mux stream from the last seq and asks for a snapshot
  refetch with `event: resync`; an older one gets a fresh snapshot on every reconnect.
- Errors: a daemon with `typed_errors` sends `{"error", "code"}`, shown as the message plus status
  and code; an older one's raw body is shown as before.
- Terminal: `/v1/mux/panes/{id}/ws`, a vt100 snapshot frame followed by raw PTY output, painted with
  `alacritty_terminal` on the GPUI glyph atlas. `--read-only` never resizes a pane and drops all
  input locally.

## Transcript

The default view of every tab with history. Turns come from, in order:

1. typed `tab_events` of structured tabs (ACP and `-p` drivers),
2. the agent's own session log at the tab's `transcript_path` (Antigravity `transcript_full.jsonl`
   or a Claude Code project JSONL), tailed from disk, so PTY tabs get the same rendering,
3. the flat `chat_history`.

Rendered: markdown, thinking blocks, tool cards with status and duration, file edits as diffs,
plans, and artifacts (fetched lazily, truncated bodies behind "Open full"). The composer shows
the model and context window usage of the selected tab.
Ask forms and tool approvals render as cards inside the tab that raised them and are answered in
place; requests from other tabs surface in the Inbox instead. Only the last 3 MiB of a session log
are read on attach.

`cargo run --release -p hrn-desk-core --example transcript_dump -- <path.jsonl>` prints what the
parser makes of a log.

## Fleet control

Everything `hrn mux` exposes is reachable from the sidebar menus and the palette:

- workspaces: new (Ctrl+Shift+N), rename, close, new tab inside, spawn / resume / open the
  workspace's sub-director;
- tabs: new (Ctrl+T) with one of five drivers (Claude, AGY, Codex, HRN, Shell) and, under
  Advanced, the transport (Auto, PTY, Structured) when the daemon offers it; stop, rename (F2),
  restart (agents resume their session), switch transcript and terminal, close;
- prune exited tabs.

Ctrl+K opens a palette over tabs, workspaces and commands, ranked by fuzzy match.

## Settings

Ctrl+, opens Settings:

- General: default driver and approval mode for new tabs, a default model per driver, Director
  and sub-director driver and model, notifications. Fleet values go through the daemon
  (`PUT /v1/mux/config`); the approval mode is written to `[tools] approval_mode` of the hrn
  config, keeping comments and a `.bak` copy.
- Appearance: Dark, Light or System theme (System follows the Windows app theme), glass tint
  and gradient strength, saved to `%APPDATA%\hrn-desk\prefs.toml`.
- Connection: daemon address, version, protocol, capabilities, hrn binary and config paths.
- Remote: the phone listener and pairing, see below.
- Updates: hrn-desk and hrn daemon versions, see below.

## Updates

Once a day hrn-desk asks `api.github.com` for the latest hrn-rs/hrn-desk release (with the
cached ETag, so an unchanged answer costs no rate limit) and shows a small pill in the title bar
when a newer one exists; its cross hides that version. Nothing identifying is sent. Turn it off
with the Settings switch (`[update] auto_check = false` in `prefs.toml`) or `HRN_NO_UPDATE_CHECK=1`;
Check now still works. The answer is cached in `%APPDATA%\hrn-desk\update-check.json`.

Update & Restart (standalone installs only) downloads the release archive and
`SHA256SUMS.txt` over https from GitHub hosts only, refuses the archive unless its SHA-256
matches, extracts only the `hrn-desk` binary, swaps it in through `hrn-desk.exe.old` and
reopens the desk without taking focus. Scoop, Homebrew and WinGet installs show the package
manager's command instead.

With hrn 0.1.5 or newer, the same section shows the daemon's own update state
(`GET /v1/update`). Stage update asks the daemon to download and verify `hrn.exe.new` next to its
binary; the running daemon and its tabs are not touched.

## Phone companion

<table>
  <tr>
    <td width="62%"><img src="docs/assets/hrn_desk_remote.png" alt="Settings, Remote: pairing QR"></td>
    <td><a href="https://github.com/hrn-rs/hrn-mobile"><img src="docs/assets/hrn_mobile_dark.png" width="150" alt="hrn-mobile, dark"></a></td>
    <td><a href="https://github.com/hrn-rs/hrn-mobile"><img src="docs/assets/hrn_mobile_light.png" width="150" alt="hrn-mobile, light"></a></td>
  </tr>
</table>

Settings > Remote turns on the daemon's phone listener and pairs phones with it:

- Network: Tailscale, Local network or This computer (loopback). An optional public URL covers
  a reverse proxy or tunnel.
- Pair a phone shows a QR code and a link with a one-time code that expires after a few minutes.
  The code rides in the URL fragment (`#pair=`), so it does not reach proxy logs.
- Each phone gets its own device token. Paired phones are listed below the QR and can be
  disconnected one by one or all at once.
- Download Android app opens the [hrn-mobile](https://github.com/hrn-rs/hrn-mobile) releases: a
  native Flutter client for Android, and an unsigned `.ipa` for iPhone sideloading. Without it,
  open the pairing link in Safari, then Share, Add to Home Screen to use the daemon's PWA.

## Window

On Windows 11 22H2+ the window uses the Acrylic system backdrop. When the system does not blur
(remote desktop, older Windows) the base turns opaque, so nothing behind the window is readable;
gpui-hrn re-checks the session type when the window is activated.

## Keys

| Key | Action |
| --- | --- |
| Ctrl+K | palette: tabs, workspaces, commands |
| Ctrl+, | settings |
| Ctrl+T / Ctrl+Shift+N | new tab / new workspace |
| j / k, Up / Down | next / previous tab |
| Alt+1..9 | jump to workspace |
| Ctrl+` | toggle terminal for PTY tabs |
| Enter / i | focus composer; Enter sends, Ctrl+Enter sends to the parent, Shift+Enter newline |
| Y / A / N | approve once / always / deny |
| B | toggle blur |
| Esc | close palette, settings or composer |
| Ctrl+Shift+C / V | copy / paste in the terminal |

Text inputs (composer, palette, form fields) support selection and undo: Ctrl+A, Ctrl+C / X / V,
Ctrl+Z, Ctrl+Y or Ctrl+Shift+Z, Ctrl+Left / Right and Ctrl+Backspace / Delete by word, Shift with
arrows, Home and End to select. Chords are matched by key position, so they work the same on
Russian and other non-Latin layouts; typed text keeps the active layout.

## Requirements

- Windows 10 or 11 (Acrylic needs Windows 11 22H2+). CI also builds and tests on Linux; Windows is
  the supported desktop target.
- Rust 1.97 or newer to build from source.
- A running `hrn` daemon for live use; `--mock` needs nothing.

## Build from source

```
cargo build --release -p hrn-desk-app
target\release\hrn-desk.exe                 # live daemon from run.json
target\release\hrn-desk.exe --read-only     # live, never writes to the daemon
target\release\hrn-desk.exe --mock          # offline demo fleet, writes only to a temp dir
```

| Flag | Effect |
| --- | --- |
| `--mock` | built-in demo fleet, config and prefs in a per-instance temp sandbox |
| `--read-only` | no writes, no pane resizes, input dropped locally |
| `--profile NAME` | daemon profile (`HRN_PROFILE` layout) |
| `--no-activate` | open behind the foreground window without taking focus |
| `--hidden` | never show the window (implies `--no-activate`); for headless checks with `GPUI_FRAME_DUMP` |
| `--no-blur` | start with blur off |
| `--theme dark\|light\|system` | theme for this run, overriding the saved one |
| `--select TAB` | select a tab by id or title fragment |
| `--view feed\|terminal` | initial view of the selected tab |
| `--window X,Y,W,H` | window bounds |
| `--smoke SECONDS [--smoke-report PATH]` | read-only run that writes a JSON report and exits |
| `--version` | print the version and exit |

## Layout

- `crates/hrn-desk-core`: wire types for both daemon generations, discovery, loopback HTTP + SSE
  client, PTY WebSocket, normalized store and Inbox projection, transcript parsers, settings files.
- `crates/hrn-desk-term`: terminal grid on the GPUI glyph atlas, monochrome palette, IME input.
- `crates/hrn-desk-app`: the `hrn-desk` binary.

## gpui dependency

`gpui` is a git dependency on a `hrn-rs/gpui-hrn` tag pinned in `Cargo.toml`. To build against a
sibling checkout without touching `Cargo.lock`, create `.cargo/config.toml` (git-ignored):

```toml
paths = ["../gpui-hrn"]
```

The checkout must match the pinned tag's version and dependency set; cargo warns when it does
not. Cargo still loads the git source once, so run `cargo fetch` online before working offline.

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

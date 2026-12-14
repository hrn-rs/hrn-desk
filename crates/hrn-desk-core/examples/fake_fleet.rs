//! A synthetic daemon for performance runs: N structured tabs with long histories, an
//! optional tab that keeps streaming, and PTY tabs whose panes print continuously.
//!
//! ```text
//! cargo run --release -p hrn-desk-core --example fake_fleet -- --tabs 40 --turns 200 \
//!     --live 0 --rate 60 --pty 1 --pty-rate 200000
//! hrn-desk --addr <printed addr> (HRN_DESK_TOKEN=perf)
//! ```
//!
//! Synthetic data only; it never touches a real daemon or the user's files.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

const TOKEN: &str = "perf";

#[derive(Clone)]
struct Cfg {
    tabs: usize,
    turns: usize,
    live: Option<usize>,
    rate: u64,
    pty: usize,
    pty_rate: u64,
}

fn parse() -> Cfg {
    let mut cfg = Cfg {
        tabs: 40,
        turns: 200,
        live: None,
        rate: 60,
        pty: 0,
        pty_rate: 200_000,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut num = || it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        match arg.as_str() {
            "--tabs" => cfg.tabs = num() as usize,
            "--turns" => cfg.turns = num() as usize,
            "--live" => cfg.live = Some(num() as usize),
            "--rate" => cfg.rate = num().max(1),
            "--pty" => cfg.pty = num() as usize,
            "--pty-rate" => cfg.pty_rate = num().max(1),
            other => panic!("unknown argument {other}"),
        }
    }
    cfg
}

fn tab_id(i: usize) -> String {
    format!("tab{i:03}")
}

fn tab_json(cfg: &Cfg, i: usize) -> serde_json::Value {
    if i >= cfg.tabs {
        let p = i - cfg.tabs;
        return json!({
            "id": format!("pty{p:02}"), "index": i, "workspace_id": "ws0",
            "title": format!("shell {p}"), "driver": "shell", "pane_id": format!("pane{p:02}"),
            "status": "working", "cols": 160, "rows": 48,
        });
    }
    let live = cfg.live == Some(i);
    json!({
        "id": tab_id(i), "index": i, "workspace_id": format!("ws{}", i % 4),
        "title": format!("session {i}"), "driver": "hrn",
        "transport": {"kind": "structured", "protocol": "hrn_acp"},
        "status": if live { "working" } else { "idle" },
        "model": "synthetic-1",
        "last_seq": history_len(cfg),
        "capabilities": {"structured": true, "ask_form": true},
    })
}

const EVENTS_PER_TURN: usize = 6;

fn history_len(cfg: &Cfg) -> usize {
    cfg.turns * EVENTS_PER_TURN
}

fn paragraph(t: usize) -> String {
    let mut s = format!("## Step {t}\n\nThe change touches `store.rs` and `feed.rs`. ");
    for k in 0..12 {
        s.push_str(&format!(
            "Line {k} of the synthetic answer explains a detail in plain words. "
        ));
    }
    s.push_str("\n\n```rust\nfn example(x: u64) -> u64 {\n    x.wrapping_mul(31) ^ 0x5bd1e995\n}\n```\n\n- one\n- two\n- three\n");
    s
}

fn history_event(tab: &str, seq: usize) -> serde_json::Value {
    let t = (seq - 1) / EVENTS_PER_TURN;
    let turn = format!("turn{t}");
    let call = format!("call{t}");
    let event = match (seq - 1) % EVENTS_PER_TURN {
        0 => {
            json!({"type": "turn_start", "turn_id": turn, "user_text": format!("Please do step {t} of the plan")})
        }
        1 => {
            json!({"type": "tool_start", "call_id": call, "name": "Bash", "arguments": "{\"command\":\"cargo test -p core\"}"})
        }
        2 => {
            json!({"type": "tool_done", "call_id": call, "name": "Bash", "output": "test result: ok. 120 passed\n".repeat(40), "duration_ms": 1200, "exit_code": 0})
        }
        3 => {
            json!({"type": "thinking_delta", "delta": "Considering the tail of the plan and what the tests showed. ".repeat(8)})
        }
        4 => json!({"type": "assistant_message", "text": paragraph(t)}),
        _ => {
            json!({"type": "turn_done", "turn_id": turn, "model": "synthetic-1", "text": "", "usage": {"prompt_tokens": 1000, "completion_tokens": 200}})
        }
    };
    json!({"tab_id": tab, "seq": seq, "generation": 1, "timestamp_ms": 1_700_000_000_000u64 + seq as u64,
           "turn_id": format!("turn{t}"), "step_id": format!("s{t}"), "event": event})
}

fn frame(v: &serde_json::Value) -> String {
    format!("event: tab\ndata: {v}\n\n")
}

fn respond_json(sock: &mut TcpStream, body: &serde_json::Value) {
    let body = body.to_string();
    let _ = write!(
        sock,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn sse_head(sock: &mut TcpStream) -> bool {
    sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: connected\n\n")
        .is_ok()
}

/// Keepalive comments until the client goes away.
fn hold(sock: &mut TcpStream) {
    while sock.write_all(b": ping\n\n").is_ok() {
        std::thread::sleep(Duration::from_secs(15));
    }
}

fn serve(mut sock: TcpStream, cfg: &Cfg) {
    let mut peek = [0u8; 96];
    let n = sock.peek(&mut peek).unwrap_or(0);
    let head = String::from_utf8_lossy(&peek[..n]).into_owned();
    if head.contains("/ws") {
        serve_pane(sock, cfg);
        return;
    }
    let mut reader = BufReader::new(sock.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut authorized = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if header.to_ascii_lowercase().starts_with("authorization:") {
            authorized = header.trim_end().ends_with(&format!("Bearer {TOKEN}"));
        }
    }
    if !authorized {
        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
        return;
    }
    let all = cfg.tabs + cfg.pty;
    match path.as_str() {
        "/v1/health" => respond_json(
            &mut sock,
            &json!({"status": "ok", "pid": std::process::id(), "version": "0.0.0-perf",
                    "capabilities": ["tab_events_sse", "tool_status", "tool_duration"]}),
        ),
        "/v1/mux/workspaces" => respond_json(
            &mut sock,
            &json!((0..4).map(|w| json!({"id": format!("ws{w}"), "index": w, "name": format!("workspace {w}")})).collect::<Vec<_>>()),
        ),
        "/v1/mux/tabs" => respond_json(
            &mut sock,
            &json!((0..all).map(|i| tab_json(cfg, i)).collect::<Vec<_>>()),
        ),
        "/v1/mux/config" => respond_json(&mut sock, &json!({})),
        "/v1/mux/events" => {
            if sse_head(&mut sock) {
                hold(&mut sock);
            }
        }
        p if p.starts_with("/v1/mux/tabs/") && p.contains("/events") => {
            let rest = &p["/v1/mux/tabs/".len()..];
            let id = rest.split('/').next().unwrap_or_default().to_owned();
            let after: usize = p
                .rsplit("after_seq=")
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if !sse_head(&mut sock) {
                return;
            }
            let mut batch = String::new();
            for seq in after + 1..=history_len(cfg) {
                batch.push_str(&frame(&history_event(&id, seq)));
            }
            if sock.write_all(batch.as_bytes()).is_err() {
                return;
            }
            let index = id.trim_start_matches("tab").parse::<usize>().ok();
            if index.is_some() && index == cfg.live {
                stream_live(&mut sock, &id, cfg, history_len(cfg).max(after));
            } else {
                hold(&mut sock);
            }
        }
        p if p.starts_with("/v1/mux/tabs/") => {
            let id = &p["/v1/mux/tabs/".len()..];
            match (0..all).map(|i| tab_json(cfg, i)).find(|t| t["id"] == id) {
                Some(tab) => respond_json(&mut sock, &tab),
                None => {
                    let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
                }
            }
        }
        _ => {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
        }
    }
}

/// New turns forever: `rate` text deltas per second, a turn every 400 deltas.
fn stream_live(sock: &mut TcpStream, tab: &str, cfg: &Cfg, mut seq: usize) {
    let tick = Duration::from_secs_f64(1.0 / cfg.rate as f64);
    let mut n = 0u64;
    let started = Instant::now();
    loop {
        let t = 100_000 + (n / 400) as usize;
        let turn = format!("turn{t}");
        let (event, persisted) = match n % 400 {
            0 => (
                json!({"type": "turn_start", "turn_id": turn, "user_text": "keep going"}),
                true,
            ),
            399 => (
                json!({"type": "turn_done", "turn_id": turn, "model": "synthetic-1", "text": ""}),
                true,
            ),
            k => (
                json!({"type": "text_delta", "delta": format!("word{k} ")}),
                false,
            ),
        };
        if persisted {
            seq += 1;
        }
        let env = json!({"tab_id": tab, "seq": if persisted { seq } else { 0 }, "generation": 1,
                         "timestamp_ms": 1_800_000_000_000u64 + n, "turn_id": turn, "step_id": format!("s{t}"),
                         "event": event});
        if sock.write_all(frame(&env).as_bytes()).is_err() {
            return;
        }
        n += 1;
        let due = started + tick * n as u32;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

fn serve_pane(sock: TcpStream, cfg: &Cfg) {
    let Ok(mut ws) = tungstenite::accept(sock) else {
        return;
    };
    let _ = ws.send(tungstenite::Message::Binary(
        b"\x1b[2J\x1b[Hsynthetic pane\r\n".to_vec().into(),
    ));
    let chunk_every = Duration::from_millis(10);
    let per_chunk = (cfg.pty_rate / 100).max(64) as usize;
    let mut line = 0u64;
    loop {
        let mut out = Vec::with_capacity(per_chunk + 128);
        while out.len() < per_chunk {
            line += 1;
            let color = 31 + (line % 7);
            out.extend_from_slice(
                format!("\x1b[{color}m{line:>8}\x1b[0m compiling crate-{} v0.{}.0 (synthetic build output line)\r\n", line % 97, line % 13)
                    .as_bytes(),
            );
        }
        if ws.send(tungstenite::Message::Binary(out.into())).is_err() {
            return;
        }
        std::thread::sleep(chunk_every);
    }
}

fn main() {
    let cfg = Arc::new(parse());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    println!("{}", listener.local_addr().expect("addr"));
    let _ = std::io::stdout().flush();
    for sock in listener.incoming().flatten() {
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            let mut sock = sock;
            serve(sock.try_clone().unwrap(), &cfg);
            let mut buf = [0u8; 256];
            while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
        });
    }
}

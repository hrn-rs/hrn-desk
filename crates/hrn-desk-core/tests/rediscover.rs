//! A daemon that restarts on another port with another token: the client follows run.json,
//! resumes tab streams from the last seq and attaches panes again.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hrn_desk_core::endpoint::EndpointSource;
use hrn_desk_core::pane_ws::{PaneEvent, attach_pane};
use hrn_desk_core::streams::{spawn_mux_stream, spawn_tab_stream};
use hrn_desk_core::{Client, CoreMsg, Emit};

struct FakeDaemon {
    addr: String,
    stop: Arc<AtomicBool>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
    after_seqs: Arc<Mutex<Vec<u64>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone)]
struct Script {
    token: &'static str,
    version: &'static str,
    last_seq: u64,
    pane_text: &'static str,
}

impl FakeDaemon {
    fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let sockets = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let after_seqs = Arc::new(Mutex::new(Vec::new()));
        let thread = {
            let (stop, sockets, after_seqs) = (stop.clone(), sockets.clone(), after_seqs.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((sock, _)) => {
                            sock.set_nonblocking(false).unwrap();
                            sockets.lock().unwrap().push(sock.try_clone().unwrap());
                            let (script, after_seqs) = (script.clone(), after_seqs.clone());
                            std::thread::spawn(move || serve(sock, &script, &after_seqs));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })
        };
        Self {
            addr,
            stop,
            sockets,
            after_seqs,
            thread: Some(thread),
        }
    }

    /// Stops listening and drops every open connection, like a daemon that exits.
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        for sock in self.sockets.lock().unwrap().drain(..) {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn tab_frame(seq: u64) -> String {
    format!(
        "id: {seq}\nevent: tab\ndata: {{\"tab_id\":\"t\",\"seq\":{seq},\"generation\":1,\"event\":{{\"type\":\"tool_start\",\"call_id\":\"c{seq}\",\"name\":\"Read\"}}}}\n\n"
    )
}

fn serve(sock: TcpStream, script: &Script, after_seqs: &Mutex<Vec<u64>>) {
    let mut peek = [0u8; 64];
    let n = sock.peek(&mut peek).unwrap_or(0);
    if String::from_utf8_lossy(&peek[..n]).contains("/ws") {
        serve_pane(sock, script);
        return;
    }
    let mut reader = BufReader::new(sock.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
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
            authorized = header
                .trim_end()
                .ends_with(&format!("Bearer {}", script.token));
        }
    }
    let mut sock = sock;
    if !authorized {
        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
        return;
    }
    let json = |body: String| {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let sse = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: connected\n\n";
    let reply = match path.as_str() {
        "/v1/health" => json(format!(
            r#"{{"status":"ok","pid":1,"version":"{}","capabilities":[]}}"#,
            script.version
        )),
        "/v1/mux/workspaces" | "/v1/mux/tabs" => json("[]".into()),
        "/v1/mux/config" => json("{}".into()),
        "/v1/mux/events" => sse.to_owned(),
        "/v1/mux/tabs/t" => json(format!(
            r#"{{"id":"t","title":"t","driver":"hrn","status":"working","last_seq":{}}}"#,
            script.last_seq
        )),
        p if p.starts_with("/v1/mux/tabs/t/events?after_seq=") => {
            let after: u64 = p.rsplit('=').next().unwrap().parse().unwrap();
            after_seqs.lock().unwrap().push(after);
            let frames: String = (after + 1..=script.last_seq).map(tab_frame).collect();
            format!("{sse}{frames}")
        }
        _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned(),
    };
    let _ = sock.write_all(reply.as_bytes());
    // Streams stay open until the daemon shuts down.
    let mut buf = [0u8; 256];
    while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
}

// The handshake callback's error type is tungstenite's.
#[allow(clippy::result_large_err)]
fn serve_pane(sock: TcpStream, script: &Script) {
    let token = script.token;
    let check = |req: &tungstenite::handshake::server::Request,
                 resp: tungstenite::handshake::server::Response| {
        let ok = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            == Some(&format!("Bearer {token}"));
        if ok {
            Ok(resp)
        } else {
            let mut err = tungstenite::handshake::server::ErrorResponse::new(None);
            *err.status_mut() = tungstenite::http::StatusCode::UNAUTHORIZED;
            Err(err)
        }
    };
    let Ok(mut ws) = tungstenite::accept_hdr(sock, check) else {
        return;
    };
    let _ = ws.send(tungstenite::Message::Binary(
        script.pane_text.as_bytes().to_vec().into(),
    ));
    while ws.read().is_ok() {}
}

fn write_run(path: &Path, addr: &str, token: &str, pid: u32) {
    let tmp = path.with_extension("tmp");
    std::fs::write(
        &tmp,
        serde_json::json!({"pid": pid, "addr": addr, "token": token}).to_string(),
    )
    .unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("hrn-desk-rediscover-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn recv_until<T>(rx: &Receiver<T>, what: &str, mut pick: impl FnMut(&T) -> bool) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(msg) if pick(&msg) => return msg,
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

#[test]
fn client_follows_run_file_to_a_restarted_daemon() {
    let dir = scratch_dir("restart");
    let run_path = dir.join("run.json");
    let mut first = FakeDaemon::start(Script {
        token: "old-token",
        version: "first",
        last_seq: 3,
        pane_text: "first-pane",
    });
    write_run(&run_path, &first.addr, "old-token", 100);

    let (client, err) = Client::discover(EndpointSource::RunFile(run_path.clone()), true);
    assert!(err.is_none());
    let (tx, rx) = mpsc::channel::<CoreMsg>();
    let tx = Mutex::new(tx);
    let emit: Emit = Arc::new(move |msg| {
        let _ = tx.lock().unwrap().send(msg);
    });
    let mux = spawn_mux_stream(client.clone(), emit.clone());
    let tab = spawn_tab_stream(client.clone(), "t".into(), 0, 0, emit);
    let (pane_tx, pane_rx) = mpsc::channel::<PaneEvent>();
    let pane_tx = Mutex::new(pane_tx);
    let pane = attach_pane(&client, "p", move |event| {
        let _ = pane_tx.lock().unwrap().send(event);
    });

    let first_addr = first.addr.clone();
    let mut seqs = Vec::new();
    // The tab stream does not wait for the mux stream, so its replay may come first.
    recv_until(&rx, "first connect", |m| match m {
        CoreMsg::TabEvents { events, .. } => {
            seqs.extend(events.iter().map(|e| e.seq));
            false
        }
        CoreMsg::Connected { addr, health, .. } => *addr == first_addr && health.version == "first",
        _ => false,
    });
    while seqs.len() < 3 {
        if let CoreMsg::TabEvents { events, .. } =
            recv_until(&rx, "replay", |m| matches!(m, CoreMsg::TabEvents { .. }))
        {
            seqs.extend(events.iter().map(|e| e.seq));
        }
    }
    assert_eq!(seqs, vec![1, 2, 3]);
    recv_until(
        &pane_rx,
        "first pane output",
        |e| matches!(e, PaneEvent::Output(b) if b == b"first-pane"),
    );

    first.shutdown();
    recv_until(&rx, "reconnecting", |m| {
        matches!(m, CoreMsg::Reconnecting(_))
    });
    let second = FakeDaemon::start(Script {
        token: "new-token",
        version: "second",
        last_seq: 4,
        pane_text: "second-pane",
    });
    write_run(&run_path, &second.addr, "new-token", 200);

    let second_addr = second.addr.clone();
    let mut resumed = Vec::new();
    recv_until(&rx, "second connect", |m| match m {
        CoreMsg::TabEvents { events, .. } => {
            resumed.extend(events.iter().map(|e| e.seq));
            false
        }
        CoreMsg::Connected { addr, health, .. } => {
            *addr == second_addr && health.version == "second"
        }
        _ => false,
    });
    if resumed.is_empty()
        && let CoreMsg::TabEvents { events, .. } = recv_until(&rx, "resumed events", |m| {
            matches!(m, CoreMsg::TabEvents { .. })
        })
    {
        resumed.extend(events.iter().map(|e| e.seq));
    }
    assert_eq!(resumed, vec![4]);
    assert_eq!(*second.after_seqs.lock().unwrap(), vec![3]);
    assert_eq!(client.endpoint().unwrap().token, "new-token");

    recv_until(&pane_rx, "pane reattach", |e| {
        matches!(e, PaneEvent::Reattaching)
    });
    recv_until(
        &pane_rx,
        "second pane output",
        |e| matches!(e, PaneEvent::Output(b) if b == b"second-pane"),
    );

    mux.cancel();
    tab.cancel();
    pane.handle.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A daemon that came back with a wiped data dir numbers the same tab from seq 1 again.
#[test]
fn tab_stream_starts_over_when_the_new_daemon_has_a_shorter_history() {
    let dir = scratch_dir("wiped");
    let run_path = dir.join("run.json");
    let mut first = FakeDaemon::start(Script {
        token: "old-token",
        version: "first",
        last_seq: 5,
        pane_text: "",
    });
    write_run(&run_path, &first.addr, "old-token", 100);
    let (client, err) = Client::discover(EndpointSource::RunFile(run_path.clone()), true);
    assert!(err.is_none());
    let (tx, rx) = mpsc::channel::<CoreMsg>();
    let tx = Mutex::new(tx);
    let emit: Emit = Arc::new(move |msg| {
        let _ = tx.lock().unwrap().send(msg);
    });
    let tab = spawn_tab_stream(client.clone(), "t".into(), 0, 0, emit);
    let mut seqs = Vec::new();
    while seqs.len() < 5 {
        if let CoreMsg::TabEvents { events, .. } =
            recv_until(&rx, "replay", |m| matches!(m, CoreMsg::TabEvents { .. }))
        {
            seqs.extend(events.iter().map(|e| e.seq));
        }
    }

    first.shutdown();
    let second = FakeDaemon::start(Script {
        token: "new-token",
        version: "second",
        last_seq: 2,
        pane_text: "",
    });
    write_run(&run_path, &second.addr, "new-token", 200);
    // The stream only re-reads the run file through the mux stream's rediscovery.
    let deadline = Instant::now() + Duration::from_secs(15);
    while client.endpoint().unwrap().token != "new-token" {
        assert!(Instant::now() < deadline, "run file never followed");
        client.rediscover();
        std::thread::sleep(Duration::from_millis(20));
    }

    recv_until(
        &rx,
        "history reset",
        |m| matches!(m, CoreMsg::TabHistoryReset { tab_id } if tab_id == "t"),
    );
    let mut fresh = Vec::new();
    while fresh.len() < 2 {
        if let CoreMsg::TabEvents { events, .. } = recv_until(&rx, "fresh history", |m| {
            matches!(m, CoreMsg::TabEvents { .. })
        }) {
            fresh.extend(events.iter().map(|e| e.seq));
        }
    }
    assert_eq!(fresh, vec![1, 2]);
    assert_eq!(*second.after_seqs.lock().unwrap(), vec![0]);

    tab.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pinned_client_never_reads_the_run_file() {
    let dir = scratch_dir("pinned");
    let run_path = dir.join("run.json");
    write_run(&run_path, "127.0.0.1:2", "t", 1);
    let run = serde_json::from_str(&std::fs::read_to_string(&run_path).unwrap()).unwrap();
    let client = Client::new(&run, true);
    write_run(&run_path, "127.0.0.1:3", "u", 2);
    assert_eq!(client.rediscover(), hrn_desk_core::endpoint::Decision::Keep);
    assert_eq!(client.endpoint().unwrap().addr, "127.0.0.1:2");
    let _ = std::fs::remove_dir_all(&dir);
}

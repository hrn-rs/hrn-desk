//! Background threads that keep the store fed: the global mux SSE stream (with snapshot
//! refetch on every reconnect) and per-tab typed event streams resumed by `after_seq`.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::client::{ArtifactBody, Client};
use crate::endpoint::Decision;
use crate::http::{self, SseEvent};
use crate::protocol::{
    CAP_MUX_EVENTS_REPLAY, HealthDto, MuxEventEnvelope, TabDto, TabEventEnvelope, WorkspaceDto,
};
use crate::store::Turn;
use crate::transcript::TranscriptTail;

#[derive(Clone, Debug)]
pub enum RemoteMsg {
    Status(Result<crate::remote::RemoteStatusDto, String>),
    Devices(Result<Vec<crate::remote::DeviceInfo>, String>),
    Pairing(Result<crate::remote::PairingDto, String>),
    /// A revoke or config change finished; `None` on success.
    Done {
        label: String,
        error: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub enum CoreMsg {
    Connected {
        addr: String,
        protocol_version: u32,
        health: HealthDto,
    },
    /// Never reached the daemon yet.
    Disconnected(String),
    /// Was connected; retrying, possibly at a new endpoint from the run file.
    Reconnecting(String),
    Snapshot {
        workspaces: Vec<WorkspaceDto>,
        tabs: Vec<TabDto>,
    },
    Mux(Box<MuxEventEnvelope>),
    /// `GET /v1/mux/config` as the daemon sent it; the desk patches and returns it on save.
    Config(Box<serde_json::Value>),
    /// What `PUT /v1/mux/config` and the approval-mode write came back with.
    SettingsSaved {
        config: Option<Box<serde_json::Value>>,
        error: Option<String>,
    },
    /// Answer to a `/v1/remote*` call made for Settings -> Remote.
    Remote(RemoteMsg),
    TabEvents {
        tab_id: String,
        events: Vec<TabEventEnvelope>,
        /// [`StreamHandle::id`] of the stream that read them.
        stream: usize,
    },
    TabStreamClosed {
        tab_id: String,
        error: Option<String>,
    },
    /// The daemon's history for this tab is shorter than what the desk holds; events from
    /// seq 1 follow.
    TabHistoryReset {
        tab_id: String,
    },
    ActionDone {
        label: String,
        error: Option<String>,
    },
    MuxOpDone {
        op: Box<crate::ops::MuxOp>,
        result: Result<serde_json::Value, String>,
    },
    Artifact {
        tab_id: String,
        artifact_id: String,
        result: Result<ArtifactBody, String>,
    },
    /// A local daemon start, from launch or the Start button.
    DaemonStart(crate::autostart::Progress),
    /// Turns rebuilt from the agent's own session log.
    Transcript {
        tab_id: String,
        turns: Arc<Vec<Arc<Turn>>>,
    },
}

pub type Emit = Arc<dyn Fn(CoreMsg) + Send + Sync>;

/// Stops a background stream. Dropping the handle does not stop it.
#[derive(Clone, Default)]
pub struct StreamHandle {
    stop: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<TcpStream>>>,
}

impl StreamHandle {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.socket.lock()
            && let Some(socket) = guard.as_ref()
        {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// `cancel` shuts this socket down, waking a thread blocked reading it.
    pub(crate) fn watch_socket(&self, socket: &TcpStream) {
        if let Ok(mut guard) = self.socket.lock() {
            *guard = socket.try_clone().ok();
        }
        if self.is_cancelled() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Same for every clone of one handle, different between handles.
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.stop) as usize
    }
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((250u64 << attempt.min(5)).min(5_000))
}

fn sleep_unless_cancelled(handle: &StreamHandle, duration: Duration) {
    sleep_until(handle, duration, || false);
}

/// Sleeps in short steps until `duration` passes, the handle is cancelled or `wake` holds.
fn sleep_until(handle: &StreamHandle, duration: Duration, wake: impl Fn() -> bool) {
    let step = Duration::from_millis(50);
    let mut left = duration;
    while !handle.is_cancelled() && !left.is_zero() && !wake() {
        let d = left.min(step);
        std::thread::sleep(d);
        left -= d;
    }
}

/// Waits out a retry delay, cut short when the client switched to another daemon.
pub fn wait_for_retry(handle: &StreamHandle, client: &Client, generation: u64, delay: Duration) {
    sleep_until(handle, delay, || client.generation() != generation);
}

/// Health check, snapshot, then the mux event stream; repeats on any failure. Every failure
/// re-reads the run file, so a daemon that came back on another port or token is followed.
pub fn spawn_mux_stream(client: Client, emit: Emit) -> StreamHandle {
    let handle = StreamHandle::default();
    let thread_handle = handle.clone();
    std::thread::Builder::new()
        .name("hrn-desk-mux".into())
        .spawn(move || {
            let mut attempt = 0;
            let mut was_live = false;
            let mut cursor = None;
            while !thread_handle.is_cancelled() {
                let mut live = false;
                let err = connect_once(&client, &emit, &thread_handle, &mut live, &mut cursor);
                if thread_handle.is_cancelled() {
                    break;
                }
                if live {
                    attempt = 0;
                    was_live = true;
                }
                let msg = match client.rediscover() {
                    Decision::Switch(ep) => {
                        attempt = 0;
                        format!("{err}; daemon is now at {}", ep.addr)
                    }
                    Decision::Keep | Decision::Unavailable(_) => {
                        attempt += 1;
                        err
                    }
                };
                emit(if was_live {
                    CoreMsg::Reconnecting(msg)
                } else {
                    CoreMsg::Disconnected(msg)
                });
                if attempt > 0 {
                    // A daemon the desk just started switches the endpoint and ends the wait.
                    let generation = client.generation();
                    wait_for_retry(&thread_handle, &client, generation, backoff(attempt));
                }
            }
        })
        .ok();
    handle
}

/// Where a `mux_events_replay` daemon's stream stopped: its pid and the last seq seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MuxCursor {
    pid: u32,
    seq: u64,
}

fn connect_once(
    client: &Client,
    emit: &Emit,
    handle: &StreamHandle,
    live: &mut bool,
    cursor: &mut Option<MuxCursor>,
) -> String {
    match stream_mux(client, emit, handle, live, cursor) {
        Ok(()) => "mux event stream ended".into(),
        Err(err) => err,
    }
}

fn emit_snapshot(client: &Client, emit: &Emit) -> Result<(), String> {
    let workspaces = client.workspaces().map_err(|e| e.to_string())?;
    let tabs = client.tabs().map_err(|e| e.to_string())?;
    emit(CoreMsg::Snapshot { workspaces, tabs });
    Ok(())
}

/// A daemon with `mux_events_replay` resumes the stream after the last seen seq, so a
/// reconnect to the same daemon skips the snapshot; it asks for one with `event: resync`
/// when it cannot fill the gap. Without it, every connect starts from a fresh snapshot.
fn stream_mux(
    client: &Client,
    emit: &Emit,
    handle: &StreamHandle,
    live: &mut bool,
    cursor: &mut Option<MuxCursor>,
) -> Result<(), String> {
    let ep = client.endpoint().map_err(|e| e.to_string())?;
    let health = client.health().map_err(|e| e.to_string())?;
    let pid = health.pid;
    let replay = health
        .capabilities
        .iter()
        .any(|c| c == CAP_MUX_EVENTS_REPLAY);
    *live = true;
    emit(CoreMsg::Connected {
        addr: ep.addr.clone(),
        protocol_version: ep.protocol_version,
        health,
    });
    let resume = cursor.filter(|c| replay && c.pid == pid && c.seq > 0);
    if resume.is_none() {
        *cursor = None;
        emit_snapshot(client, emit)?;
        if let Ok(config) = client.config_raw() {
            emit(CoreMsg::Config(Box::new(config)));
        }
    }
    let path = match resume {
        Some(c) => format!("/v1/mux/events?after_seq={}", c.seq),
        None => "/v1/mux/events".to_owned(),
    };
    let stream_emit = emit.clone();
    let mut failed = None;
    let result = http::stream_sse(
        &ep.addr,
        &ep.token,
        &path,
        Some(&handle.socket),
        |event: SseEvent| {
            if handle.is_cancelled() {
                return false;
            }
            if event.event.as_deref() == Some("resync") {
                if let Err(err) = emit_snapshot(client, &stream_emit) {
                    failed = Some(format!("resync: {err}"));
                    return false;
                }
                return true;
            }
            if let Ok(env) = serde_json::from_str::<MuxEventEnvelope>(&event.data) {
                if replay && env.seq > 0 {
                    *cursor = Some(MuxCursor { pid, seq: env.seq });
                }
                stream_emit(CoreMsg::Mux(Box::new(env)));
            }
            true
        },
    )
    .map_err(|e| e.to_string());
    match failed {
        Some(err) => Err(err),
        None => result,
    }
}

/// Typed events for one structured tab, replayed from `after_seq` and resumed from the last
/// seen seq on reconnect, at once when the client switched to another daemon. `known_seq`
/// is the daemon's own last seq for the tab, which tells a capped replay from a live jump.
/// Events are batched per socket read: a long replay lands in a few updates, and a live
/// event is emitted as soon as it arrives (keepalive pings hold the socket open, so nothing
/// else would flush it).
pub fn spawn_tab_stream(
    client: Client,
    tab_id: String,
    after_seq: u64,
    known_seq: u64,
    emit: Emit,
) -> StreamHandle {
    let handle = StreamHandle::default();
    let thread_handle = handle.clone();
    std::thread::Builder::new()
        .name(format!("hrn-desk-tab-{tab_id}"))
        .spawn(move || {
            let mut last_seq = after_seq;
            let mut known_seq = known_seq;
            let mut attempt = 0;
            let mut generation = client.generation();
            let mut check_history = false;
            let mut refilled_at = None;
            while !thread_handle.is_cancelled() {
                if client.generation() != generation {
                    generation = client.generation();
                    check_history = true;
                }
                if check_history && let Ok(tab) = client.tab(&tab_id) {
                    check_history = false;
                    known_seq = tab.last_seq;
                    // A daemon with a wiped data dir numbers the same tab from 1 again.
                    if known_seq < last_seq {
                        last_seq = 0;
                        refilled_at = None;
                        emit(CoreMsg::TabHistoryReset {
                            tab_id: tab_id.clone(),
                        });
                    }
                }
                let mut refill = false;
                let request_after = last_seq;
                let path = format!("/v1/mux/tabs/{tab_id}/events?after_seq={request_after}");
                let result = client.endpoint().map_err(|e| e.to_string()).and_then(|ep| {
                    http::stream_sse_batches(
                        &ep.addr,
                        &ep.token,
                        &path,
                        Some(&thread_handle.socket),
                        |events| {
                            if thread_handle.is_cancelled() {
                                return false;
                            }
                            let mut events = decode_tab_events(&events);
                            if let Some((at, cursor)) = replay_hole(&events, last_seq, known_seq)
                                && cursor > request_after
                                && refilled_at != Some(cursor)
                            {
                                events.truncate(at);
                                refilled_at = Some(cursor);
                                refill = true;
                            }
                            last_seq = events.iter().fold(last_seq, |seq, e| seq.max(e.seq));
                            if !events.is_empty() {
                                attempt = 0;
                                emit(CoreMsg::TabEvents {
                                    tab_id: tab_id.clone(),
                                    events,
                                    stream: thread_handle.id(),
                                });
                            }
                            !refill
                        },
                    )
                    .map_err(|e| e.to_string())
                });
                if thread_handle.is_cancelled() {
                    break;
                }
                if refill {
                    continue;
                }
                attempt += 1;
                emit(CoreMsg::TabStreamClosed {
                    tab_id: tab_id.clone(),
                    error: result.err(),
                });
                wait_for_retry(&thread_handle, &client, generation, backoff(attempt));
            }
        })
        .ok();
    handle
}

fn decode_tab_events(events: &[SseEvent]) -> Vec<TabEventEnvelope> {
    events
        .iter()
        .filter_map(|event| serde_json::from_str::<TabEventEnvelope>(&event.data).ok())
        .collect()
}

/// The daemon replays a capped batch and then goes live, so a backlog longer than the cap
/// arrives with its middle missing. Returns where the first such jump starts and the seq
/// the stream had reached by then.
fn replay_hole(
    events: &[TabEventEnvelope],
    mut last_seq: u64,
    known_seq: u64,
) -> Option<(usize, u64)> {
    for (at, env) in events.iter().enumerate() {
        if env.seq == 0 {
            continue;
        }
        if env.seq > last_seq + 1 && last_seq < known_seq {
            return Some((at, last_seq));
        }
        last_seq = last_seq.max(env.seq);
    }
    None
}

/// Starts a local daemon off the UI thread. With `auto`, only when the startup decision says
/// so; a start that succeeds re-reads the run file before reporting, so the mux stream
/// reconnects at once.
pub fn spawn_daemon_start(
    discovery: crate::discovery::DiscoveryEnv,
    client: Client,
    auto: Option<(crate::autostart::Mode, bool)>,
    emit: Emit,
) {
    use crate::autostart::{self, Progress};
    std::thread::Builder::new()
        .name("hrn-desk-daemon-start".into())
        .spawn(move || {
            if let Some((mode, enabled)) = auto
                && autostart::auto_start(mode, enabled, autostart::probe(&discovery)).is_err()
            {
                return;
            }
            let step_emit = emit.clone();
            let result = autostart::start_local(
                &discovery,
                &autostart::BinaryEnv::from_process(),
                &|step| step_emit(CoreMsg::DaemonStart(Progress::Step(step))),
            );
            if result.is_ok() {
                client.rediscover();
            }
            emit(CoreMsg::DaemonStart(Progress::Done(result)));
        })
        .ok();
}

/// Runs a fleet operation off the UI thread and reports the outcome.
pub fn spawn_mux_op(client: Client, op: crate::ops::MuxOp, emit: Emit) {
    std::thread::spawn(move || {
        let result = client.mux(&op).map_err(|e| e.to_string());
        emit(CoreMsg::MuxOpDone {
            op: Box::new(op),
            result,
        });
    });
}

/// Runs a blocking client call off the UI thread and reports the outcome.
pub fn spawn_action(
    label: impl Into<String>,
    emit: Emit,
    action: impl FnOnce() -> Result<(), String> + Send + 'static,
) {
    let label = label.into();
    std::thread::spawn(move || {
        let error = action().err();
        emit(CoreMsg::ActionDone { label, error });
    });
}

/// Fetches one artifact body off the UI thread, bounded by `max_bytes`.
pub fn spawn_artifact_fetch(
    client: Client,
    tab_id: String,
    artifact_id: String,
    max_bytes: usize,
    emit: Emit,
) {
    let ids = (tab_id.clone(), artifact_id.clone());
    let worker_emit = emit.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("artifact-{artifact_id}"))
        .spawn(move || {
            let result = client
                .artifact(&tab_id, &artifact_id, max_bytes)
                .map_err(|e| e.to_string());
            worker_emit(CoreMsg::Artifact {
                tab_id,
                artifact_id,
                result,
            });
        });
    if let Err(err) = spawned {
        emit(CoreMsg::Artifact {
            tab_id: ids.0,
            artifact_id: ids.1,
            result: Err(err.to_string()),
        });
    }
}

/// Follows a tab's session log on disk and emits its turns whenever it grows.
pub fn spawn_transcript_watch(tab_id: String, path: String, emit: Emit) -> StreamHandle {
    let handle = StreamHandle::default();
    let h = handle.clone();
    std::thread::Builder::new()
        .name(format!("transcript-{tab_id}"))
        .spawn(move || {
            let mut tail = TranscriptTail::new(path);
            let mut quiet = 0u32;
            while !h.is_cancelled() {
                match tail.poll() {
                    Ok(true) => {
                        quiet = 0;
                        emit(CoreMsg::Transcript {
                            tab_id: tab_id.clone(),
                            turns: Arc::new(tail.builder().turns().to_vec()),
                        });
                    }
                    Ok(false) | Err(_) => quiet = quiet.saturating_add(1),
                }
                // Fast while the agent writes, slower once the log has been still for a while.
                let wait = if quiet < 20 { 150 } else { 600 };
                sleep_unless_cancelled(&h, Duration::from_millis(wait));
            }
        })
        .expect("spawn transcript thread");
    handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::mpsc;

    #[test]
    fn transcript_watch_shares_arc_for_unchanged_turns() {
        let dir = std::env::temp_dir().join(format!(
            "hrn-desk-transcript-cow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(
            &path,
            "{\"step_index\":1,\"type\":\"USER_INPUT\",\"content\":\"one\"}\n",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel::<CoreMsg>();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.lock().unwrap().send(msg);
        });
        let handle = spawn_transcript_watch("t".into(), path.to_string_lossy().into_owned(), emit);

        let first = match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            CoreMsg::Transcript { turns, .. } => turns,
            other => panic!("unexpected msg: {other:?}"),
        };
        assert_eq!(first.len(), 1);

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(
            f,
            "{{\"step_index\":2,\"type\":\"USER_INPUT\",\"content\":\"two\"}}"
        )
        .unwrap();
        drop(f);

        let second = match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            CoreMsg::Transcript { turns, .. } => turns,
            other => panic!("unexpected msg: {other:?}"),
        };
        assert_eq!(second.len(), 2);
        assert!(
            Arc::ptr_eq(&first[0], &second[0]),
            "unchanged turn should reuse the same Arc"
        );

        handle.cancel();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tab_frame(seq: u64) -> String {
        format!(
            "id: {seq}\nevent: tab\ndata: {{\"tab_id\":\"t\",\"seq\":{seq},\"generation\":1,\"event\":{{\"type\":\"tool_start\",\"call_id\":\"c{seq}\",\"name\":\"Read\"}}}}\n\n"
        )
    }

    /// The 0.1.0 daemon streams PTY tabs as persisted events only and pings every 15s, so
    /// the connection never ends: a few events must still reach the desk right away.
    #[test]
    fn live_tab_events_arrive_while_the_stream_stays_open() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (more_tx, more_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).unwrap();
                seen.extend_from_slice(&buf[..n]);
            }
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
            let replay: String = (1..=3).map(tab_frame).collect();
            sock.write_all(format!("{head}: connected\n\n{replay}").as_bytes())
                .unwrap();
            more_rx.recv().unwrap();
            sock.write_all(tab_frame(4).as_bytes()).unwrap();
            sock.write_all(b": ping\n\n").unwrap();
            // Hold the stream open until the client hangs up.
            let _ = sock.read(&mut buf);
        });

        let run: crate::protocol::RunFile =
            serde_json::from_value(serde_json::json!({"pid": 1, "addr": addr, "token": "x"}))
                .unwrap();
        let (tx, rx) = mpsc::channel::<CoreMsg>();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.lock().unwrap().send(msg);
        });
        let handle = spawn_tab_stream(Client::new(&run, true), "t".into(), 0, 0, emit);

        let next_seqs = || match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(CoreMsg::TabEvents {
                tab_id,
                events,
                stream,
            }) => {
                assert_eq!(tab_id, "t");
                assert_eq!(stream, handle.id());
                events.iter().map(|e| e.seq).collect::<Vec<_>>()
            }
            other => panic!("expected tab events, got {other:?}"),
        };
        assert_eq!(next_seqs(), vec![1, 2, 3]);
        more_tx.send(()).unwrap();
        assert_eq!(next_seqs(), vec![4]);

        handle.cancel();
        server.join().unwrap();
    }

    /// The daemon replays at most 5000 events and then goes live, so a long backlog arrives
    /// with its middle missing: the stream has to ask again from where the replay stopped.
    #[test]
    fn a_capped_replay_is_fetched_again_from_where_it_stopped() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let after_seqs = Arc::new(Mutex::new(Vec::new()));
        let seen = after_seqs.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or_default();
                    let reply = if let Some(after) =
                        path.strip_prefix("/v1/mux/tabs/t/events?after_seq=")
                    {
                        let after: u64 = after.parse().unwrap();
                        seen.lock().unwrap().push(after);
                        // Three replayed events at most, then the live one.
                        let end = (after + 3).min(8);
                        let mut body: String = (after + 1..=end).map(tab_frame).collect();
                        if end < 8 {
                            body.push_str(&tab_frame(8));
                        }
                        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}")
                    } else {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned()
                    };
                    let _ = sock.write_all(reply.as_bytes());
                    while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
                });
            }
        });

        let run: crate::protocol::RunFile =
            serde_json::from_value(serde_json::json!({"pid": 1, "addr": addr, "token": "x"}))
                .unwrap();
        let (tx, rx) = mpsc::channel::<CoreMsg>();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.lock().unwrap().send(msg);
        });
        let handle = spawn_tab_stream(Client::new(&run, true), "t".into(), 0, 8, emit);
        let mut seqs = Vec::new();
        while seqs.last() != Some(&8) {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(CoreMsg::TabEvents { events, .. }) => {
                    seqs.extend(events.iter().map(|e| e.seq));
                }
                Ok(_) => {}
                Err(_) => panic!("timed out, got {seqs:?}"),
            }
        }
        handle.cancel();
        assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
        assert_eq!(after_seqs.lock().unwrap()[..3], [0, 3, 6]);
    }

    /// A daemon with compacted per-tab history starts replay at its oldest retained seq
    /// (e.g. 5001..=5004 for `after_seq=0`). The stream must accept it in one request
    /// without wasting a reconnect at `after_seq=0`.
    #[test]
    fn a_compacted_tail_replay_does_not_reconnect_redundantly() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    seen.lock().unwrap().push(path);
                    let body: String = (5001..=5004).map(tab_frame).collect();
                    let reply =
                        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}");
                    let _ = sock.write_all(reply.as_bytes());
                    while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
                });
            }
        });

        let run: crate::protocol::RunFile =
            serde_json::from_value(serde_json::json!({"pid": 1, "addr": addr, "token": "x"}))
                .unwrap();
        let (tx, rx) = mpsc::channel::<CoreMsg>();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.lock().unwrap().send(msg);
        });
        let handle = spawn_tab_stream(Client::new(&run, true), "t".into(), 0, 5004, emit);
        let mut seqs = Vec::new();
        while seqs.last() != Some(&5004) {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(CoreMsg::TabEvents { events, .. }) => {
                    seqs.extend(events.iter().map(|e| e.seq));
                }
                Ok(_) => {}
                Err(_) => panic!("timed out, got {seqs:?}"),
            }
        }
        handle.cancel();
        assert_eq!(seqs, vec![5001, 5002, 5003, 5004]);
        assert_eq!(
            *requests.lock().unwrap(),
            ["/v1/mux/tabs/t/events?after_seq=0"]
        );
    }

    fn mux_frame(seq: u64) -> String {
        format!(
            "id: {seq}\nevent: mux\ndata: {{\"seq\":{seq},\"timestamp_ms\":0,\"event\":{{\"type\":\"workspace_closed\",\"workspace_id\":\"w\"}}}}\n\n"
        )
    }

    /// A daemon on loopback: JSON for the snapshot routes, and for the n-th
    /// `/v1/mux/events` request the n-th script entry, after which the stream closes
    /// (the last entry is held open). Returns the address and every events path asked for.
    fn fake_daemon(
        caps: &'static [&'static str],
        script: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let seen = seen.clone();
                let script = script.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let json = |body: String| {
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    if path.starts_with("/v1/mux/events") {
                        let n = {
                            let mut seen = seen.lock().unwrap();
                            seen.push(path);
                            seen.len() - 1
                        };
                        let body = script.get(n).cloned().unwrap_or_default();
                        let _ = sock.write_all(
                            format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: connected\n\n{body}")
                                .as_bytes(),
                        );
                        if n + 1 >= script.len() {
                            while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
                        }
                        return;
                    }
                    let reply = match path.as_str() {
                        "/v1/health" => json(
                            serde_json::json!({
                                "status": "ok", "pid": 7, "version": "x", "sessions": 0,
                                "capabilities": caps,
                            })
                            .to_string(),
                        ),
                        "/v1/mux/workspaces" | "/v1/mux/tabs" => json("[]".into()),
                        "/v1/mux/config" => json("{}".into()),
                        _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".into(),
                    };
                    let _ = sock.write_all(reply.as_bytes());
                    let _ = sock.shutdown(std::net::Shutdown::Write);
                    let _ = sock.read(&mut buf);
                });
            }
        });
        (addr, paths)
    }

    /// Runs the mux stream until `want` mux events arrived; returns their seqs and the
    /// number of snapshots emitted meanwhile.
    fn run_mux_stream(addr: &str, want: usize) -> (Vec<u64>, usize) {
        let run: crate::protocol::RunFile =
            serde_json::from_value(serde_json::json!({"pid": 7, "addr": addr, "token": "x"}))
                .unwrap();
        let (tx, rx) = mpsc::channel::<CoreMsg>();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.lock().unwrap().send(msg);
        });
        let handle = spawn_mux_stream(Client::new(&run, true), emit);
        let mut seqs = Vec::new();
        let mut snapshots = 0;
        while seqs.len() < want {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(CoreMsg::Mux(env)) => seqs.push(env.seq),
                Ok(CoreMsg::Snapshot { .. }) => snapshots += 1,
                Ok(_) => {}
                Err(_) => panic!("timed out with {seqs:?}"),
            }
        }
        handle.cancel();
        (seqs, snapshots)
    }

    /// 0.1.0 has no replay: every reconnect starts over from a fresh snapshot.
    #[test]
    fn an_old_daemon_gets_a_snapshot_on_every_reconnect() {
        let (addr, paths) = fake_daemon(&["tab_events_sse"], vec![mux_frame(1), mux_frame(2)]);
        let (seqs, snapshots) = run_mux_stream(&addr, 2);
        assert_eq!(seqs, [1, 2]);
        assert_eq!(snapshots, 2);
        assert_eq!(*paths.lock().unwrap(), ["/v1/mux/events", "/v1/mux/events"]);
    }

    /// A replaying daemon is resumed after the last seq without a new snapshot, and a
    /// `resync` frame brings one in.
    #[test]
    fn a_replaying_daemon_is_resumed_and_resync_refetches_the_snapshot() {
        let (addr, paths) = fake_daemon(
            &["tab_events_sse", "mux_events_replay"],
            vec![
                format!("{}{}", mux_frame(10), mux_frame(11)),
                format!(
                    "{}event: resync\ndata: {{\"reason\":\"lagged\",\"missed\":3}}\n\n{}",
                    mux_frame(12),
                    mux_frame(16)
                ),
            ],
        );
        let (seqs, snapshots) = run_mux_stream(&addr, 4);
        assert_eq!(seqs, [10, 11, 12, 16]);
        // The first connect and the resync; the reconnect itself fetched none.
        assert_eq!(snapshots, 2);
        assert_eq!(
            *paths.lock().unwrap(),
            ["/v1/mux/events", "/v1/mux/events?after_seq=11"]
        );
    }

    #[test]
    fn decode_skips_foreign_frames() {
        let frames = vec![
            SseEvent {
                id: Some("5".into()),
                event: Some("tab".into()),
                data: tab_frame(5)
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .unwrap()
                    .into(),
            },
            SseEvent {
                id: None,
                event: Some("tab".into()),
                data: "not json".into(),
            },
        ];
        let out = decode_tab_events(&frames);
        assert_eq!(out.iter().map(|e| e.seq).collect::<Vec<_>>(), [5]);
    }
}

//! Background threads that keep the store fed: the global mux SSE stream (with snapshot
//! refetch on every reconnect) and per-tab typed event streams resumed by `after_seq`.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::client::{ArtifactBody, Client};
use crate::endpoint::Decision;
use crate::http::{self, SseEvent};
use crate::protocol::{HealthDto, MuxEventEnvelope, TabDto, TabEventEnvelope, WorkspaceDto};
use crate::store::Turn;
use crate::transcript::TranscriptTail;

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
    TabEvents {
        tab_id: String,
        events: Vec<TabEventEnvelope>,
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
    /// Turns rebuilt from the agent's own session log.
    Transcript {
        tab_id: String,
        turns: Arc<Vec<Turn>>,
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
            while !thread_handle.is_cancelled() {
                let mut live = false;
                let err = connect_once(&client, &emit, &thread_handle, &mut live);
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
                    sleep_unless_cancelled(&thread_handle, backoff(attempt));
                }
            }
        })
        .ok();
    handle
}

fn connect_once(client: &Client, emit: &Emit, handle: &StreamHandle, live: &mut bool) -> String {
    match stream_mux(client, emit, handle, live) {
        Ok(()) => "mux event stream ended".into(),
        Err(err) => err,
    }
}

fn stream_mux(
    client: &Client,
    emit: &Emit,
    handle: &StreamHandle,
    live: &mut bool,
) -> Result<(), String> {
    let ep = client.endpoint().map_err(|e| e.to_string())?;
    let health = client.health().map_err(|e| e.to_string())?;
    *live = true;
    emit(CoreMsg::Connected {
        addr: ep.addr.clone(),
        protocol_version: ep.protocol_version,
        health,
    });
    let workspaces = client.workspaces().map_err(|e| e.to_string())?;
    let tabs = client.tabs().map_err(|e| e.to_string())?;
    emit(CoreMsg::Snapshot { workspaces, tabs });
    if let Ok(config) = client.config_raw() {
        emit(CoreMsg::Config(Box::new(config)));
    }
    let stream_emit = emit.clone();
    http::stream_sse(
        &ep.addr,
        &ep.token,
        "/v1/mux/events",
        Some(&handle.socket),
        |event: SseEvent| {
            if handle.is_cancelled() {
                return false;
            }
            if let Ok(env) = serde_json::from_str::<MuxEventEnvelope>(&event.data) {
                stream_emit(CoreMsg::Mux(Box::new(env)));
            }
            true
        },
    )
    .map_err(|e| e.to_string())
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
                let path = format!("/v1/mux/tabs/{tab_id}/events?after_seq={last_seq}");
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
            Ok(CoreMsg::TabEvents { tab_id, events }) => {
                assert_eq!(tab_id, "t");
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

//! Background threads that keep the store fed: the global mux SSE stream (with snapshot
//! refetch on every reconnect) and per-tab typed event streams resumed by `after_seq`.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::client::{ArtifactBody, Client};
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
    Disconnected(String),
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
    let step = Duration::from_millis(50);
    let mut left = duration;
    while !handle.is_cancelled() && !left.is_zero() {
        let d = left.min(step);
        std::thread::sleep(d);
        left -= d;
    }
}

/// Health check, snapshot, then the mux event stream; repeats on any failure.
pub fn spawn_mux_stream(client: Client, emit: Emit) -> StreamHandle {
    let handle = StreamHandle::default();
    let thread_handle = handle.clone();
    std::thread::Builder::new()
        .name("hrn-desk-mux".into())
        .spawn(move || {
            let mut attempt = 0;
            while !thread_handle.is_cancelled() {
                match connect_once(&client, &emit, &thread_handle) {
                    Ok(()) => attempt = 0,
                    Err(err) => {
                        emit(CoreMsg::Disconnected(err));
                        attempt += 1;
                    }
                }
                sleep_unless_cancelled(&thread_handle, backoff(attempt));
            }
        })
        .ok();
    handle
}

fn connect_once(client: &Client, emit: &Emit, handle: &StreamHandle) -> Result<(), String> {
    let health = client.health().map_err(|e| e.to_string())?;
    emit(CoreMsg::Connected {
        addr: client.addr.clone(),
        protocol_version: client.protocol_version,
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
        &client.addr,
        client.token(),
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
    .map_err(|e| e.to_string())?;
    Err("mux event stream ended".into())
}

/// Typed events for one structured tab, replayed from `after_seq` and resumed on reconnect.
/// Events are batched per read so a long replay lands in the store in a few updates.
pub fn spawn_tab_stream(
    client: Client,
    tab_id: String,
    after_seq: u64,
    emit: Emit,
) -> StreamHandle {
    let handle = StreamHandle::default();
    let thread_handle = handle.clone();
    std::thread::Builder::new()
        .name(format!("hrn-desk-tab-{tab_id}"))
        .spawn(move || {
            let mut last_seq = after_seq;
            let mut attempt = 0;
            while !thread_handle.is_cancelled() {
                let path = format!("/v1/mux/tabs/{tab_id}/events?after_seq={last_seq}");
                let mut batch = Vec::new();
                let flush = |batch: &mut Vec<TabEventEnvelope>| {
                    if !batch.is_empty() {
                        emit(CoreMsg::TabEvents {
                            tab_id: tab_id.clone(),
                            events: std::mem::take(batch),
                        });
                    }
                };
                let result = http::stream_sse(
                    &client.addr,
                    client.token(),
                    &path,
                    Some(&thread_handle.socket),
                    |event| {
                        if thread_handle.is_cancelled() {
                            return false;
                        }
                        if let Ok(env) = serde_json::from_str::<TabEventEnvelope>(&event.data) {
                            if env.seq > 0 {
                                last_seq = last_seq.max(env.seq);
                            }
                            batch.push(env);
                            if batch.len() >= 64 || batch.last().is_some_and(|e| e.seq == 0) {
                                flush(&mut batch);
                            }
                        }
                        true
                    },
                );
                flush(&mut batch);
                if thread_handle.is_cancelled() {
                    break;
                }
                let error = result.err().map(|e| e.to_string());
                attempt += 1;
                emit(CoreMsg::TabStreamClosed {
                    tab_id: tab_id.clone(),
                    error,
                });
                sleep_unless_cancelled(&thread_handle, backoff(attempt));
            }
        })
        .ok();
    handle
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

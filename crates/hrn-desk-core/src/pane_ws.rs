//! `/v1/mux/panes/{id}/ws`: first binary frame is the vt100 screen snapshot
//! (`MuxPtyAttachment::initial_state`), then raw PTY output. Text frames carry
//! [`PtyWsControl`]. A read-only attachment never connects with `?cols&rows` (that resizes the
//! pane on the daemon) and drops every input and resize request locally.
//!
//! When the client switches to a restarted daemon the pane is attached again: the view gets
//! [`PaneEvent::Reattaching`] and then a fresh snapshot.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tungstenite::WebSocket;
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::{Message, Role};

use crate::client::Client;
use crate::http::loopback_addr;
use crate::protocol::PtyWsControl;
use crate::streams::{StreamHandle, wait_for_retry};

#[derive(Debug)]
pub enum PaneEvent {
    /// Snapshot first, then live output, in arrival order.
    Output(Vec<u8>),
    Closed(Option<String>),
    /// The client moved to another daemon; the next output starts with a new snapshot.
    Reattaching,
}

enum PaneCmd {
    Input(Vec<u8>),
    Resize(u16, u16),
}

/// Write side of an attached pane.
#[derive(Clone)]
pub struct PaneWriter {
    tx: Option<Sender<PaneCmd>>,
}

impl PaneWriter {
    /// A writer that drops everything, for read-only sessions and offline demos.
    pub const fn disabled() -> Self {
        Self { tx: None }
    }

    pub const fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn input(&self, bytes: Vec<u8>) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(PaneCmd::Input(bytes)).is_ok())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(PaneCmd::Resize(cols, rows)).is_ok())
    }
}

pub struct PaneAttachment {
    pub writer: PaneWriter,
    pub handle: StreamHandle,
}

pub fn attach_pane(
    client: &Client,
    pane_id: &str,
    on_event: impl Fn(PaneEvent) + Send + 'static,
) -> PaneAttachment {
    let (tx, rx) = channel();
    let live: Live = Arc::default();
    let writer = if client.is_read_only() {
        PaneWriter::disabled()
    } else {
        let live = live.clone();
        std::thread::Builder::new()
            .name(format!("hrn-desk-pane-{pane_id}-input"))
            .spawn(move || send_commands(&rx, &live))
            .ok();
        PaneWriter { tx: Some(tx) }
    };
    let handle = StreamHandle::default();
    let thread_handle = handle.clone();
    let client = client.clone();
    let pane_id = pane_id.to_owned();
    std::thread::Builder::new()
        .name(format!("hrn-desk-pane-{pane_id}"))
        .spawn(move || {
            loop {
                let generation = client.generation();
                let error = client.endpoint().map_err(|e| e.to_string()).and_then(|ep| {
                    run_pane(
                        &ep.addr,
                        &ep.token,
                        &pane_id,
                        &live,
                        &thread_handle,
                        &on_event,
                    )
                });
                on_event(PaneEvent::Closed(error.err()));
                // A pane that ended on a live daemon stays closed; only a new endpoint
                // brings it back.
                while !thread_handle.is_cancelled() && client.generation() == generation {
                    wait_for_retry(&thread_handle, &client, generation, Duration::from_secs(5));
                }
                if thread_handle.is_cancelled() {
                    break;
                }
                on_event(PaneEvent::Reattaching);
            }
        })
        .ok();
    PaneAttachment { writer, handle }
}

/// Write half of the attached socket; empty while detached, so input typed then is dropped.
type Live = Arc<Mutex<Option<WebSocket<Shared>>>>;

fn run_pane(
    addr: &str,
    token: &str,
    pane_id: &str,
    live: &Live,
    handle: &StreamHandle,
    on_event: &impl Fn(PaneEvent),
) -> Result<(), String> {
    let url = format!("ws://{addr}/v1/mux/panes/{pane_id}/ws");
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "bad token header".to_string())?,
    );
    let stream = TcpStream::connect(loopback_addr(addr)?).map_err(|e| e.to_string())?;
    stream.set_nodelay(true).ok();
    let clone = || stream.try_clone().map_err(|e| e.to_string());
    let write = Arc::new(Mutex::new(clone()?));
    let io = Shared {
        read: clone()?,
        write: write.clone(),
    };
    let (mut reader, _) = tungstenite::client(request, io).map_err(|e| e.to_string())?;
    let writer = WebSocket::from_raw_socket(
        Shared {
            read: clone()?,
            write,
        },
        Role::Client,
        None,
    );
    if let Ok(mut slot) = live.lock() {
        *slot = Some(writer);
    }
    handle.watch_socket(&stream);
    let read = read_output(&mut reader, on_event);
    if let Ok(mut slot) = live.lock() {
        *slot = None;
    }
    if handle.is_cancelled() {
        return Ok(());
    }
    read
}

/// Blocks on the socket until the pane closes; `cancel` ends it by shutting the socket down.
fn read_output(
    reader: &mut WebSocket<Shared>,
    on_event: &impl Fn(PaneEvent),
) -> Result<(), String> {
    loop {
        match reader.read() {
            Ok(Message::Binary(bytes)) => on_event(PaneEvent::Output(bytes.to_vec())),
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Ok(());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

/// Runs until every [`PaneWriter`] is dropped.
fn send_commands(rx: &Receiver<PaneCmd>, live: &Live) {
    for cmd in rx {
        let Ok(mut slot) = live.lock() else {
            return;
        };
        let Some(socket) = slot.as_mut() else {
            continue;
        };
        let message = match cmd {
            PaneCmd::Input(bytes) => Message::Binary(bytes.into()),
            PaneCmd::Resize(cols, rows) => {
                match serde_json::to_string(&PtyWsControl::Resize { cols, rows }) {
                    Ok(json) => Message::Text(json.into()),
                    Err(_) => continue,
                }
            }
        };
        if socket.send(message).is_err() {
            // The reader sees the shutdown and reports the pane closed.
            if let Ok(stream) = socket.get_ref().write.lock() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            *slot = None;
        }
    }
}

/// One connection read by the reader and written by both halves under one lock, so a pong
/// the reader answers never lands inside a frame the writer is sending.
struct Shared {
    read: TcpStream,
    write: Arc<Mutex<TcpStream>>,
}

impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read.read(buf)
    }
}

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut socket = self
            .write
            .lock()
            .map_err(|_| io::Error::other("pane socket lock poisoned"))?;
        socket.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut socket = self
            .write
            .lock()
            .map_err(|_| io::Error::other("pane socket lock poisoned"))?;
        socket.flush()
    }
}
#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    /// The reader blocks with no timeout, so input has to go out on its own and a cancel has
    /// to wake it.
    #[test]
    fn input_reaches_a_quiet_pane_and_cancel_ends_the_blocked_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (got_tx, got_rx) = mpsc::channel::<Message>();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(sock).unwrap();
            ws.send(Message::Binary(b"snapshot".to_vec().into()))
                .unwrap();
            loop {
                match ws.read() {
                    Ok(msg @ (Message::Binary(_) | Message::Text(_))) => {
                        let _ = got_tx.send(msg);
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        });
        let run: crate::protocol::RunFile =
            serde_json::from_value(serde_json::json!({"pid": 1, "addr": addr, "token": "x"}))
                .unwrap();
        let (event_tx, events) = mpsc::channel::<PaneEvent>();
        let event_tx = Mutex::new(event_tx);
        let pane = attach_pane(&Client::new(&run, false), "p", move |event| {
            let _ = event_tx.lock().unwrap().send(event);
        });
        let wait = Duration::from_secs(5);
        match events.recv_timeout(wait) {
            Ok(PaneEvent::Output(bytes)) => assert_eq!(bytes, b"snapshot"),
            other => panic!("expected the snapshot, got {other:?}"),
        }

        assert!(pane.writer.input(b"ls\r".to_vec()));
        assert_eq!(
            got_rx.recv_timeout(wait).unwrap(),
            Message::Binary(b"ls\r".to_vec().into())
        );
        assert!(pane.writer.resize(100, 30));
        match got_rx.recv_timeout(wait).unwrap() {
            Message::Text(json) => assert!(json.contains("100"), "{json}"),
            other => panic!("expected a resize, got {other:?}"),
        }

        let cancelled = Instant::now();
        pane.handle.cancel();
        match events.recv_timeout(wait) {
            Ok(PaneEvent::Closed(None)) => {}
            other => panic!("expected a clean close, got {other:?}"),
        }
        assert!(cancelled.elapsed() < Duration::from_secs(1));
        drop(pane);
        server.join().unwrap();
    }
}

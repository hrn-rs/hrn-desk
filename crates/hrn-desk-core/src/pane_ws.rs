//! `/v1/mux/panes/{id}/ws`: first binary frame is the vt100 screen snapshot
//! (`MuxPtyAttachment::initial_state`), then raw PTY output. Text frames carry
//! [`PtyWsControl`]. A read-only attachment never connects with `?cols&rows` (that resizes the
//! pane on the daemon) and drops every input and resize request locally.
//!
//! When the client switches to a restarted daemon the pane is attached again: the view gets
//! [`PaneEvent::Reattaching`] and then a fresh snapshot.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::Message;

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
    let writer = if client.is_read_only() {
        PaneWriter::disabled()
    } else {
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
                        &rx,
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
                while rx.try_recv().is_ok() {}
                on_event(PaneEvent::Reattaching);
            }
        })
        .ok();
    PaneAttachment { writer, handle }
}

fn run_pane(
    addr: &str,
    token: &str,
    pane_id: &str,
    rx: &Receiver<PaneCmd>,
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
    let (mut socket, _) = tungstenite::client(request, stream).map_err(|e| e.to_string())?;
    socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(8)))
        .map_err(|e| e.to_string())?;

    loop {
        if handle.is_cancelled() {
            let _ = socket.close(None);
            return Ok(());
        }
        loop {
            match rx.try_recv() {
                Ok(PaneCmd::Input(bytes)) => socket
                    .send(Message::Binary(bytes.into()))
                    .map_err(|e| e.to_string())?,
                Ok(PaneCmd::Resize(cols, rows)) => {
                    let json = serde_json::to_string(&PtyWsControl::Resize { cols, rows })
                        .map_err(|e| e.to_string())?;
                    socket
                        .send(Message::Text(json.into()))
                        .map_err(|e| e.to_string())?;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        match socket.read() {
            Ok(Message::Binary(bytes)) => on_event(PaneEvent::Output(bytes.to_vec())),
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Ok(());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

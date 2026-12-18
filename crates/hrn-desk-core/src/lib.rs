//! Protocol client and normalized store for `hrn-desk`.

pub mod autostart;
pub mod client;
pub mod context;
pub mod discovery;
pub mod endpoint;
pub mod http;
pub mod mock;
pub mod ops;
pub mod pane_ws;
pub mod protocol;
pub mod queue;
pub mod relay;
pub mod remote;
pub mod settings;
pub mod store;
pub mod streams;
pub mod transcript;
pub mod update;

pub use client::{Client, ClientError};
pub use store::{Connection, Item, Priority, Store, Timeline, Turn, TurnState};
pub use streams::{CoreMsg, Emit, StreamHandle};

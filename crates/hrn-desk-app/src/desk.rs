//! Root view: owns the store, the daemon streams, terminals and the floating layers.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, KeyBinding, ListAlignment, ListOffset, ListState,
    ScrollHandle, Subscription, Task, Window, WindowAppearance, actions, px,
};
use hrn_desk_core::autostart::{self, Progress, StartError, Step};
use hrn_desk_core::discovery::DiscoveryEnv;
use hrn_desk_core::endpoint::{Endpoint, EndpointSource};
use hrn_desk_core::ops::{MuxOp, is_busy};
use hrn_desk_core::protocol::{
    ApprovalDecision, ApprovalGrantScope, ApprovalRequest, ArtifactRef, QueuedPromptDto,
    StructuredProtocol, TabCommand, TabDto, TabEvent, TabEventEnvelope, TabStatus, TabTransport,
};
use hrn_desk_core::protocol::{MuxConfigDto, MuxEvent};
use hrn_desk_core::queue::{PromptQueue, daemon_queues, steer_op};
use hrn_desk_core::settings::{DeskPrefs, Mode, SettingsEnv, ThemeChoice, ToolCards};
use hrn_desk_core::store::{ARTIFACT_FETCH_MAX_BYTES, legacy_turns};
use hrn_desk_core::streams::{self, StreamHandle};
use hrn_desk_core::{Client, Connection, CoreMsg, Emit, Store, Turn, mock};
use hrn_desk_term::{TermEvent, TermSource, TerminalView};

use crate::ask::AskDraft;
use crate::controls::{Control, MenuState, ModalState};
use crate::feed::{
    FeedRow, JUMP_FLASH_DURATION, JumpDir, JumpFilter, ToolMetaCache, current_stop_position,
    feed_message_stops, jump_flash_alpha, pick_jump_target, splice_feed_rows,
};
use crate::input::{InputEvent, TextInput};
use crate::settings::{HrnBinary, Section, SettingsState};

actions!(
    desk,
    [
        TogglePalette,
        NextTab,
        PrevTab,
        PrevMessage,
        NextMessage,
        PrevReply,
        NextReply,
        JumpLatest,
        ScrollStepUp,
        ScrollStepDown,
        ScrollPageUp,
        ScrollPageDown,
        ScrollTop,
        ToggleTerminal,
        Dismiss,
        ToggleBlur,
        Approve,
        ApproveAlways,
        Deny,
        FocusComposer,
        Quit,
        NewTab,
        NewWorkspace,
        RenameTab,
        OpenSettings,
        FoldAll,
        CopySelection,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        Ws1,
        Ws2,
        Ws3,
        Ws4,
        Ws5,
        Ws6,
        Ws7,
        Ws8,
        Ws9,
    ]
);

pub const ROOT_CONTEXT: &str = "HrnDesk";
const NAV: &str = "HrnDesk && !Composer && !PaletteInput && !Terminal && !Modal";
const FEED_NAV: &str = "HrnDesk && !Terminal && !PaletteInput && !Modal";
const NOT_TERMINAL: &str = "HrnDesk && !Terminal";
/// Attached terminals kept off screen; each holds up to a full scrollback (about 38 MB at
/// 160 columns) and keeps parsing its pane's output.
const MAX_TERMINALS: usize = 3;
const MAX_TRANSCRIPTS: usize = 6;
/// Recently viewed tabs that keep their event stream and timeline while idle.
const RECENT_STREAMS: usize = 4;
/// Upper bound on core messages drained in one UI tick so massive replays yield back to
/// the Win32/GPUI event loop for input and paint between batches.
const MAX_MSGS_PER_TICK: usize = 1024;
const QUEUE_LABEL: &str = "queued prompt ";

/// Yields once back to the foreground executor so pending input and paint run between
/// capped replay ticks.
async fn yield_now() {
    let mut yielded = false;
    futures::future::poll_fn(|cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await;
}

/// Deferred UI/stream reconciliations coalesced once per drained `pump` batch.
#[derive(Default)]
struct CoreSync {
    streams: bool,
    asks: bool,
    queue: bool,
    list: bool,
}

pub fn bind_keys(cx: &mut App) {
    hrn_desk_term::view::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-k", TogglePalette, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-`", ToggleTerminal, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-q", Quit, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-,", OpenSettings, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-t", NewTab, Some(NOT_TERMINAL)),
        KeyBinding::new("ctrl-shift-n", NewWorkspace, Some(NOT_TERMINAL)),
        KeyBinding::new("ctrl-e", FoldAll, Some(NOT_TERMINAL)),
        KeyBinding::new("alt-up", PrevMessage, Some(FEED_NAV)),
        KeyBinding::new("alt-down", NextMessage, Some(FEED_NAV)),
        KeyBinding::new("alt-shift-up", PrevReply, Some(FEED_NAV)),
        KeyBinding::new("alt-shift-down", NextReply, Some(FEED_NAV)),
        KeyBinding::new("ctrl-up", ScrollStepUp, Some(FEED_NAV)),
        KeyBinding::new("ctrl-down", ScrollStepDown, Some(FEED_NAV)),
        KeyBinding::new("pageup", ScrollPageUp, Some(FEED_NAV)),
        KeyBinding::new("pagedown", ScrollPageDown, Some(FEED_NAV)),
        KeyBinding::new("ctrl-home", ScrollTop, Some(FEED_NAV)),
        KeyBinding::new("ctrl-end", JumpLatest, Some(FEED_NAV)),
        KeyBinding::new("[", PrevMessage, Some(NAV)),
        KeyBinding::new("]", NextMessage, Some(NAV)),
        KeyBinding::new("f2", RenameTab, Some(NAV)),
        KeyBinding::new("j", NextTab, Some(NAV)),
        KeyBinding::new("k", PrevTab, Some(NAV)),
        KeyBinding::new("down", NextTab, Some(NAV)),
        KeyBinding::new("up", PrevTab, Some(NAV)),
        KeyBinding::new("escape", Dismiss, Some(NAV)),
        KeyBinding::new("ctrl-c", CopySelection, Some(NAV)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", CopySelection, Some(NAV)),
        KeyBinding::new("ctrl-=", ZoomIn, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-+", ZoomIn, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-shift-=", ZoomIn, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl--", ZoomOut, Some(ROOT_CONTEXT)),
        KeyBinding::new("ctrl-0", ZoomReset, Some(ROOT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-=", ZoomIn, Some(ROOT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-+", ZoomIn, Some(ROOT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-shift-=", ZoomIn, Some(ROOT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd--", ZoomOut, Some(ROOT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-0", ZoomReset, Some(ROOT_CONTEXT)),
        KeyBinding::new("b", ToggleBlur, Some(NAV)),
        KeyBinding::new("y", Approve, Some(NAV)),
        KeyBinding::new("a", ApproveAlways, Some(NAV)),
        KeyBinding::new("n", Deny, Some(NAV)),
        KeyBinding::new("i", FocusComposer, Some(NAV)),
        KeyBinding::new("enter", FocusComposer, Some(NAV)),
        KeyBinding::new("alt-1", Ws1, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-2", Ws2, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-3", Ws3, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-4", Ws4, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-5", Ws5, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-6", Ws6, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-7", Ws7, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-8", Ws8, Some(ROOT_CONTEXT)),
        KeyBinding::new("alt-9", Ws9, Some(ROOT_CONTEXT)),
    ]);
}

/// What the selected tab's turns were built from, to tell when they can have changed.
#[derive(Clone, Debug, PartialEq)]
enum TurnsSource {
    Timeline(u64, u64, u64, usize),
    Transcript(usize),
    Legacy(Vec<hrn_desk_core::protocol::ChatTurnEntry>),
}

/// Additional selected-tab display inputs that affect virtualized `FeedRow` projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ListViewSig {
    layout_gen: u64,
    status: Option<TabStatus>,
    daemon_queued: usize,
    local_queued: usize,
    model: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mock: bool,
    pub read_only: bool,
    pub blur: bool,
    /// Explicit CLI override (`--blur` / `--no-blur`); `None` honours `prefs.glass`.
    pub blur_override: Option<bool>,
    pub profile: Option<String>,
    pub smoke: Option<Smoke>,
    /// Tab id or a case-insensitive title fragment to open first.
    pub select: Option<String>,
    pub view: Option<ViewMode>,
    /// Pins the daemon address; otherwise it follows the run file.
    pub addr: Option<String>,
    /// Read this run file instead of searching for one.
    pub run_file: Option<PathBuf>,
    /// Overrides the saved theme for this run.
    pub theme: Option<ThemeChoice>,
}

#[derive(Clone, Debug)]
pub struct Smoke {
    pub seconds: u64,
    pub report: Option<PathBuf>,
}

#[derive(Default, Debug)]
pub struct SmokeStats {
    pub frames: u64,
    pub snapshots: u64,
    pub mux_events: u64,
    pub tab_events: u64,
    pub tab_stream_errors: u64,
    pub first_snapshot_ms: Option<u128>,
    pub transcript_updates: u64,
    pub ticks: u64,
    /// CPU time per frame from `render` to the end of paint, smoke runs only.
    pub frame_ms: std::rc::Rc<std::cell::RefCell<Vec<f32>>>,
    pub first_frame_ms: Option<u128>,
    pub first_content_ms: Option<u128>,
    /// `HRN_DESK_SMOKE_SCROLL`: pixels the feed scrolls every frame, flipping at either end.
    scroll_px: f32,
    last_scroll_top: Option<(usize, f32)>,
}

/// Unix ms the harness launched the process at (`HRN_DESK_SMOKE_T0`), for cold start.
fn smoke_t0() -> Option<u128> {
    std::env::var("HRN_DESK_SMOKE_T0").ok()?.trim().parse().ok()
}

fn percentile(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.;
    }
    sorted[((sorted.len() - 1) as f32 * p).round() as usize]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Feed,
    Terminal,
}

pub enum Backend {
    Live(Client),
    Mock,
}

/// The Start button's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DaemonStart {
    #[default]
    Idle,
    Busy(String),
    Failed(StartError),
}

pub struct PaletteState {
    pub input: Entity<TextInput>,
    pub selected: usize,
    _sub: Subscription,
}

#[derive(Clone, Debug)]
pub enum PaletteAction {
    Tab(String),
    Workspace(String),
    ToggleBlur,
    SwitchTransport(TabTransport),
    Command(TabCommand),
    MarkAllSeen,
    FoldAll,
    JumpMessage(JumpFilter, JumpDir),
    JumpLatest,
    Control(Control),
    Settings,
    Quit,
}

#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub kind: &'static str,
    pub label: String,
    pub detail: String,
    pub action: PaletteAction,
}

/// Active smooth-scroll jump target inside the virtualized feed list.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JumpTarget {
    pub row_ix: usize,
    pub going_down: bool,
    pub started: Instant,
}

const JUMP_TOP_MARGIN_PX: f32 = 16.0;
const JUMP_MAX_GLIDE_ROWS: usize = 16;
const JUMP_GLIDE_TIMEOUT: Duration = Duration::from_millis(380);

/// Ctrl+Up / Ctrl+Down and PageUp / PageDown travel, as a share of the feed above the composer.
const SCROLL_STEP: f32 = 0.65;
const SCROLL_PAGE: f32 = 0.9;
/// The scroll-to-bottom button stays hidden this close to the end.
const LATEST_BUTTON_GAP_PX: f32 = 48.0;

pub struct Desk {
    pub(crate) opts: Options,
    pub(crate) backend: Backend,
    pub(crate) store: Store,
    pub(crate) focus: FocusHandle,
    pub(crate) selected: Option<String>,
    pub(crate) view_modes: HashMap<String, ViewMode>,
    pub(crate) terminals: HashMap<String, Entity<TerminalView>>,
    terminal_subs: HashMap<String, Subscription>,
    terminal_order: Vec<String>,
    tab_streams: HashMap<String, StreamHandle>,
    /// Most recently selected last.
    recent_tabs: Vec<String>,
    mux_stream: Option<StreamHandle>,
    pub(crate) list: ListState,
    pub(crate) feed_smooth: crate::scroll::SmoothScroll,
    pub(crate) jump_target: Option<JumpTarget>,
    pub(crate) jump_focus: Option<usize>,
    pub(crate) jump_flash: Option<(usize, Instant)>,
    pub(crate) last_feed_inset: f32,
    /// The feed changed below the viewport while scrolled up.
    pub(crate) feed_unseen: bool,
    pub(crate) sel: crate::select::Shared,
    pub(crate) fleet_scroll: ScrollHandle,
    pub(crate) fleet_smooth: crate::scroll::SmoothScroll,
    pub(crate) rows: Vec<FeedRow>,
    pub(crate) all_message_stops: Vec<usize>,
    pub(crate) reply_stops: Vec<usize>,
    pub(crate) turns: Arc<Vec<Arc<Turn>>>,
    pub(crate) tool_meta: ToolMetaCache,
    pub(crate) cached_model: Option<String>,
    pub(crate) cached_context: Option<(u64, Option<u64>)>,
    list_tab: Option<String>,
    list_source: Option<TurnsSource>,
    list_view_sig: ListViewSig,
    pub(crate) feed_layout_gen: u64,
    transcripts: HashMap<String, Arc<Vec<Arc<Turn>>>>,
    transcript_watches: HashMap<String, StreamHandle>,
    transcript_order: Vec<String>,
    tick_task: Option<Task<()>>,
    toast_task: Option<Task<()>>,
    pub(crate) expanded: HashSet<(usize, usize, usize)>,
    /// Tool cards showing their whole output instead of the preview.
    pub(crate) full_output: HashSet<(usize, usize, usize)>,
    /// Ctrl+E: everything open or everything closed, over the prefs' defaults.
    pub(crate) fold: Option<bool>,
    /// Prompts typed while their tab was busy.
    pub(crate) queue: PromptQueue,
    queue_task: Option<Task<()>>,
    pub(crate) open_workspaces: HashSet<String>,
    pub(crate) open_workspaces_gen: u64,
    pub(crate) rail_panel: Entity<crate::render::RailPanel>,
    pub(crate) rail_sync_key: crate::render::RailKey,
    pub(crate) rail_cache_gen: u64,
    pub(crate) composer: Entity<TextInput>,
    /// Images waiting to go with the next prompt.
    pub(crate) attach: crate::attach::AttachTray,
    /// The local daemon's data directory; bubble previews come only from under it.
    pub(crate) attach_root: Option<PathBuf>,
    pub(crate) thumbs: crate::attach::ThumbCache,
    pub(crate) palette: Option<PaletteState>,
    pub(crate) menu: Option<MenuState>,
    pub(crate) modal: Option<ModalState>,
    pub(crate) mock_daemon: mock::MockDaemon,
    /// Fleet defaults from `/v1/mux/config`; empty until it answers.
    pub(crate) config: MuxConfigDto,
    /// The same answer untouched (`Null` until it arrives), so a save sends back every key.
    pub(crate) config_raw: serde_json::Value,
    pub(crate) settings_env: SettingsEnv,
    pub(crate) prefs: DeskPrefs,
    pub(crate) prefs_path: Option<PathBuf>,
    pub(crate) settings: Option<SettingsState>,
    pub(crate) hrn_binary: Option<HrnBinary>,
    pub(crate) remote: crate::remote::RemoteView,
    pub(crate) relay: crate::relay::RelayView,
    pub(crate) updates: crate::updates::UpdateView,
    /// Where a desk-started daemon writes its run file; `None` when this desk may not start one.
    pub(crate) start_env: Option<DiscoveryEnv>,
    pub(crate) daemon_start: DaemonStart,
    /// Drafts of open `ask` forms by ask id.
    pub(crate) asks: HashMap<String, AskDraft>,
    /// `--mock` keeps its config files here, never in the real ones.
    pub(crate) mock_dir: Option<PathBuf>,
    pub(crate) blur: bool,
    /// Palette the window frame was last set to.
    pub(crate) toast: Option<(String, Instant)>,
    pub(crate) approval_seen: HashMap<String, Instant>,
    pub(crate) smoke: SmokeStats,
    started: Instant,
    pub(crate) emit: Emit,
    mock_seq: u64,
    _pump: Task<()>,
    _subs: Vec<Subscription>,
}

fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn discovery_env(opts: &Options) -> DiscoveryEnv {
    let mut env = DiscoveryEnv::from_process();
    if opts.profile.is_some() {
        env.profile.clone_from(&opts.profile);
    }
    env
}

pub(crate) fn start_mode(opts: &Options) -> autostart::Mode {
    autostart::Mode {
        mock: opts.mock,
        read_only: opts.read_only,
        pinned: opts.addr.is_some() || env_var("HRN_DESK_ADDR").is_some(),
        run_file: opts.run_file.is_some(),
    }
}

/// `--addr` or `HRN_DESK_ADDR` pins the address (token from `HRN_DESK_TOKEN`, else the run
/// file read once); otherwise the client follows the run file across daemon restarts.
fn live_client(opts: &Options) -> (Client, Option<String>) {
    let source = match &opts.run_file {
        Some(path) => EndpointSource::RunFile(path.clone()),
        None => EndpointSource::Discover(discovery_env(opts)),
    };
    let Some(addr) = opts.addr.clone().or_else(|| env_var("HRN_DESK_ADDR")) else {
        return Client::discover(source, opts.read_only);
    };
    let run = source.read();
    let token = env_var("HRN_DESK_TOKEN").or_else(|| run.as_ref().ok().map(|r| r.token.clone()));
    let err = hrn_desk_core::http::loopback_addr(&addr).err();
    let endpoint = Endpoint {
        addr,
        token: token.unwrap_or_default(),
        pid: run.as_ref().map_or(0, |r| r.pid),
        protocol_version: run.as_ref().map_or(1, |r| r.protocol_version),
    };
    (Client::pinned(endpoint, opts.read_only), err)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Focusable for Desk {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        if let Some(dir) = &self.mock_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(stream) = &self.mux_stream {
            stream.cancel();
        }
        for stream in self
            .tab_streams
            .values()
            .chain(self.transcript_watches.values())
        {
            stream.cancel();
        }
    }
}

impl Desk {
    /// Palette for this frame: the saved choice, with System following the OS color scheme.
    pub(crate) fn theme_mode(&self, window: &Window) -> Mode {
        let system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        self.prefs.theme.resolve(system_dark)
    }

    pub(crate) fn apply_theme(&mut self, window: &mut Window) {
        let mode = self.theme_mode(window);
        crate::theme::set_mode(mode);
        crate::theme::set_palette(self.prefs.palette);
        let scale = hrn_desk_core::settings::snap_ui_scale(self.prefs.ui_scale);
        crate::theme::set_ui_scale(scale);
        window.set_rem_size(px(16.0 * scale));
    }

    pub(crate) fn set_ui_scale(
        &mut self,
        scale: f32,
        notify_toast: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = hrn_desk_core::settings::snap_ui_scale(scale);
        self.prefs.ui_scale = next;
        self.apply_theme(window);
        self.save_prefs(cx);
        if notify_toast {
            self.show_toast(format!("UI scale {:.0}%", next * 100.), cx);
        }
        window.refresh();
        cx.notify();
    }

    pub(crate) fn zoom_step(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.set_ui_scale(self.prefs.ui_scale + delta, true, window, cx);
    }

    pub(crate) fn backdrop_blurs(&self) -> bool {
        // gpui 0.3 does not report whether the compositor blurs behind the window; honour the
        // user's blur toggle so `--no-blur` / `B` flips cleanly between frosted and opaque.
        self.blur
    }

    pub(crate) fn set_glass(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.blur = enabled;
        self.prefs.glass = enabled;
        window.set_background_appearance(if enabled {
            gpui::WindowBackgroundAppearance::Blurred
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        });
        self.save_prefs(cx);
        window.refresh();
        cx.notify();
    }

    pub(crate) fn toggle_blur(&mut self, window: &mut Window) {
        self.blur = !self.blur;
        self.prefs.glass = self.blur;
        if let Some(path) = self.prefs_path.as_ref() {
            let _ = self.prefs.save(path);
        }
        window.set_background_appearance(if self.blur {
            gpui::WindowBackgroundAppearance::Blurred
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        });
    }

    pub fn new(opts: Options, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<CoreMsg>();
        let emit: Emit = Arc::new(move |msg| {
            let _ = tx.unbounded_send(msg);
        });
        let pump = cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while batch.len() < MAX_MSGS_PER_TICK {
                    match rx.try_recv() {
                        Ok(msg) => batch.push(msg),
                        Err(_) => break,
                    }
                }
                let capped = batch.len() == MAX_MSGS_PER_TICK;
                if this
                    .update(cx, |desk, cx| {
                        desk.on_core_batch(batch, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                if capped {
                    yield_now().await;
                }
            }
        });

        let composer = cx.new(|cx| TextInput::new("Message the selected tab", true, cx));
        let composer_sub = cx.subscribe_in(
            &composer,
            window,
            |desk, _, event: &InputEvent, window, cx| match event {
                InputEvent::Submit { to_parent, steer } => {
                    desk.submit_composer(*to_parent, *steer, cx);
                }
                InputEvent::Cancel => window.focus(&desk.focus, cx),
                InputEvent::PasteImage(image) => desk.paste_image(image, cx),
                InputEvent::PastePaths(paths) => desk.drop_paths(paths, cx),
                _ => {}
            },
        );

        let mut backend = Backend::Mock;
        let mut store = Store::default();
        let mut mux_stream = None;
        if opts.mock {
            store.connection = Connection::Demo;
        } else {
            let (client, err) = live_client(&opts);
            if let Some(err) = err {
                store.connection = Connection::Offline(err);
            }
            mux_stream = Some(streams::spawn_mux_stream(client.clone(), emit.clone()));
            backend = Backend::Live(client);
        }

        let (settings_env, mock_dir) = if opts.mock {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("hrn-desk-mock-{}-{n}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                dir.join("config.toml"),
                "# hrn-desk --mock scratch config\n[tools]\napproval_mode = \"default\"\n",
            );
            (SettingsEnv::sandbox(&dir), Some(dir))
        } else {
            (SettingsEnv::from_process(), None)
        };
        let prefs_path = settings_env.prefs_path();
        let mut prefs = prefs_path
            .as_deref()
            .and_then(|p| DeskPrefs::load(p).ok())
            .unwrap_or_default();
        if let Some(theme) = opts.theme {
            prefs.theme = theme;
        }
        let appearance_sub = cx.observe_window_appearance(window, |desk, window, cx| {
            desk.apply_theme(window);
            cx.notify();
            window.refresh();
        });

        let mode = start_mode(&opts);
        let start_env = mode.can_start().is_ok().then(|| discovery_env(&opts));
        let attach_root = match &backend {
            Backend::Live(client) => client.data_dir(),
            Backend::Mock => None,
        };
        let fleet_scroll = ScrollHandle::new();
        let desk_weak = cx.entity().downgrade();
        let rail_panel = cx.new(|_| crate::render::RailPanel::new(desk_weak, fleet_scroll.clone()));
        let blur = opts.blur_override.unwrap_or(prefs.glass);
        window.set_background_appearance(if blur {
            gpui::WindowBackgroundAppearance::Blurred
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        });
        let mut desk = Self {
            blur,
            opts,
            backend,
            store,
            focus: cx.focus_handle(),
            selected: None,
            view_modes: HashMap::new(),
            terminals: HashMap::new(),
            terminal_subs: HashMap::new(),
            terminal_order: Vec::new(),
            tab_streams: HashMap::new(),
            recent_tabs: Vec::new(),
            mux_stream,
            list: ListState::new(
                0,
                ListAlignment::Bottom,
                px(crate::scroll::FEED_OVERDRAW_PX),
            ),
            feed_smooth: crate::scroll::SmoothScroll::feed(),
            jump_target: None,
            jump_focus: None,
            jump_flash: None,
            last_feed_inset: 142.,
            feed_unseen: false,
            sel: crate::select::Shared::default(),
            fleet_scroll,
            fleet_smooth: crate::scroll::SmoothScroll::panel(),
            rows: Vec::new(),
            all_message_stops: Vec::new(),
            reply_stops: Vec::new(),
            turns: Arc::default(),
            tool_meta: ToolMetaCache::default(),
            cached_model: None,
            cached_context: None,
            list_tab: None,
            list_source: None,
            list_view_sig: ListViewSig::default(),
            feed_layout_gen: 0,
            transcripts: HashMap::new(),
            transcript_watches: HashMap::new(),
            transcript_order: Vec::new(),
            tick_task: None,
            toast_task: None,
            expanded: HashSet::new(),
            full_output: HashSet::new(),
            fold: None,
            queue: PromptQueue::default(),
            queue_task: None,
            open_workspaces: HashSet::new(),
            open_workspaces_gen: 0,
            rail_panel,
            rail_sync_key: crate::render::RailKey::default(),
            rail_cache_gen: 0,
            composer,
            attach_root,
            thumbs: crate::attach::ThumbCache::default(),
            attach: crate::attach::AttachTray::default(),
            palette: None,
            menu: None,
            modal: None,
            mock_daemon: mock::MockDaemon::default(),
            config: MuxConfigDto::default(),
            config_raw: serde_json::Value::Null,
            settings_env,
            prefs,
            prefs_path,
            settings: None,
            hrn_binary: None,
            remote: crate::remote::RemoteView::default(),
            relay: crate::relay::RelayView::default(),
            updates: crate::updates::UpdateView::default(),
            start_env,
            daemon_start: DaemonStart::Idle,
            asks: HashMap::new(),
            mock_dir,
            toast: None,
            approval_seen: HashMap::new(),
            smoke: SmokeStats::default(),
            started: Instant::now(),
            emit,
            mock_seq: 1000,
            _pump: pump,
            _subs: vec![composer_sub, appearance_sub],
        };
        desk.apply_theme(window);
        if desk.opts.mock {
            desk.load_mock(cx);
        }
        if let (Some(env), Some(client)) = (desk.start_env.clone(), desk.client().cloned()) {
            streams::spawn_daemon_start(
                env,
                client,
                Some((mode, desk.prefs.autostart)),
                desk.emit.clone(),
            );
        }
        if desk.opts.smoke.is_none() {
            desk.init_updates(cx);
            desk.init_relay(cx);
        }
        if let Some(smoke) = desk.opts.smoke.clone() {
            desk.smoke.scroll_px = env_var("HRN_DESK_SMOKE_SCROLL")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.);
            desk.schedule_smoke(smoke, cx);
        }
        desk
    }

    fn load_mock(&mut self, cx: &mut Context<Self>) {
        self.store.set_caps(&mock::capabilities());
        self.set_config(mock::config());
        self.store.set_snapshot(mock::workspaces(), mock::tabs());
        for tab in mock::tabs() {
            let mut script = mock::tab_script(&tab.id);
            for env in &mut script {
                if let TabEvent::ApprovalRequested { request } = &mut env.event {
                    request.expires_at_ms = Some(now_ms() + 90_000);
                }
            }
            if !script.is_empty() {
                self.store.apply_tab_events(&tab.id, &script);
            }
        }
        self.load_mock_remote(cx);
        self.smoke.snapshots += 1;
        self.sync_asks(cx);
        self.select_default(cx);
    }

    pub fn client(&self) -> Option<&Client> {
        match &self.backend {
            Backend::Live(client) => Some(client),
            Backend::Mock => None,
        }
    }

    pub fn read_only(&self) -> bool {
        self.client().is_some_and(Client::is_read_only)
    }

    #[cfg(test)]
    fn on_core(&mut self, msg: CoreMsg, cx: &mut Context<Self>) {
        self.on_core_batch(vec![msg], cx);
    }

    /// Applies one drained tick of core messages and reconciles streams, asks, queue, and
    /// the stage list once at the end of the batch.
    fn on_core_batch(&mut self, batch: Vec<CoreMsg>, cx: &mut Context<Self>) {
        let mut sync = CoreSync::default();
        for msg in batch {
            self.apply_core_msg(msg, &mut sync, cx);
        }
        if sync.streams {
            self.sync_tab_streams();
        }
        if sync.asks {
            self.sync_asks(cx);
        }
        if sync.queue {
            self.pump_queue(cx);
        }
        if sync.list {
            self.sync_list();
        }
    }

    fn apply_core_msg(&mut self, msg: CoreMsg, sync: &mut CoreSync, cx: &mut Context<Self>) {
        match msg {
            CoreMsg::Connected {
                addr,
                protocol_version,
                health,
            } => {
                let changed = self.store.set_caps(&health.capabilities);
                self.store.connection = Connection::Live {
                    addr,
                    protocol_version,
                    version: health.version,
                };
                if self.remote.status.is_none() {
                    self.refresh_remote();
                }
                if changed {
                    sync.streams = true;
                }
                sync.queue = true;
                sync.list = true;
            }
            CoreMsg::Disconnected(err) => self.store.connection = Connection::Offline(err),
            CoreMsg::Reconnecting(err) => self.store.connection = Connection::Reconnecting(err),
            CoreMsg::Snapshot { workspaces, tabs } => {
                self.store.set_snapshot(workspaces, tabs);
                self.prune_closed_tabs();
                self.smoke.snapshots += 1;
                self.smoke
                    .first_snapshot_ms
                    .get_or_insert(self.started.elapsed().as_millis());
                sync.streams = true;
                sync.asks = true;
                sync.queue = true;
                sync.list = true;
                if self
                    .selected
                    .as_ref()
                    .is_none_or(|id| self.store.tab(id).is_none())
                {
                    self.select_default(cx);
                }
            }
            CoreMsg::Mux(env) => {
                self.smoke.mux_events += 1;
                if let MuxEvent::ConfigUpdated { config } = &env.event {
                    self.set_config(config.clone());
                }
                self.store.apply_mux(&env.event);
                if let MuxEvent::TabClosed { tab_id } = &env.event {
                    self.drop_tab_resources(tab_id);
                }
                sync.streams = true;
                sync.asks = true;
                sync.queue = true;
                sync.list = true;
            }
            // Left in the queue by a stream that was dropped since (or a tab closed earlier
            // in this batch): applying them could seed a timeline skipping prior history.
            CoreMsg::TabEvents { tab_id, stream, .. }
                if self.client().is_some()
                    && (self.store.tab(&tab_id).is_none()
                        || self.tab_streams.get(&tab_id).map(StreamHandle::id) != Some(stream)) => {
            }
            CoreMsg::TabEvents { tab_id, events, .. } => {
                self.smoke.tab_events += events.len() as u64;
                for env in &events {
                    if let TabEvent::TurnStart {
                        user_text,
                        client_msg_id,
                        ..
                    } = &env.event
                    {
                        self.queue
                            .on_turn_start(&tab_id, client_msg_id.as_deref(), user_text);
                    }
                }
                self.store.apply_tab_events(&tab_id, &events);
                if self.store.has_events(&tab_id) {
                    self.drop_transcript(&tab_id);
                }
                sync.streams = true;
                sync.asks = true;
                sync.queue = true;
                sync.list = true;
            }
            CoreMsg::Artifact {
                tab_id,
                artifact_id,
                result,
            } => {
                self.store.artifacts.finish(&tab_id, &artifact_id, result);
                if self.selected.as_deref() == Some(tab_id.as_str()) {
                    self.feed_layout_gen = self.feed_layout_gen.wrapping_add(1);
                    sync.list = true;
                }
            }
            CoreMsg::TabHistoryReset { tab_id } => {
                self.store.remove_timeline(&tab_id);
                sync.streams = true;
                sync.asks = true;
                sync.list = true;
            }
            CoreMsg::TabStreamClosed { error, .. } => {
                if error.is_some() {
                    self.smoke.tab_stream_errors += 1;
                }
            }
            CoreMsg::Transcript { tab_id, turns } => {
                self.smoke.transcript_updates += 1;
                self.transcripts.insert(tab_id, turns);
                sync.list = true;
            }
            CoreMsg::DaemonStart(progress) => self.on_daemon_start(progress, cx),
            CoreMsg::Config(config) => self.set_config(*config),
            CoreMsg::SettingsSaved { config, error } => self.on_settings_saved(config, error, cx),
            CoreMsg::Remote(msg) => self.on_remote(msg, cx),
            CoreMsg::MuxOpDone { op, result } => {
                self.on_op_done(&op, result, cx);
                sync.streams = true;
                sync.queue = true;
                sync.list = true;
            }
            CoreMsg::ActionDone { label, error } if label.starts_with(QUEUE_LABEL) => {
                let id = &label[QUEUE_LABEL.len()..];
                if let Some(err) = &error {
                    self.show_toast(format!("queued prompt not sent: {err}"), cx);
                }
                self.queue.on_send_result(id, error, now_ms());
                sync.queue = true;
                sync.list = true;
            }
            CoreMsg::ActionDone { label, error } => {
                if label == "answer" || label == "dismiss" {
                    for draft in self.asks.values_mut() {
                        draft.sending = false;
                    }
                }
                let text = match error {
                    Some(err) => format!("{label}: {err}"),
                    None => format!("{label}: sent"),
                };
                self.show_toast(text, cx);
            }
        }
    }

    /// A typed event stream per structured tab, and per PTY agent tab when the daemon tails
    /// their transcripts, while the tab is viewed, recently viewed or busy; resumed after the
    /// last event the store holds.
    fn sync_tab_streams(&mut self) {
        let Backend::Live(client) = &self.backend else {
            return;
        };
        let streaming: HashSet<String> = self.tab_streams.keys().cloned().collect();
        let wanted = self.store.wanted_streams(&self.recent_tabs, &streaming);
        let mut dropped = Vec::new();
        self.tab_streams.retain(|id, handle| {
            let keep = wanted.contains(id);
            if !keep {
                handle.cancel();
                dropped.push(id.clone());
            }
            keep
        });
        for id in dropped {
            // A PTY timeline stops updating once its stream goes, so it must not keep
            // shadowing the local transcript. Other idle tabs replay when viewed again.
            let tab = self.store.tab(&id);
            let gone = tab.is_none();
            let pty = tab.is_some_and(|t| !t.is_structured());
            if gone || pty || !self.recent_tabs.contains(&id) {
                self.store.remove_timeline(&id);
                self.store.artifacts.forget_tab(&id);
            }
        }
        for id in wanted {
            if !self.tab_streams.contains_key(&id) {
                let after_seq = self.store.timelines.get(&id).map_or(0, |t| t.last_seq);
                let known_seq = self.store.tab(&id).map_or(0, |t| t.last_seq);
                let handle = streams::spawn_tab_stream(
                    client.clone(),
                    id.clone(),
                    after_seq,
                    known_seq,
                    self.emit.clone(),
                );
                self.tab_streams.insert(id, handle);
            }
        }
    }

    fn select_default(&mut self, cx: &mut Context<Self>) {
        let wanted = self.opts.select.as_deref().map(str::to_lowercase);
        let chosen = wanted.as_deref().and_then(|w| {
            self.store
                .tabs
                .iter()
                .find(|t| t.id == w || t.title.to_lowercase().contains(w))
                .map(|t| t.id.clone())
        });
        if let Some(id) = chosen {
            if let Some(view) = self.opts.view {
                self.view_modes.insert(id.clone(), view);
            }
            self.select_tab(&id, cx);
            return;
        }
        let smoke_pty = self.opts.smoke.is_some() && !self.opts.mock;
        let pick = if smoke_pty {
            self.store
                .tabs
                .iter()
                .find(|t| t.has_pty())
                .map(|t| t.id.clone())
        } else {
            None
        };
        let pick = pick
            .or_else(|| self.store.inbox()[0].1.first().map(|t| t.id.clone()))
            .or_else(|| {
                self.store
                    .tabs
                    .iter()
                    .find(|t| t.effective_role() == hrn_desk_core::protocol::TabRole::Director)
                    .map(|t| t.id.clone())
            })
            .or_else(|| self.store.tabs.first().map(|t| t.id.clone()));
        if let Some(id) = pick {
            self.select_tab(&id, cx);
            if smoke_pty {
                self.set_view_mode(&id, ViewMode::Terminal, cx);
            }
        }
    }

    /// Structured events win, then the agent's own session log, then the flat chat history.
    pub fn tab_turns(&self, tab: &TabDto) -> Arc<Vec<Arc<Turn>>> {
        match self.store.timelines.get(&tab.id) {
            Some(timeline) if !timeline.turns.is_empty() => Arc::new(timeline.turns.clone()),
            _ => match self.transcripts.get(&tab.id) {
                Some(turns) if !turns.is_empty() => turns.clone(),
                _ => Arc::new(legacy_turns(&tab.chat_history)),
            },
        }
    }

    fn source_matches(&self, source: &TurnsSource, tab: &TabDto) -> bool {
        let timeline = self
            .store
            .timelines
            .get(&tab.id)
            .filter(|t| !t.turns.is_empty());
        let transcript = self.transcripts.get(&tab.id).filter(|t| !t.is_empty());
        match (source, timeline, transcript) {
            (TurnsSource::Timeline(g, s, v, n), Some(t), _) => {
                (t.generation, t.last_seq, t.version, t.turns.len()) == (*g, *s, *v, *n)
            }
            (TurnsSource::Transcript(p), None, Some(t)) => Arc::as_ptr(t) as usize == *p,
            (TurnsSource::Legacy(h), None, None) => *h == tab.chat_history,
            _ => false,
        }
    }

    fn turns_source(&self, tab: &TabDto) -> TurnsSource {
        match self.store.timelines.get(&tab.id) {
            Some(t) if !t.turns.is_empty() => {
                TurnsSource::Timeline(t.generation, t.last_seq, t.version, t.turns.len())
            }
            _ => match self.transcripts.get(&tab.id) {
                Some(turns) if !turns.is_empty() => {
                    TurnsSource::Transcript(Arc::as_ptr(turns) as usize)
                }
                _ => TurnsSource::Legacy(tab.chat_history.clone()),
            },
        }
    }

    /// Starts following the tab's session log when it lives on this machine.
    fn ensure_transcript(&mut self, tab: &TabDto) {
        let Some(path) = tab.transcript_path.clone() else {
            return;
        };
        if tab.is_structured()
            || self.store.caps.streams_tab(tab)
            || self.store.has_events(&tab.id)
            || !std::path::Path::new(&path).is_file()
        {
            return;
        }
        self.transcript_order.retain(|id| id != &tab.id);
        self.transcript_order.push(tab.id.clone());
        if !self.transcript_watches.contains_key(&tab.id) {
            let handle = streams::spawn_transcript_watch(tab.id.clone(), path, self.emit.clone());
            self.transcript_watches.insert(tab.id.clone(), handle);
        }
        while self.transcript_order.len() > MAX_TRANSCRIPTS {
            let old = self.transcript_order.remove(0);
            if let Some(handle) = self.transcript_watches.remove(&old) {
                handle.cancel();
            }
            self.transcripts.remove(&old);
        }
    }

    /// The daemon now streams this tab, so the local log reader is redundant.
    fn drop_transcript(&mut self, tab_id: &str) {
        if let Some(handle) = self.transcript_watches.remove(tab_id) {
            handle.cancel();
        }
        self.transcript_order.retain(|id| id != tab_id);
        self.transcripts.remove(tab_id);
    }

    fn drop_terminal(&mut self, tab_id: &str) {
        self.terminals.remove(tab_id);
        self.terminal_subs.remove(tab_id);
        self.terminal_order.retain(|id| id != tab_id);
    }

    fn drop_tab_resources(&mut self, tab_id: &str) {
        self.drop_terminal(tab_id);
        self.drop_transcript(tab_id);
        self.view_modes.remove(tab_id);
        self.recent_tabs.retain(|id| id != tab_id);
    }

    fn prune_closed_tabs(&mut self) {
        let closed: Vec<String> = self
            .terminals
            .keys()
            .chain(self.terminal_subs.keys())
            .chain(self.terminal_order.iter())
            .chain(self.transcript_watches.keys())
            .chain(self.transcript_order.iter())
            .chain(self.transcripts.keys())
            .chain(self.view_modes.keys())
            .chain(self.recent_tabs.iter())
            .filter(|id| self.store.tab(id).is_none())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for id in closed {
            self.drop_tab_resources(&id);
        }
    }

    /// Starts a lazy fetch of an artifact body for the selected tab.
    pub(crate) fn request_artifact(
        &mut self,
        tab_id: &str,
        artifact: &ArtifactRef,
        cx: &mut Context<Self>,
    ) {
        if !self.store.artifacts.begin(tab_id, &artifact.id) {
            return;
        }
        match &self.backend {
            Backend::Live(client) => streams::spawn_artifact_fetch(
                client.clone(),
                tab_id.to_owned(),
                artifact.id.clone(),
                ARTIFACT_FETCH_MAX_BYTES,
                self.emit.clone(),
            ),
            Backend::Mock => {
                let result = mock::artifact(tab_id, &artifact.id)
                    .ok_or_else(|| "not in the mock fleet".to_owned());
                self.store.artifacts.finish(tab_id, &artifact.id, result);
            }
        }
        cx.notify();
    }

    pub(crate) fn has_transcript(&self, tab: &TabDto) -> bool {
        tab.is_structured()
            || self.store.has_events(&tab.id)
            || !tab.chat_history.is_empty()
            || tab
                .transcript_path
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p).is_file())
    }

    /// 0..1 breathing phase for ambient indicators.
    pub(crate) fn pulse(&self) -> f32 {
        (self.started.elapsed().as_secs_f32() * 2.4).sin() * 0.5 + 0.5
    }

    /// One repaint after `interval`, so idle ambient motion never spins a frame loop.
    pub(crate) fn schedule_tick(&mut self, interval: Option<Duration>, cx: &mut Context<Self>) {
        let Some(interval) = interval else {
            return;
        };
        if self.tick_task.is_some() {
            return;
        }
        self.tick_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(interval).await;
            let _ = this.update(cx, |desk, cx| {
                desk.tick_task = None;
                desk.smoke.ticks += 1;
                cx.notify();
            });
        }));
    }

    /// Prompt tokens in use and the window size when known (cached on `sync_list`).
    pub(crate) fn context_usage(&self) -> Option<(u64, Option<u64>)> {
        self.cached_context
    }

    fn compute_context_usage(&self) -> Option<(u64, Option<u64>)> {
        let tab = self.selected_tab()?;
        let model = self.cached_model.as_deref();
        let table = model.and_then(hrn_desk_core::context::model_window);
        hrn_desk_core::context::indicator(self.store.timelines.get(&tab.id), &self.turns, table)
    }

    pub(crate) fn open_workspace(&mut self, id: String) {
        if self.open_workspaces.insert(id) {
            self.open_workspaces_gen = self.open_workspaces_gen.wrapping_add(1);
        }
    }

    pub(crate) fn toggle_workspace(&mut self, id: &str) {
        if !self.open_workspaces.remove(id) {
            self.open_workspaces.insert(id.to_owned());
        }
        self.open_workspaces_gen = self.open_workspaces_gen.wrapping_add(1);
    }

    pub(crate) fn on_feed_layout_changed(&mut self, cx: &mut Context<Self>) {
        self.feed_layout_gen = self.feed_layout_gen.wrapping_add(1);
        self.sync_list();
        cx.notify();
    }

    fn current_view_sig(&self, tab: &TabDto) -> ListViewSig {
        ListViewSig {
            layout_gen: self.feed_layout_gen,
            status: Some(tab.status),
            daemon_queued: tab.queued_prompts.len(),
            local_queued: self.queue.for_tab(&tab.id).count(),
            model: tab.model.clone(),
        }
    }

    pub fn selected_tab(&self) -> Option<&TabDto> {
        self.selected.as_deref().and_then(|id| self.store.tab(id))
    }

    pub fn view_mode(&self, tab: &TabDto) -> ViewMode {
        self.view_modes.get(&tab.id).copied().unwrap_or(
            if tab.has_pty() && !self.has_transcript(tab) {
                ViewMode::Terminal
            } else {
                ViewMode::Feed
            },
        )
    }

    /// Re-splices the stage list after the selected tab's turns or card expansions changed.
    pub fn sync_list(&mut self) {
        // Runs after every core message: events for other tabs must not copy this one's history.
        if let (Some(tab), Some(source)) = (self.selected_tab(), self.list_source.as_ref())
            && self.list_tab.as_deref() == Some(tab.id.as_str())
            && self.source_matches(source, tab)
            && self.list_view_sig == self.current_view_sig(tab)
        {
            return;
        }
        let Some(tab) = self.selected_tab().cloned() else {
            self.feed_smooth.cancel();
            self.jump_target = None;
            self.jump_focus = None;
            self.jump_flash = None;
            self.list.reset(0);
            self.rows.clear();
            self.all_message_stops.clear();
            self.reply_stops.clear();
            self.tool_meta.clear();
            self.turns = Arc::default();
            self.cached_model = None;
            self.cached_context = None;
            self.list_tab = None;
            self.list_source = None;
            self.list_view_sig = ListViewSig::default();
            return;
        };
        let same_tab = self.list_tab.as_deref() == Some(tab.id.as_str());
        let same_source = same_tab
            && self
                .list_source
                .as_ref()
                .is_some_and(|s| self.source_matches(s, &tab));
        self.list_source = Some(self.turns_source(&tab));
        self.list_view_sig = self.current_view_sig(&tab);
        if !same_source {
            self.turns = self.tab_turns(&tab);
        }
        if !same_tab {
            self.tool_meta.clear();
        }
        let rows = self.build_feed_rows();
        if !same_tab {
            self.clear_selection();
            self.feed_smooth.cancel();
            self.jump_target = None;
            self.jump_focus = None;
            self.jump_flash = None;
            self.feed_unseen = false;
            self.list.reset(rows.len());
            self.list_tab = Some(tab.id.clone());
        } else if let Some((range, count)) = splice_feed_rows(&self.rows, &rows) {
            let delta = count as isize - range.len() as isize;
            let adjust = |ix: usize| -> Option<usize> {
                if ix < range.start {
                    Some(ix)
                } else if ix >= range.end {
                    ix.checked_add_signed(delta)
                } else {
                    None
                }
            };
            self.jump_focus = self.jump_focus.and_then(adjust);
            self.jump_flash = self
                .jump_flash
                .and_then(|(ix, at)| adjust(ix).map(|new_ix| (new_ix, at)));
            if let Some(target) = self.jump_target {
                self.jump_target =
                    adjust(target.row_ix).map(|row_ix| JumpTarget { row_ix, ..target });
            }
            if !same_source
                && self.is_feed_scrolled_up()
                && range.end > self.list.logical_scroll_top().item_ix
            {
                self.feed_unseen = true;
            }
            self.list.splice(range, count);
        }
        self.rows = rows;
        self.all_message_stops =
            feed_message_stops(&self.rows, &self.turns, JumpFilter::AllMessages);
        self.reply_stops = feed_message_stops(&self.rows, &self.turns, JumpFilter::AgentReplies);
        self.cached_model = tab
            .model
            .clone()
            .or_else(|| self.turns.iter().rev().find_map(|t| t.model.clone()));
        self.cached_context = self.compute_context_usage();
    }

    /// Opacity (0..1) of the brief jump highlight for `row_ix`, or `0.0` when inactive.
    pub(crate) fn jump_flash_alpha(&self, row_ix: usize) -> f32 {
        match self.jump_flash {
            Some((ix, at)) if ix == row_ix => jump_flash_alpha(at.elapsed()),
            _ => 0.0,
        }
    }

    /// True when the feed is detached from the bottom tail (user scrolled up to read earlier turns).
    pub(crate) fn is_feed_scrolled_up(&self) -> bool {
        let count = self.list.item_count();
        count > 0 && self.list.logical_scroll_top().item_ix < count
    }

    /// Whether to show the scroll-to-bottom button this frame. Call only while the feed is
    /// being rendered.
    pub(crate) fn latest_button(&mut self, window: &Window) -> bool {
        if !self.is_feed_scrolled_up() {
            self.feed_unseen = false;
            return false;
        }
        let viewport = self.list.viewport_bounds();
        if let Some(last) = self.list.bounds_for_item(self.list.item_count() - 1) {
            let gap = f32::from(last.bottom() - viewport.bottom()) + self.last_feed_inset;
            let show = gap > LATEST_BUTTON_GAP_PX;
            self.feed_unseen &= show;
            return show;
        }
        // The last row has no height yet: estimate from the measured ones, and look again once
        // this frame's layout has measured it.
        let end = f32::from(self.list.max_offset_for_scrollbar().y) + self.last_feed_inset;
        let top = -f32::from(self.list.scroll_px_offset_for_scrollbar().y);
        let show = end - top > LATEST_BUTTON_GAP_PX;
        if !show {
            window.request_animation_frame();
        }
        show
    }

    fn feed_on_screen(&self) -> bool {
        self.settings.is_none()
            && self
                .selected_tab()
                .is_some_and(|t| self.view_mode(t) == ViewMode::Feed)
    }

    /// Runs a feed scroll key, or lets it through to the focused input when no feed is shown.
    fn feed_key(
        &mut self,
        cx: &mut Context<Self>,
        run: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        if self.feed_on_screen() {
            run(self, cx);
        } else {
            cx.propagate();
        }
    }

    /// Glides by `share` of the visible feed height (`+` down, `-` up).
    fn scroll_feed_by(&mut self, share: f32, cx: &mut Context<Self>) {
        let viewport_h = f32::from(self.list.viewport_bounds().size.height);
        let visible = (viewport_h - self.last_feed_inset).max(viewport_h * 0.25);
        if visible <= 0.0 {
            return;
        }
        if self.jump_target.take().is_some() {
            self.feed_smooth.cancel();
        }
        self.jump_focus = None;
        self.feed_smooth.push_step(visible * share, Instant::now());
        cx.notify();
    }

    fn scroll_feed_to_top(&mut self, cx: &mut Context<Self>) {
        self.jump_target = None;
        self.jump_focus = None;
        self.feed_smooth.cancel();
        self.list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// `(current_1based, total, can_prev, can_next)` for the compact message jump pill in the
    /// stage header; returns `None` when fewer than two navigable messages exist.
    pub(crate) fn message_nav_state(&self) -> Option<(usize, usize, bool, bool)> {
        let stops = &self.all_message_stops;
        if stops.len() < 2 {
            return None;
        }
        let count = self.list.item_count();
        let top = self.list.logical_scroll_top();
        let pinned_bottom = top.item_ix >= count;
        let focused = self.jump_target.map(|t| t.row_ix).or(self.jump_focus);
        let (cur, total) = current_stop_position(stops, top.item_ix, pinned_bottom, focused)?;
        let viewport = self.list.viewport_bounds();
        let last_offscreen = stops.last().is_some_and(|&last| {
            self.list
                .bounds_for_item(last)
                .is_some_and(|b| b.origin.y < viewport.origin.y - px(24.))
        });
        let can_prev = pick_jump_target(
            stops,
            top.item_ix,
            f32::from(top.offset_in_item),
            pinned_bottom,
            last_offscreen,
            focused,
            JumpDir::Prev,
        )
        .is_some();
        let can_next = pick_jump_target(
            stops,
            top.item_ix,
            f32::from(top.offset_in_item),
            pinned_bottom,
            last_offscreen,
            focused,
            JumpDir::Next,
        )
        .is_some();
        Some((cur, total, can_prev, can_next))
    }

    /// Jumps smoothly via Zen MSD physics to the previous/next user or agent message and flashes it.
    pub fn jump_message(&mut self, filter: JumpFilter, dir: JumpDir, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        let Some(tab) = self.selected_tab() else {
            return;
        };
        if self.view_mode(tab) != ViewMode::Feed {
            return;
        }
        let stops = match filter {
            JumpFilter::AllMessages => &self.all_message_stops,
            JumpFilter::AgentReplies => &self.reply_stops,
        };
        if stops.is_empty() {
            return;
        }
        let count = self.list.item_count();
        let top = self.list.logical_scroll_top();
        let pinned_bottom = top.item_ix >= count;
        let viewport = self.list.viewport_bounds();
        let viewport_h = f32::from(viewport.size.height);
        let focused = self.jump_target.map(|t| t.row_ix).or(self.jump_focus);
        let last_offscreen = stops.last().is_some_and(|&last| {
            self.list
                .bounds_for_item(last)
                .is_some_and(|b| b.origin.y < viewport.origin.y - px(24.))
        });
        let Some(target_row) = pick_jump_target(
            stops,
            top.item_ix,
            f32::from(top.offset_in_item),
            pinned_bottom,
            last_offscreen,
            focused,
            dir,
        ) else {
            return;
        };

        let now = Instant::now();
        self.jump_focus = Some(target_row);
        self.jump_flash = Some((target_row, now));

        if viewport_h <= 0.0 {
            self.list.scroll_to(ListOffset {
                item_ix: target_row,
                offset_in_item: px(0.),
            });
            self.jump_target = None;
            self.feed_smooth.cancel();
            cx.notify();
            return;
        }

        let desired_top = viewport.origin.y + px(JUMP_TOP_MARGIN_PX);
        if let Some(bounds) = self.list.bounds_for_item(target_row) {
            let err = f32::from(bounds.origin.y - desired_top);
            let going_down = err >= 0.0;
            self.jump_target = Some(JumpTarget {
                row_ix: target_row,
                going_down,
                started: now,
            });
            self.feed_smooth.retarget(err, now);
        } else {
            let cur_ix = if pinned_bottom { count } else { top.item_ix };
            let going_down = target_row > cur_ix;
            if target_row.abs_diff(cur_ix) > JUMP_MAX_GLIDE_ROWS {
                self.list.scroll_to(ListOffset {
                    item_ix: target_row,
                    offset_in_item: px(0.),
                });
                self.jump_target = None;
                self.feed_smooth.cancel();
            } else {
                self.jump_target = Some(JumpTarget {
                    row_ix: target_row,
                    going_down,
                    started: now,
                });
                let kick = if going_down {
                    viewport_h * 0.85
                } else {
                    -viewport_h * 0.85
                };
                self.feed_smooth.retarget(kick, now);
            }
        }
        cx.notify();
    }

    /// Snaps to the end of the feed and follows new output again.
    pub fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        self.jump_target = None;
        self.jump_focus = None;
        self.feed_smooth.cancel();
        self.list.scroll_to_end();
        cx.notify();
    }

    /// Advances active Zen/Firefox MSD scroll springs, active jump targets and flash fades using
    /// real wall-clock `dt`, requesting the next compositor frame while any animation is running.
    pub(crate) fn tick_smooth_scroll(&mut self, feed_inset: f32, window: &mut Window) {
        self.last_feed_inset = feed_inset;
        let now = Instant::now();
        let mut active = false;

        if self
            .jump_flash
            .is_some_and(|(_, at)| at.elapsed() >= JUMP_FLASH_DURATION)
        {
            self.jump_flash = None;
        }
        if self.jump_flash.is_some() {
            active = true;
        }

        if self.settings.is_none() {
            if let Some(target) = self.jump_target {
                let count = self.list.item_count();
                let viewport = self.list.viewport_bounds();
                let viewport_h = f32::from(viewport.size.height);
                let desired_top = viewport.origin.y + px(JUMP_TOP_MARGIN_PX);
                if target.row_ix >= count || viewport_h <= 0.0 {
                    self.jump_target = None;
                } else if let Some(item_bounds) = self.list.bounds_for_item(target.row_ix) {
                    let err = f32::from(item_bounds.origin.y - desired_top);
                    let top = self.list.logical_scroll_top();
                    let at_bottom = top.item_ix >= count && err > 0.0;
                    let at_top =
                        top.item_ix == 0 && f32::from(top.offset_in_item) <= 0.5 && err < 0.0;
                    let already_in_bottom_window = !target.going_down
                        && err > 0.0
                        && item_bounds.bottom() <= viewport.bottom();
                    if at_bottom
                        || at_top
                        || already_in_bottom_window
                        || (err.abs() <= 1.0 && !self.feed_smooth.is_active())
                    {
                        self.jump_target = None;
                        self.feed_smooth.cancel();
                    } else {
                        self.feed_smooth.retarget(err, now);
                    }
                } else {
                    let top = self.list.logical_scroll_top();
                    let overshot = (!target.going_down && top.item_ix < target.row_ix)
                        || (target.going_down
                            && top.item_ix > target.row_ix
                            && top.item_ix < count);
                    if overshot || target.started.elapsed() >= JUMP_GLIDE_TIMEOUT {
                        self.list.scroll_to(ListOffset {
                            item_ix: target.row_ix,
                            offset_in_item: px(0.),
                        });
                        self.jump_target = None;
                        self.feed_smooth.cancel();
                    } else if self.feed_smooth.remaining().abs() < viewport_h * 0.4 {
                        let kick = if target.going_down {
                            viewport_h * 0.85
                        } else {
                            -viewport_h * 0.85
                        };
                        self.feed_smooth.retarget(kick, now);
                    }
                }
            }

            active |= crate::scroll::apply_to_bottom_list(
                &mut self.feed_smooth,
                &self.list,
                feed_inset,
                now,
            );
            if let Some(target) = self.jump_target
                && !self.feed_smooth.is_active()
                && self.list.bounds_for_item(target.row_ix).is_some()
            {
                self.jump_target = None;
            }
        } else {
            self.feed_smooth.cancel();
            self.jump_target = None;
        }
        active |=
            crate::scroll::apply_to_scroll_handle(&mut self.fleet_smooth, &self.fleet_scroll, now);
        if let Some(settings) = self.settings.as_mut() {
            active |=
                crate::scroll::apply_to_scroll_handle(&mut settings.smooth, &settings.scroll, now);
        }
        if active {
            window.request_animation_frame();
        }
    }

    pub(crate) fn all_unfolded(&self) -> bool {
        self.fold
            .unwrap_or(self.prefs.full_reasoning && self.prefs.tool_cards == ToolCards::Expanded)
    }

    /// Flips between everything open and everything closed.
    pub fn fold_all(&mut self, cx: &mut Context<Self>) {
        self.fold = Some(!self.all_unfolded());
        self.reset_folds();
        cx.notify();
    }

    /// Drops per-item toggles after the defaults changed, and re-projects the feed list.
    pub(crate) fn reset_folds(&mut self) {
        self.expanded.clear();
        self.full_output.clear();
        self.feed_layout_gen = self.feed_layout_gen.wrapping_add(1);
        self.sync_list();
    }

    pub fn select_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.store.tab(id).is_none() {
            return;
        }
        self.selected = Some(id.to_owned());
        self.recent_tabs.retain(|t| t != id);
        self.recent_tabs.push(id.to_owned());
        if self.recent_tabs.len() > RECENT_STREAMS {
            self.recent_tabs.remove(0);
        }
        self.sync_tab_streams();
        self.store.mark_seen(id);
        if !self.expanded.is_empty() || !self.full_output.is_empty() {
            self.expanded.clear();
            self.full_output.clear();
            self.feed_layout_gen = self.feed_layout_gen.wrapping_add(1);
        }
        if let Some(ws) = self.store.tab(id).and_then(|t| t.workspace_id.clone()) {
            self.open_workspace(ws);
        }
        let tab = self.store.tab(id).cloned();
        if let Some(tab) = &tab {
            self.ensure_transcript(tab);
        }
        if let Some(tab) = tab
            && self.view_mode(&tab) == ViewMode::Terminal
        {
            self.ensure_terminal(&tab, cx);
        }
        self.sync_list();
        let target = self
            .store
            .tab(id)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.composer.update(cx, |input, _| {
            input.set_placeholder(format!("Message {target}"));
        });
        cx.notify();
    }

    pub fn set_view_mode(&mut self, id: &str, mode: ViewMode, cx: &mut Context<Self>) {
        self.view_modes.insert(id.to_owned(), mode);
        if mode == ViewMode::Terminal
            && let Some(tab) = self.store.tab(id).cloned()
        {
            self.ensure_terminal(&tab, cx);
        }
        cx.notify();
    }

    fn ensure_terminal(&mut self, tab: &TabDto, cx: &mut Context<Self>) {
        if !tab.has_pty() {
            return;
        }
        self.terminal_order.retain(|id| id != &tab.id);
        self.terminal_order.push(tab.id.clone());
        if !self.terminals.contains_key(&tab.id) {
            let source = match &self.backend {
                Backend::Live(client) => TermSource::Live {
                    client: client.clone(),
                    pane_id: tab.pane_id.clone(),
                    cols: tab.cols,
                    rows: tab.rows,
                },
                Backend::Mock => TermSource::Static {
                    bytes: mock::pane_bytes(&tab.pane_id),
                    cols: tab.cols.max(80),
                    rows: tab.rows.max(24),
                },
            };
            let term = cx.new(|cx| TerminalView::new(source, cx));
            let sub = cx.subscribe(&term, |_, _, _: &TermEvent, cx| cx.notify());
            self.terminal_subs.insert(tab.id.clone(), sub);
            self.terminals.insert(tab.id.clone(), term);
        }
        while self.terminal_order.len() > MAX_TERMINALS {
            let old = self.terminal_order.remove(0);
            self.drop_terminal(&old);
        }
    }

    /// Runs the same start as launch does, whatever the auto-start pref says.
    pub(crate) fn start_daemon(&mut self, cx: &mut Context<Self>) {
        if matches!(self.daemon_start, DaemonStart::Busy(_)) {
            return;
        }
        let (Some(env), Some(client)) = (self.start_env.clone(), self.client().cloned()) else {
            return;
        };
        self.daemon_start = DaemonStart::Busy("looking for hrn".into());
        streams::spawn_daemon_start(env, client, None, self.emit.clone());
        cx.notify();
    }

    fn on_daemon_start(&mut self, progress: Progress, cx: &mut Context<Self>) {
        self.daemon_start = match progress {
            Progress::Step(Step::WaitingForOtherDesk) => {
                DaemonStart::Busy("another hrn desk is starting it".into())
            }
            Progress::Step(Step::Spawning(exe)) => {
                DaemonStart::Busy(format!("launching {}", exe.display()))
            }
            Progress::Step(Step::Waiting { pid }) => {
                DaemonStart::Busy(format!("waiting for pid {pid} to write run.json"))
            }
            Progress::Done(Ok(autostart::Outcome::Started { pid })) => {
                self.show_toast(format!("Started hrn daemon, pid {pid}"), cx);
                DaemonStart::Idle
            }
            Progress::Done(Ok(autostart::Outcome::Running { .. })) => DaemonStart::Idle,
            Progress::Done(Err(err)) => DaemonStart::Failed(err),
        };
    }

    pub fn show_toast(&mut self, text: String, cx: &mut Context<Self>) {
        self.toast = Some((text, Instant::now()));
        self.toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |desk, cx| {
                desk.toast_task = None;
                if desk
                    .toast
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
                {
                    desk.toast = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    // ---- navigation ----

    fn fleet_order(&self) -> Vec<String> {
        self.store
            .fleet()
            .into_iter()
            .flat_map(|g| g.tabs.into_iter().map(|t| t.tab_id))
            .collect()
    }

    fn step_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let order = self.fleet_order();
        if order.is_empty() {
            return;
        }
        let at = self
            .selected
            .as_ref()
            .and_then(|id| order.iter().position(|t| t == id))
            .map_or(0, |i| {
                (i as isize + delta).rem_euclid(order.len() as isize) as usize
            });
        let id = order[at].clone();
        self.select_tab(&id, cx);
    }

    fn jump_workspace(&mut self, n: usize, cx: &mut Context<Self>) {
        let Some(ws) = self.store.workspaces.get(n).cloned() else {
            return;
        };
        let tabs: Vec<&TabDto> = self
            .store
            .tabs
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws.id.as_str()))
            .collect();
        let pick = tabs
            .iter()
            .min_by_key(|t| (self.store.priority(t), t.index))
            .map(|t| t.id.clone());
        self.open_workspace(ws.id);
        if let Some(id) = pick {
            self.select_tab(&id, cx);
        }
        cx.notify();
    }

    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.selected_tab().cloned() else {
            return;
        };
        if !tab.has_pty() {
            self.show_toast("no PTY pane on this tab".into(), cx);
            return;
        }
        let next = match self.view_mode(&tab) {
            ViewMode::Terminal => ViewMode::Feed,
            ViewMode::Feed => ViewMode::Terminal,
        };
        self.set_view_mode(&tab.id, next, cx);
        if next == ViewMode::Terminal {
            if let Some(term) = self.terminals.get(&tab.id) {
                window.focus(&term.focus_handle(cx), cx);
            }
        } else {
            window.focus(&self.focus, cx);
        }
    }

    // ---- actions against the daemon ----

    pub(crate) fn submit_composer(&mut self, to_parent: bool, steer: bool, cx: &mut Context<Self>) {
        let mut text = self.composer.read(cx).text().trim().to_owned();
        let has_attachments = !self.attach.items.is_empty();
        if text.is_empty() && !has_attachments {
            return;
        }
        let Some(tab) = self.selected_tab().cloned() else {
            return;
        };
        if !to_parent && tab.status == hrn_desk_core::protocol::TabStatus::Exited {
            self.show_toast(
                format!("{} has exited: restart it from its menu", tab.title),
                cx,
            );
            return;
        }
        let target = if to_parent {
            match self.store.parent_of(&tab.id) {
                Some(parent) => parent.clone(),
                None => {
                    self.show_toast("this tab has no parent".into(), cx);
                    return;
                }
            }
        } else {
            tab.clone()
        };
        if self.read_only() {
            self.show_toast("read-only session: prompt not sent".into(), cx);
            return;
        }
        let notify = to_parent.then(|| tab.id.clone());
        if has_attachments {
            let has_images = self.attach.items.iter().any(|a| a.is_image());
            if has_images {
                if !self.attach_supported() {
                    self.show_toast(
                        "this hrn daemon cannot take images: update hrn to attach them".into(),
                        cx,
                    );
                    return;
                }
                let items = self.attach.take();
                self.send_with_attachments(&target, text, notify, steer, items);
                self.composer.update(cx, |input, cx| input.set_text("", cx));
                self.sync_list();
                cx.notify();
                return;
            }
            let items = self.attach.take();
            crate::attach::append_file_markers(&mut text, &items);
        }
        if daemon_queues(&target, &self.store.caps) {
            self.send_to_daemon_queue(&target, text, notify, steer);
            self.composer.update(cx, |input, cx| input.set_text("", cx));
            self.pump_queue(cx);
            self.sync_list();
            cx.notify();
            return;
        }
        if is_busy(&target) || self.queue.for_tab(&target.id).next().is_some() {
            let id = self.queue.push(&target.id, &text, notify, now_ms());
            if steer {
                self.steer_queued(&id, cx);
            }
            self.composer.update(cx, |input, cx| input.set_text("", cx));
            self.pump_queue(cx);
            cx.notify();
            return;
        }
        match &self.backend {
            Backend::Live(client) => {
                let client = client.clone();
                let msg_id = format!("desk-{}", now_ms());
                let label = format!("prompt -> {}", target.title);
                let target_id = target.id.clone();
                streams::spawn_action(label, self.emit.clone(), move || {
                    client
                        .send_prompt(&target_id, &text, notify, msg_id, false)
                        .map_err(|e| e.to_string())
                });
            }
            Backend::Mock => self.mock_prompt(&target.id, &text),
        }
        self.composer.update(cx, |input, cx| input.set_text("", cx));
        self.sync_list();
        cx.notify();
    }

    /// The daemon queues it if the tab is busy and sends it when the turn ends; a steer
    /// interrupts the turn first.
    fn send_to_daemon_queue(
        &mut self,
        target: &TabDto,
        text: String,
        notify: Option<String>,
        steer: bool,
    ) {
        match &self.backend {
            Backend::Live(client) => {
                let client = client.clone();
                let msg_id = format!("desk-{}", now_ms());
                let label = format!("prompt -> {}", target.title);
                let target_id = target.id.clone();
                streams::spawn_action(label, self.emit.clone(), move || {
                    client
                        .send_prompt(&target_id, &text, notify, msg_id, steer)
                        .map_err(|e| e.to_string())
                });
            }
            Backend::Mock => {
                if !is_busy(target) && target.queued_prompts.is_empty() {
                    self.mock_prompt(&target.id, &text);
                    return;
                }
                self.mock_seq += 1;
                let mut tab = target.clone();
                let item = QueuedPromptDto {
                    id: format!("qp_{}", self.mock_seq),
                    prompt: text,
                    client_msg_id: None,
                    queued_at_ms: now_ms(),
                    steer,
                    attachments: Vec::new(),
                };
                if steer {
                    tab.queued_prompts.insert(0, item);
                    tab.status = TabStatus::Idle;
                } else {
                    tab.queued_prompts.push(item);
                }
                self.store
                    .apply_mux(&MuxEvent::TabUpdated { tab: Box::new(tab) });
            }
        }
    }

    /// The mock daemon's half of `prompt_queue`: a free tab takes its oldest queued prompt.
    fn drain_mock_daemon_queues(&mut self) -> bool {
        let ready: Vec<TabDto> = self
            .store
            .tabs
            .iter()
            .filter(|t| !t.queued_prompts.is_empty() && !is_busy(t))
            .cloned()
            .collect();
        for mut tab in ready.clone() {
            let item = tab.queued_prompts.remove(0);
            self.store.apply_mux(&MuxEvent::TabUpdated {
                tab: Box::new(tab.clone()),
            });
            self.mock_prompt(&tab.id, &item.prompt);
        }
        !ready.is_empty()
    }

    /// Posts each tab's oldest queued prompt once the tab can take it.
    pub(crate) fn pump_queue(&mut self, cx: &mut Context<Self>) {
        if matches!(self.backend, Backend::Mock) && self.drain_mock_daemon_queues() {
            self.sync_list();
        }
        if self.queue.is_empty() {
            return;
        }
        let now = now_ms();
        for tab_id in self.queue.tabs() {
            let tab = self.store.tab(&tab_id).cloned();
            self.queue.sweep(tab.as_ref(), &tab_id, now);
            let Some(tab) = tab else {
                continue;
            };
            let Some(prompt) = self.queue.next_ready(&tab, now).cloned() else {
                continue;
            };
            self.queue.mark_sending(&prompt.id);
            match &self.backend {
                Backend::Live(client) => {
                    let client = client.clone();
                    streams::spawn_action(
                        format!("{QUEUE_LABEL}{}", prompt.id),
                        self.emit.clone(),
                        move || {
                            client
                                .send_prompt(
                                    &prompt.tab_id,
                                    &prompt.text,
                                    prompt.notify_tab_id,
                                    prompt.id,
                                    false,
                                )
                                .map_err(|e| e.to_string())
                        },
                    );
                }
                Backend::Mock => {
                    self.mock_prompt(&prompt.tab_id, &prompt.text);
                    self.queue.on_send_result(&prompt.id, None, now);
                    self.queue
                        .on_turn_start(&prompt.tab_id, Some(&prompt.id), &prompt.text);
                }
            }
        }
        self.sync_list();
        if !self.queue.is_empty() && self.queue_task.is_none() {
            // Steer grace and unconfirmed sends run out without any daemon event.
            self.queue_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let _ = this.update(cx, |desk, cx| {
                    desk.queue_task = None;
                    desk.pump_queue(cx);
                    cx.notify();
                });
            }));
        }
    }

    /// The tab whose daemon-side queue holds `queued_id`.
    fn daemon_queue_tab(&self, queued_id: &str) -> Option<String> {
        self.store
            .tabs
            .iter()
            .find(|t| t.queued_prompts.iter().any(|q| q.id == queued_id))
            .map(|t| t.id.clone())
    }

    pub(crate) fn cancel_queued(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.queue.cancel(id) {
            self.sync_list();
            return;
        }
        if let Some(tab_id) = self.daemon_queue_tab(id) {
            self.run_op(
                MuxOp::CancelQueued {
                    id: tab_id,
                    queued_id: id.to_owned(),
                },
                cx,
            );
        }
    }

    /// "Steer now": interrupt the running turn as this tab and daemon allow, then deliver.
    pub(crate) fn steer_queued(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.queue.get(id).is_none() {
            if let Some(tab_id) = self.daemon_queue_tab(id) {
                self.run_op(
                    MuxOp::SteerQueued {
                        id: tab_id,
                        queued_id: id.to_owned(),
                    },
                    cx,
                );
                self.pump_queue(cx);
            }
            return;
        }
        let Some(tab) = self
            .queue
            .get(id)
            .and_then(|p| self.store.tab(&p.tab_id))
            .cloned()
        else {
            return;
        };
        let Some(op) = steer_op(&tab, &self.store.caps) else {
            self.show_toast(
                "this daemon cannot interrupt the tab: it stays queued".into(),
                cx,
            );
            return;
        };
        if !self.queue.steer(id, now_ms()) {
            return;
        }
        if is_busy(&tab) {
            self.run_op(op, cx);
        }
        self.pump_queue(cx);
    }

    pub(crate) fn can_steer(&self, tab: &TabDto) -> bool {
        steer_op(tab, &self.store.caps).is_some()
    }

    pub(crate) fn stop_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.selected.clone() {
            self.stop_tab(&id, cx);
        }
    }

    pub(crate) fn mock_prompt(&mut self, tab_id: &str, text: &str) {
        self.mock_seq += 1;
        let turn = format!("mt{}", self.mock_seq);
        let seq = self.store.timelines.get(tab_id).map_or(0, |t| t.last_seq);
        let env = |seq: u64, event: TabEvent| TabEventEnvelope {
            tab_id: tab_id.to_owned(),
            seq,
            generation: 1,
            timestamp_ms: now_ms(),
            turn_id: Some(turn.clone()),
            step_id: Some("s1".into()),
            sub_id: None,
            event,
        };
        let events = vec![
            env(
                seq + 1,
                TabEvent::TurnStart {
                    turn_id: turn.clone(),
                    user_text: text.to_owned(),
                    client_msg_id: None,
                },
            ),
            env(
                seq + 2,
                TabEvent::AssistantMessage {
                    text: "Demo mode: nothing was sent. Run without --mock to talk to the daemon."
                        .into(),
                    thinking: None,
                },
            ),
            env(
                seq + 3,
                TabEvent::TurnDone {
                    turn_id: turn.clone(),
                    model: None,
                    text: String::new(),
                    usage: None,
                    context_window: None,
                    context_used: None,
                },
            ),
        ];
        self.store.apply_tab_events(tab_id, &events);
    }

    /// The selected tab's own first pending approval. Other tabs' requests surface in INBOX
    /// only, so Y/A/N can never answer a request that is not on screen.
    pub fn tray_approval(&self) -> Option<(String, ApprovalRequest)> {
        let id = self.selected.as_deref()?;
        self.store
            .timelines
            .get(id)
            .and_then(|t| t.pending_approvals.first().cloned())
            .map(|r| (id.to_owned(), r))
    }

    pub fn always_scope(request: &ApprovalRequest) -> Option<ApprovalGrantScope> {
        [
            ApprovalGrantScope::ToolSession,
            ApprovalGrantScope::File,
            ApprovalGrantScope::Directory,
        ]
        .into_iter()
        .find(|s| request.choices.contains(s))
    }

    fn resolve_approval(&mut self, decision: ApprovalDecision, cx: &mut Context<Self>) {
        let Some((tab_id, request)) = self.tray_approval() else {
            return;
        };
        match &self.backend {
            Backend::Live(client) => {
                if client.is_read_only() {
                    self.show_toast("read-only session: decision not sent".into(), cx);
                    return;
                }
                let client = client.clone();
                let label = format!("{} {}", request.tool_name, decision_word(&decision));
                streams::spawn_action(label, self.emit.clone(), move || {
                    client
                        .approve(&tab_id, &request.id, decision)
                        .map_err(|e| e.to_string())
                });
            }
            Backend::Mock => {
                let seq = self.store.timelines.get(&tab_id).map_or(0, |t| t.last_seq) + 1;
                let env = TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: now_ms(),
                    turn_id: None,
                    step_id: None,
                    sub_id: None,
                    event: TabEvent::ApprovalResolved {
                        id: request.id.clone(),
                        decision,
                        resolved_by: Some("desk".into()),
                    },
                };
                self.store.apply_tab_events(&tab_id, &[env]);
                self.sync_list();
            }
        }
        cx.notify();
    }

    pub fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        window.focus(&self.focus, cx);
        if matches!(action, PaletteAction::Tab(_) | PaletteAction::Workspace(_)) {
            self.settings = None;
        }
        match action {
            PaletteAction::Tab(id) => self.select_tab(&id, cx),
            PaletteAction::Settings => self.open_settings(Section::General, window, cx),
            PaletteAction::Workspace(id) => {
                if let Some(n) = self.store.workspaces.iter().position(|w| w.id == id) {
                    self.jump_workspace(n, cx);
                }
            }
            PaletteAction::ToggleBlur => self.toggle_blur(window),
            PaletteAction::MarkAllSeen => {
                let ids: Vec<String> = self.store.tabs.iter().map(|t| t.id.clone()).collect();
                for id in ids {
                    self.store.mark_seen(&id);
                }
            }
            PaletteAction::Quit => cx.quit(),
            PaletteAction::FoldAll => self.fold_all(cx),
            PaletteAction::JumpMessage(filter, dir) => self.jump_message(filter, dir, cx),
            PaletteAction::JumpLatest => self.jump_to_latest(cx),
            PaletteAction::Control(control) => self.run_control(control, window, cx),
            PaletteAction::SwitchTransport(transport) => {
                self.post_tab_action("switch-transport", cx, move |client, tab| {
                    client.switch_transport(tab, transport, false)
                });
            }
            PaletteAction::Command(command) => {
                self.post_tab_action("command", cx, move |client, tab| {
                    client.command(tab, &command)
                });
            }
        }
        cx.notify();
    }

    fn post_tab_action(
        &mut self,
        label: &str,
        cx: &mut Context<Self>,
        f: impl FnOnce(&Client, &str) -> Result<(), hrn_desk_core::ClientError> + Send + 'static,
    ) {
        let Some(tab_id) = self.selected.clone() else {
            return;
        };
        match &self.backend {
            Backend::Live(client) if !client.is_read_only() => {
                let client = client.clone();
                streams::spawn_action(label.to_owned(), self.emit.clone(), move || {
                    f(&client, &tab_id).map_err(|e| e.to_string())
                });
            }
            Backend::Live(_) => self.show_toast(format!("read-only session: {label} not sent"), cx),
            Backend::Mock => self.show_toast(format!("demo: {label} skipped"), cx),
        }
    }

    pub fn palette_items(&self, query: &str) -> Vec<PaletteItem> {
        let mut items = Vec::new();
        for tab in &self.store.tabs {
            let ws = tab
                .workspace_id
                .as_deref()
                .and_then(|id| self.store.workspace(id))
                .map_or("", |w| w.name.as_str());
            items.push(PaletteItem {
                kind: "tab",
                label: tab.title.clone(),
                detail: [ws, tab.driver.badge()]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(" \u{00B7} "),
                action: PaletteAction::Tab(tab.id.clone()),
            });
        }
        for ws in &self.store.workspaces {
            items.push(PaletteItem {
                kind: "workspace",
                label: ws.name.clone(),
                detail: ws.git_branch.clone().unwrap_or_default(),
                action: PaletteAction::Workspace(ws.id.clone()),
            });
        }
        let cmd = |label: &str, detail: &str, action| PaletteItem {
            kind: "command",
            label: label.into(),
            detail: detail.into(),
            action,
        };
        let ctl = |label: &str, detail: &str, control| {
            cmd(label, detail, PaletteAction::Control(control))
        };
        items.push(ctl(
            "New tab",
            "Ctrl+T",
            Control::NewTab {
                workspace_id: self.selected_workspace(),
            },
        ));
        items.push(ctl("New workspace", "Ctrl+Shift+N", Control::NewWorkspace));
        let prunable = self.prunable_count();
        if prunable > 0 {
            items.push(ctl(
                "Prune exited",
                &format!("closes {prunable} exited"),
                Control::PruneExited,
            ));
        }
        if let Some(tab) = self.selected_tab() {
            let id = tab.id.clone();
            if tab.status == hrn_desk_core::protocol::TabStatus::Working && self.can_interrupt(tab)
            {
                items.push(ctl("Stop", &tab.title, Control::StopTab(id.clone())));
            }
            items.push(ctl("Rename tab", "F2", Control::RenameTab(id.clone())));
            items.push(ctl(
                "Restart tab",
                "resume in place",
                Control::RestartTab(id.clone()),
            ));
            items.push(ctl("Close tab", &tab.title, Control::CloseTab(id.clone())));
            if tab.has_pty() {
                items.push(ctl(
                    "Toggle Transcript/Terminal",
                    "Ctrl+`",
                    Control::ToggleView(id),
                ));
            }
        }
        if let Some(ws) = self
            .selected_workspace()
            .and_then(|id| self.store.workspace(&id))
        {
            let (sub, _) = self.subdirector_action(&ws.id);
            items.push(ctl(
                sub.label(),
                &ws.name,
                Control::SubDirector(ws.id.clone()),
            ));
            items.push(ctl(
                "Rename workspace",
                &ws.name,
                Control::RenameWorkspace(ws.id.clone()),
            ));
            items.push(ctl(
                "Close workspace",
                &ws.name,
                Control::CloseWorkspace(ws.id.clone()),
            ));
        }
        // Transport, compact and mode routes arrived with the structured-events daemon.
        let structured_daemon = self
            .store
            .caps
            .has(hrn_desk_core::protocol::CAP_TAB_EVENTS_SSE);
        if let Some(tab) = self.selected_tab().filter(|_| structured_daemon) {
            let caps = tab.capabilities.clone().unwrap_or_default();
            if tab.is_structured() && caps.switch_to_pty {
                items.push(cmd(
                    "Switch to terminal",
                    "restarts on a PTY",
                    PaletteAction::SwitchTransport(TabTransport::Pty),
                ));
            }
            if tab.transport.is_pty() {
                items.push(cmd(
                    "Switch to structured",
                    "restarts with typed events",
                    PaletteAction::SwitchTransport(TabTransport::Structured {
                        protocol: StructuredProtocol::HrnAcp,
                    }),
                ));
            }
            if caps.compact {
                items.push(cmd(
                    "Compact context",
                    "",
                    PaletteAction::Command(TabCommand::Compact),
                ));
            }
            if tab.is_structured() {
                for mode in ["plan", "default", "accept_edits"] {
                    items.push(cmd(
                        &format!("Mode: {mode}"),
                        "set_mode",
                        PaletteAction::Command(TabCommand::SetMode { mode: mode.into() }),
                    ));
                }
            }
        }
        if self
            .selected_tab()
            .is_some_and(|t| self.view_mode(t) == ViewMode::Feed)
            && !self.rows.is_empty()
        {
            items.push(cmd(
                "Previous message",
                "Alt+\u{2191}",
                PaletteAction::JumpMessage(JumpFilter::AllMessages, JumpDir::Prev),
            ));
            items.push(cmd(
                "Next message",
                "Alt+\u{2193}",
                PaletteAction::JumpMessage(JumpFilter::AllMessages, JumpDir::Next),
            ));
            items.push(cmd(
                "Previous agent reply",
                "Alt+Shift+\u{2191}",
                PaletteAction::JumpMessage(JumpFilter::AgentReplies, JumpDir::Prev),
            ));
            items.push(cmd(
                "Next agent reply",
                "Alt+Shift+\u{2193}",
                PaletteAction::JumpMessage(JumpFilter::AgentReplies, JumpDir::Next),
            ));
            if self.is_feed_scrolled_up() {
                items.push(cmd("Jump to latest", "Ctrl+End", PaletteAction::JumpLatest));
            }
        }
        items.push(cmd("Settings", "Ctrl+,", PaletteAction::Settings));
        items.push(cmd(
            if self.all_unfolded() {
                "Collapse all"
            } else {
                "Expand all"
            },
            "Ctrl+E",
            PaletteAction::FoldAll,
        ));
        items.push(cmd("Toggle blur", "B", PaletteAction::ToggleBlur));
        items.push(cmd(
            "Mark everything seen",
            "clears Done",
            PaletteAction::MarkAllSeen,
        ));
        items.push(cmd("Quit", "Ctrl+Q", PaletteAction::Quit));

        crate::palette::rank(items, query)
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new("Jump to a tab, workspace or command", false, cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |desk, input, event: &InputEvent, window, cx| {
                let query = input.read(cx).text().to_owned();
                let count = desk.palette_items(&query).len();
                match event {
                    InputEvent::Tab { .. } => {}
                    InputEvent::Changed => {
                        if let Some(p) = desk.palette.as_mut() {
                            p.selected = 0;
                        }
                    }
                    InputEvent::Up => {
                        if let Some(p) = desk.palette.as_mut() {
                            p.selected = p.selected.saturating_sub(1);
                        }
                    }
                    InputEvent::Down => {
                        if let Some(p) = desk.palette.as_mut() {
                            p.selected = (p.selected + 1).min(count.saturating_sub(1));
                        }
                    }
                    InputEvent::Cancel => {
                        desk.palette = None;
                        window.focus(&desk.focus, cx);
                    }
                    InputEvent::Submit { .. } => {
                        let selected = desk.palette.as_ref().map_or(0, |p| p.selected);
                        if let Some(item) = desk.palette_items(&query).into_iter().nth(selected) {
                            desk.run_palette_action(item.action, window, cx);
                        }
                    }
                    InputEvent::PasteImage(_) | InputEvent::PastePaths(_) => {}
                }
                cx.notify();
            },
        );
        window.focus(&input.focus_handle(cx), cx);
        self.palette = Some(PaletteState {
            input,
            selected: 0,
            _sub: sub,
        });
        cx.notify();
    }

    // ---- smoke ----

    fn schedule_smoke(&mut self, smoke: Smoke, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(smoke.seconds))
                .await;
            let _ = this.update(cx, |desk, cx| {
                let report = desk.smoke_report(cx);
                let text = serde_json::to_string_pretty(&report).unwrap_or_default();
                println!("{text}");
                if let Some(path) = &smoke.report {
                    let _ = std::fs::write(path, &text);
                }
                cx.quit();
            });
        })
        .detach();
    }

    fn since_launch_ms(&self) -> u128 {
        match smoke_t0() {
            Some(t0) => u128::from(now_ms()).saturating_sub(t0),
            None => self.started.elapsed().as_millis(),
        }
    }

    /// Per-frame smoke bookkeeping; returns the sink the end-of-paint marker writes to.
    pub(crate) fn smoke_frame(
        &mut self,
        window: &mut Window,
    ) -> std::rc::Rc<std::cell::RefCell<Vec<f32>>> {
        let at = self.since_launch_ms();
        self.smoke.first_frame_ms.get_or_insert(at);
        let content = !self.rows.is_empty()
            || self
                .selected
                .as_ref()
                .is_some_and(|id| self.terminals.contains_key(id));
        if content {
            self.smoke.first_content_ms.get_or_insert(at);
        }
        if self.smoke.scroll_px != 0. && !self.rows.is_empty() {
            let top = self.list.logical_scroll_top();
            let top = (top.item_ix, f32::from(top.offset_in_item));
            if self.smoke.last_scroll_top == Some(top) {
                self.smoke.scroll_px = -self.smoke.scroll_px;
            }
            self.smoke.last_scroll_top = Some(top);
            self.list.scroll_by(px(-self.smoke.scroll_px));
            window.request_animation_frame();
        }
        self.smoke.frame_ms.clone()
    }

    fn frame_stats(&self) -> serde_json::Value {
        // The first frames lay out the whole window and load fonts; they count as start-up.
        let mut ms: Vec<f32> = self
            .smoke
            .frame_ms
            .borrow()
            .iter()
            .skip(10)
            .copied()
            .collect();
        ms.sort_by(f32::total_cmp);
        let over = |limit: f32| ms.iter().filter(|m| **m > limit).count();
        serde_json::json!({
            "count": ms.len(),
            "p50": percentile(&ms, 0.5),
            "p95": percentile(&ms, 0.95),
            "p99": percentile(&ms, 0.99),
            "max": ms.last().copied().unwrap_or(0.),
            "over_8ms": over(8.),
            "over_16ms": over(16.),
        })
    }

    fn smoke_report(&self, cx: &App) -> serde_json::Value {
        let (connection, addr, protocol) = match &self.store.connection {
            Connection::Live {
                addr,
                protocol_version,
                ..
            } => ("live", addr.clone(), *protocol_version),
            Connection::Demo => ("demo", String::new(), 0),
            Connection::Offline(_) => ("offline", String::new(), 0),
            Connection::Reconnecting(_) => ("reconnecting", String::new(), 0),
            Connection::Connecting => ("connecting", String::new(), 0),
        };
        let terminal = self
            .selected
            .as_ref()
            .and_then(|id| self.terminals.get(id))
            .map(|t| {
                let t = t.read(cx);
                let text = t.model().screen_text();
                serde_json::json!({
                    "status": hrn_desk_term::view::status_label(t),
                    "writable": t.is_writable(),
                    "grid": [t.model().cols(), t.model().rows()],
                    "non_empty_rows": text.iter().filter(|r| !r.is_empty()).count(),
                })
            });
        let [(_, waiting), (_, errors), (_, done)] = self.store.inbox();
        serde_json::json!({
            "connection": connection,
            "addr": addr,
            "protocol_version": protocol,
            "capabilities": self.store.caps.iter().collect::<Vec<_>>(),
            "streamed_tabs": self.tab_streams.len(),
            "artifact_cache_bytes": self.store.artifacts.bytes(),
            "read_only": self.read_only(),
            "daemon_start": format!("{:?}", self.daemon_start),
            "workspaces": self.store.workspaces.len(),
            "tabs": self.store.tabs.len(),
            "structured_tabs": self.store.tabs.iter().filter(|t| t.is_structured()).count(),
            "pty_tabs": self.store.tabs.iter().filter(|t| t.has_pty()).count(),
            "inbox": {"waiting": waiting.len(), "errors": errors.len(), "done": done.len()},
            "fleet_groups": self.store.fleet().len(),
            "selected_view": self.selected_tab().map(|t| format!("{:?}", self.view_mode(t))),
            "terminal": terminal,
            "snapshots": self.smoke.snapshots,
            "first_snapshot_ms": self.smoke.first_snapshot_ms,
            "mux_events": self.smoke.mux_events,
            "tab_events": self.smoke.tab_events,
            "tab_stream_errors": self.smoke.tab_stream_errors,
            "frames": self.smoke.frames,
            "feed_turns": self.turns.len(),
            "feed_rows": self.rows.len(),
            "transcript_watches": self.transcript_watches.len(),
            "transcript_updates": self.smoke.transcript_updates,
            "ticks": self.smoke.ticks,
            "frame_ms": self.frame_stats(),
            "first_frame_ms": self.smoke.first_frame_ms,
            "first_content_ms": self.smoke.first_content_ms,
            "uptime_ms": self.started.elapsed().as_millis(),
        })
    }

    // ---- action handlers ----

    pub fn register_actions<E: InteractiveElement>(&self, el: E, cx: &mut Context<Self>) -> E {
        el.on_action(cx.listener(|desk, _: &TogglePalette, window, cx| {
            desk.modal = None;
            desk.menu = None;
            if desk.palette.take().is_some() {
                window.focus(&desk.focus, cx);
                cx.notify();
            } else {
                desk.open_palette(window, cx);
            }
        }))
        .on_action(cx.listener(|desk, _: &NextTab, _, cx| desk.step_tab(1, cx)))
        .on_action(cx.listener(|desk, _: &PrevTab, _, cx| desk.step_tab(-1, cx)))
        .on_action(cx.listener(|desk, _: &PrevMessage, _, cx| {
            desk.jump_message(JumpFilter::AllMessages, JumpDir::Prev, cx);
        }))
        .on_action(cx.listener(|desk, _: &NextMessage, _, cx| {
            desk.jump_message(JumpFilter::AllMessages, JumpDir::Next, cx);
        }))
        .on_action(cx.listener(|desk, _: &PrevReply, _, cx| {
            desk.jump_message(JumpFilter::AgentReplies, JumpDir::Prev, cx);
        }))
        .on_action(cx.listener(|desk, _: &NextReply, _, cx| {
            desk.jump_message(JumpFilter::AgentReplies, JumpDir::Next, cx);
        }))
        .on_action(cx.listener(|desk, _: &JumpLatest, _, cx| {
            desk.feed_key(cx, Self::jump_to_latest);
        }))
        .on_action(cx.listener(|desk, _: &ScrollTop, _, cx| {
            desk.feed_key(cx, Self::scroll_feed_to_top);
        }))
        .on_action(cx.listener(|desk, _: &ScrollStepUp, _, cx| {
            desk.feed_key(cx, |d, cx| d.scroll_feed_by(-SCROLL_STEP, cx));
        }))
        .on_action(cx.listener(|desk, _: &ScrollStepDown, _, cx| {
            desk.feed_key(cx, |d, cx| d.scroll_feed_by(SCROLL_STEP, cx));
        }))
        .on_action(cx.listener(|desk, _: &ScrollPageUp, _, cx| {
            desk.feed_key(cx, |d, cx| d.scroll_feed_by(-SCROLL_PAGE, cx));
        }))
        .on_action(cx.listener(|desk, _: &ScrollPageDown, _, cx| {
            desk.feed_key(cx, |d, cx| d.scroll_feed_by(SCROLL_PAGE, cx));
        }))
        .on_action(
            cx.listener(|desk, _: &ToggleTerminal, window, cx| desk.toggle_terminal(window, cx)),
        )
        .on_action(cx.listener(|desk, _: &Dismiss, window, cx| {
            let layered = desk.modal.is_some()
                || desk.menu.is_some()
                || desk.palette.is_some()
                || desk.relay.state.open;
            if !layered && desk.clear_selection() {
                cx.notify();
                return;
            }
            desk.modal = None;
            desk.menu = None;
            desk.palette = None;
            desk.close_relay_inbox();
            desk.toast = None;
            if !layered {
                desk.close_settings(window, cx);
            }
            window.focus(&desk.focus, cx);
            cx.notify();
        }))
        .on_action(cx.listener(|desk, _: &ToggleBlur, window, cx| {
            desk.toggle_blur(window);
            cx.notify();
        }))
        .on_action(cx.listener(|desk, _: &Approve, _, cx| {
            desk.resolve_approval(
                ApprovalDecision::Approve {
                    scope: ApprovalGrantScope::Once,
                },
                cx,
            );
        }))
        .on_action(cx.listener(|desk, _: &ApproveAlways, _, cx| {
            if let Some(scope) = desk
                .tray_approval()
                .and_then(|(_, r)| Self::always_scope(&r))
            {
                desk.resolve_approval(ApprovalDecision::Approve { scope }, cx);
            }
        }))
        .on_action(
            cx.listener(|desk, _: &Deny, _, cx| desk.resolve_approval(ApprovalDecision::Deny, cx)),
        )
        .on_action(cx.listener(|desk, _: &FocusComposer, window, cx| {
            window.focus(&desk.composer.focus_handle(cx), cx);
        }))
        .on_action(|_: &Quit, _, cx| cx.quit())
        .on_action(cx.listener(|desk, _: &NewTab, window, cx| {
            let workspace_id = desk.selected_workspace();
            desk.run_control(Control::NewTab { workspace_id }, window, cx);
        }))
        .on_action(cx.listener(|desk, _: &NewWorkspace, window, cx| {
            desk.run_control(Control::NewWorkspace, window, cx);
        }))
        .on_action(cx.listener(|desk, _: &FoldAll, _, cx| desk.fold_all(cx)))
        .on_action(cx.listener(|desk, _: &CopySelection, _, cx| desk.copy_selection(cx)))
        .on_action(cx.listener(|desk, _: &ZoomIn, window, cx| {
            desk.zoom_step(hrn_desk_core::settings::UI_SCALE_STEP, window, cx);
        }))
        .on_action(cx.listener(|desk, _: &ZoomOut, window, cx| {
            desk.zoom_step(-hrn_desk_core::settings::UI_SCALE_STEP, window, cx);
        }))
        .on_action(cx.listener(|desk, _: &ZoomReset, window, cx| {
            desk.set_ui_scale(1.0, true, window, cx);
        }))
        .on_action(cx.listener(|desk, _: &OpenSettings, window, cx| {
            if desk.settings.is_some() {
                desk.close_settings(window, cx);
            } else {
                desk.open_settings(Section::General, window, cx);
            }
        }))
        .on_action(cx.listener(|desk, _: &RenameTab, window, cx| {
            if let Some(id) = desk.selected.clone() {
                desk.run_control(Control::RenameTab(id), window, cx);
            }
        }))
        .on_action(cx.listener(|d, _: &Ws1, _, cx| d.jump_workspace(0, cx)))
        .on_action(cx.listener(|d, _: &Ws2, _, cx| d.jump_workspace(1, cx)))
        .on_action(cx.listener(|d, _: &Ws3, _, cx| d.jump_workspace(2, cx)))
        .on_action(cx.listener(|d, _: &Ws4, _, cx| d.jump_workspace(3, cx)))
        .on_action(cx.listener(|d, _: &Ws5, _, cx| d.jump_workspace(4, cx)))
        .on_action(cx.listener(|d, _: &Ws6, _, cx| d.jump_workspace(5, cx)))
        .on_action(cx.listener(|d, _: &Ws7, _, cx| d.jump_workspace(6, cx)))
        .on_action(cx.listener(|d, _: &Ws8, _, cx| d.jump_workspace(7, cx)))
        .on_action(cx.listener(|d, _: &Ws9, _, cx| d.jump_workspace(8, cx)))
    }
}

fn decision_word(decision: &ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Approve {
            scope: ApprovalGrantScope::Once,
        } => "approved",
        ApprovalDecision::Approve { .. } => "approved always",
        ApprovalDecision::Deny | ApprovalDecision::DenyAndSend { .. } => "denied",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn mock_desk(cx: &mut TestAppContext) -> (Entity<Desk>, &mut VisualTestContext) {
        cx.update(bind_keys);
        let opts = Options {
            mock: true,
            read_only: false,
            blur: false,
            blur_override: Some(false),
            profile: None,
            smoke: None,
            select: None,
            view: None,
            addr: None,
            run_file: None,
            theme: None,
        };
        cx.add_window_view(|window, cx| Desk::new(opts, window, cx))
    }

    fn pending(desk: &Entity<Desk>, tab: &str, cx: &mut VisualTestContext) -> usize {
        desk.read_with(cx, |d, _| {
            d.store
                .timelines
                .get(tab)
                .map_or(0, |t| t.pending_approvals.len())
        })
    }

    #[gpui::test]
    fn events_for_another_tab_leave_the_selected_feed_alone(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let turn_start = |tab: &str, seq: u64| TabEventEnvelope {
                tab_id: tab.to_owned(),
                seq,
                generation: 1,
                timestamp_ms: 0,
                turn_id: Some("t-new".into()),
                step_id: None,
                sub_id: None,
                event: TabEvent::TurnStart {
                    turn_id: "t-new".into(),
                    user_text: "next".into(),
                    client_msg_id: None,
                },
            };
            d.select_tab("tab_core_dag", cx);
            let before = d.turns.clone();
            assert!(!before.is_empty());

            let seq = d
                .store
                .timelines
                .get("tab_core_sd")
                .map_or(0, |t| t.last_seq)
                + 1;
            let events = vec![turn_start("tab_core_sd", seq)];
            d.on_core(
                CoreMsg::TabEvents {
                    tab_id: "tab_core_sd".into(),
                    events,
                    stream: 0,
                },
                cx,
            );
            assert!(
                Arc::ptr_eq(&before, &d.turns),
                "the selected feed was rebuilt"
            );

            let seq = d.store.timelines["tab_core_dag"].last_seq + 1;
            let events = vec![turn_start("tab_core_dag", seq)];
            d.on_core(
                CoreMsg::TabEvents {
                    tab_id: "tab_core_dag".into(),
                    events,
                    stream: 0,
                },
                cx,
            );
            assert_eq!(d.turns.len(), before.len() + 1);
        });
    }

    #[gpui::test]
    fn tray_shows_only_the_selected_tabs_approval(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        assert_eq!(pending(&desk, "tab_core_dag", cx), 1);
        desk.update(cx, |d, cx| d.select_tab("tab_ops_tf", cx));
        desk.read_with(cx, |d, _| {
            assert!(d.tray_approval().is_none());
            let inbox = d.store.inbox();
            assert!(
                inbox
                    .iter()
                    .flat_map(|(_, tabs)| tabs)
                    .any(|t| t.id == "tab_core_dag"),
                "INBOX keeps the foreign request"
            );
        });
        desk.update(cx, |d, cx| d.select_tab("tab_core_dag", cx));
        desk.read_with(cx, |d, _| {
            let (tab, request) = d.tray_approval().expect("own approval");
            assert_eq!(
                (tab.as_str(), request.id.as_str()),
                ("tab_core_dag", "ap_1")
            );
        });
    }

    #[gpui::test]
    fn y_a_n_never_answer_a_hidden_tabs_request(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            d.select_tab("tab_ops_tf", cx);
            window.focus(&d.focus, cx);
        });
        for keys in ["y", "a", "n"] {
            cx.simulate_keystrokes(keys);
            assert_eq!(pending(&desk, "tab_core_dag", cx), 1, "{keys} leaked");
        }
        cx.dispatch_action(Approve);
        cx.dispatch_action(ApproveAlways);
        cx.dispatch_action(Deny);
        assert_eq!(pending(&desk, "tab_core_dag", cx), 1);

        desk.update_in(cx, |d, window, cx| {
            d.select_tab("tab_core_dag", cx);
            window.focus(&d.focus, cx);
        });
        cx.simulate_keystrokes("n");
        assert_eq!(pending(&desk, "tab_core_dag", cx), 0);
    }

    #[gpui::test]
    fn ctrl_c_copies_the_transcript_selection_and_escape_clears_it(cx: &mut TestAppContext) {
        use crate::select::{Caret, Selection};
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            d.select_tab("tab_ops_tf", cx);
            window.focus(&d.focus, cx);
            let ti = d.turns.len() - 1;
            let segs = d.turn_segments(ti);
            let prompt = &segs[0];
            let para = segs.iter().find(|s| s.key.step > 0).unwrap();
            assert!(para.text.starts_with("Plan for staging"));
            let list = &segs[2];
            *d.sel.borrow_mut() = crate::select::State {
                selection: Some(Selection::new(
                    Caret {
                        seg: list.key,
                        offset: 8,
                    },
                    Caret {
                        seg: prompt.key,
                        offset: 3,
                    },
                )),
                ..Default::default()
            };
        });
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
        assert!(
            copied.starts_with("apply iam only\n\nPlan for staging is ready."),
            "{copied}"
        );
        assert!(copied.ends_with("before apply:\n\n- network:"), "{copied}");
        cx.simulate_keystrokes("escape");
        assert!(desk.read_with(cx, |d, _| d.sel.borrow().selection.is_none()));
    }

    #[gpui::test]
    fn ctrl_c_copies_daemon_error_and_respects_composer_text(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            window.focus(&d.focus, cx);
            d.daemon_start = DaemonStart::Failed(hrn_desk_core::autostart::StartError::Exited {
                code: 1,
                log: "missing [roles] table with a `default` model alias".into(),
            });
            d.sel.borrow_mut().selection = None;
        });
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        assert!(
            copied.contains("missing [roles] table with a `default` model alias"),
            "unexpected clipboard text: {copied}"
        );

        // When composer is focused with text, Ctrl+C copies composer text instead of the error.
        desk.update(cx, |d, cx| {
            d.composer
                .update(cx, |inp, cx| inp.set_text("hello composer", cx));
        });
        cx.update(|window, cx| {
            let fh = desk.read(cx).composer.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        });
        cx.simulate_keystrokes("ctrl-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("hello composer")
        );

        // Connection::Offline with no selected tab also copies full error text.
        desk.update(cx, |d, _| {
            d.daemon_start = DaemonStart::Idle;
            d.selected = None;
            d.store.connection = Connection::Offline("connect refused on 127.0.0.1:41999".into());
        });
        cx.update(|window, cx| {
            let fh = desk.read(cx).focus.clone();
            window.focus(&fh, cx);
        });
        cx.simulate_keystrokes("ctrl-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("connect refused on 127.0.0.1:41999")
        );
    }

    #[gpui::test]
    fn ui_scale_shortcuts_zoom_reset_and_update_theme_scale(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| window.focus(&d.focus, cx));
        assert_eq!(desk.read_with(cx, |d, _| d.prefs.ui_scale), 1.0);
        cx.simulate_keystrokes("ctrl-=");
        assert!((desk.read_with(cx, |d, _| d.prefs.ui_scale) - 1.05).abs() < 1e-4);
        assert!((crate::theme::ui_scale() - 1.05).abs() < 1e-4);
        cx.simulate_keystrokes("ctrl-=");
        assert!((desk.read_with(cx, |d, _| d.prefs.ui_scale) - 1.10).abs() < 1e-4);
        cx.simulate_keystrokes("ctrl--");
        assert!((desk.read_with(cx, |d, _| d.prefs.ui_scale) - 1.05).abs() < 1e-4);
        cx.simulate_keystrokes("ctrl-0");
        assert!((desk.read_with(cx, |d, _| d.prefs.ui_scale) - 1.00).abs() < 1e-4);
        assert!((crate::theme::ui_scale() - 1.00).abs() < 1e-4);
    }

    fn open_asks(desk: &Entity<Desk>, tab: &str, cx: &mut VisualTestContext) -> usize {
        desk.read_with(cx, |d, _| {
            d.store
                .timelines
                .get(tab)
                .map_or(0, |t| t.pending_asks.len())
        })
    }

    #[gpui::test]
    fn an_ask_is_answered_only_from_its_own_tab(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        assert_eq!(open_asks(&desk, "tab_core_sd", cx), 1);
        let answer = serde_json::json!({"first": "caps"});
        desk.update(cx, |d, cx| {
            d.select_tab("tab_ops_tf", cx);
            assert!(!d.answer_ask("tab_core_sd", "ask_1", Some(answer.clone()), cx));
            // A request id from another tab never matches the selected one either.
            d.select_tab("tab_core_dag", cx);
            assert!(!d.answer_ask("tab_core_dag", "ask_1", None, cx));
        });
        assert_eq!(open_asks(&desk, "tab_core_sd", cx), 1);
        desk.update(cx, |d, cx| {
            d.select_tab("tab_core_sd", cx);
            assert!(d.asks.contains_key("ask_1"));
            assert!(d.answer_ask("tab_core_sd", "ask_1", Some(answer), cx));
            assert!(!d.asks.contains_key("ask_1"), "draft goes with the form");
        });
        assert_eq!(open_asks(&desk, "tab_core_sd", cx), 0);
    }

    #[gpui::test]
    fn an_ask_with_a_missing_required_answer_stays_open(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            d.select_tab("tab_core_sd", cx);
            d.asks.get_mut("ask_1").unwrap().picks[0].clear();
            d.submit_ask("tab_core_sd", "ask_1", cx);
            assert!(d.asks["ask_1"].error.is_some());
        });
        assert_eq!(open_asks(&desk, "tab_core_sd", cx), 1);
    }

    #[gpui::test]
    fn a_prompt_to_a_busy_tab_queues_and_steer_delivers_it(cx: &mut TestAppContext) {
        use hrn_desk_core::protocol::TabStatus;
        use hrn_desk_core::queue::QueueState;
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let older: Vec<String> = mock::capabilities()
                .into_iter()
                .filter(|c| c != hrn_desk_core::protocol::CAP_PROMPT_QUEUE)
                .collect();
            d.store.set_caps(&older);
            d.select_tab("tab_core_dag", cx);
            assert_eq!(d.selected_tab().unwrap().status, TabStatus::WaitingInput);
            let turns = d.turns.len();
            d.composer
                .update(cx, |c, cx| c.set_text("cap first, then replay", cx));
            d.submit_composer(false, false, cx);
            assert!(d.composer.read(cx).text().is_empty(), "the composer clears");
            assert_eq!(d.turns.len(), turns, "nothing sent yet");
            let queued: Vec<_> = d.queue.for_tab("tab_core_dag").cloned().collect();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].state, QueueState::Waiting);
            assert!(d.can_steer(d.selected_tab().unwrap()));

            d.composer.update(cx, |c, cx| c.set_text("dropped", cx));
            d.submit_composer(false, false, cx);
            let second = d.queue.for_tab("tab_core_dag").nth(1).unwrap().id.clone();
            assert!(d.queue.cancel(&second));

            d.steer_queued(&queued[0].id, cx);
            assert_eq!(d.selected_tab().unwrap().status, TabStatus::Idle);
            assert!(d.queue.is_empty(), "delivered once the turn stopped");
            assert_eq!(d.turns.len(), turns + 1);
            assert_eq!(d.turns.last().unwrap().user_text, "cap first, then replay");
        });
    }

    #[gpui::test]
    fn tray_previews_decode_off_the_ui_thread_and_bad_ones_stay_blank(cx: &mut TestAppContext) {
        use crate::attach::Thumb;
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let png =
                gpui::Image::from_bytes(gpui::ImageFormat::Png, crate::attach::PNG_3X2.to_vec());
            d.paste_image(&png, cx);
            let cut = gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                crate::attach::PNG_3X2[..40].to_vec(),
            );
            d.paste_image(&cut, cx);
            assert!(matches!(d.attach.items[0].thumb(), Some(Thumb::Pending)));
        });
        cx.run_until_parked();
        desk.update(cx, |d, _| {
            assert!(matches!(d.attach.items[0].thumb(), Some(Thumb::Ready(_))));
            assert!(matches!(d.attach.items[1].thumb(), Some(Thumb::Failed)));
        });
    }

    #[gpui::test]
    fn pasted_images_go_out_with_the_prompt_and_show_in_the_bubble(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let idle = d
                .store
                .tabs
                .iter()
                .find(|t| {
                    !hrn_desk_core::ops::is_busy(t)
                        && t.queued_prompts.is_empty()
                        && t.status != hrn_desk_core::protocol::TabStatus::Exited
                })
                .map(|t| t.id.clone())
                .expect("an idle mock tab");
            d.select_tab(&idle, cx);
            let png =
                gpui::Image::from_bytes(gpui::ImageFormat::Png, crate::attach::PNG_3X2.to_vec());
            d.paste_image(&png, cx);
            d.paste_image(&png, cx);
            assert_eq!(d.attach.items.len(), 2);
            assert_eq!(d.attach.items[0].name, "pasted-1.png");
            d.remove_attachment(1, cx);

            let bad = gpui::Image::from_bytes(gpui::ImageFormat::Bmp, b"BM\0\0".to_vec());
            d.paste_image(&bad, cx);
            assert_eq!(d.attach.items.len(), 1);
            assert!(
                d.attach
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("not a PNG")
            );

            let turns = d.turns.len();
            d.submit_composer(false, false, cx);
            assert!(d.attach.items.is_empty(), "the tray empties on send");
            assert_eq!(d.turns.len(), turns + 1, "an image alone is a prompt");
            let turn = d.turns.last().unwrap();
            assert_eq!(turn.user_text, "");
            assert_eq!(turn.images.len(), 1);
            let root = d.mock_dir.clone().unwrap_or_else(std::env::temp_dir);
            assert!(crate::attach::preview_path(&turn.images[0], &root, &idle).is_some());
            assert!(std::path::Path::new(&turn.images[0]).is_file());

            d.paste_image(&png, cx);
            d.composer
                .update(cx, |c, cx| c.set_text("what is on it?", cx));
            d.submit_composer(false, false, cx);
            let turn = d.turns.last().unwrap();
            assert_eq!(turn.user_text, "what is on it?");
            assert_eq!((turn.images.len(), turn.attachments), (1, 1));
        });
    }

    #[gpui::test]
    fn dropped_documents_and_mixed_attachments_send_with_file_markers(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("desk-doc-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let md = dir.join("notes.md");
        let pdf = dir.join("spec.pdf");
        let zip = dir.join("bundle.zip");
        let png = dir.join("shot.png");
        std::fs::write(&md, "# notes\n").expect("md");
        std::fs::write(&pdf, b"%PDF-1.7\n").expect("pdf");
        std::fs::write(&zip, b"PK\x03\x04").expect("zip");
        std::fs::write(&png, crate::attach::PNG_3X2).expect("png");

        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let idle = d
                .store
                .tabs
                .iter()
                .find(|t| {
                    !hrn_desk_core::ops::is_busy(t)
                        && t.queued_prompts.is_empty()
                        && t.status != hrn_desk_core::protocol::TabStatus::Exited
                })
                .map(|t| t.id.clone())
                .expect("an idle mock tab");
            d.select_tab(&idle, cx);

            // Documents alone (no text, no images) submit cleanly.
            d.drop_paths(&[md.clone(), pdf.clone(), zip.clone()], cx);
            assert_eq!(d.attach.items.len(), 3);
            assert!(d.attach.error.is_none());
            let turns = d.turns.len();
            d.submit_composer(false, false, cx);
            assert!(d.attach.items.is_empty());
            assert_eq!(d.turns.len(), turns + 1);
            let turn = d.turns.last().unwrap();
            assert_eq!(turn.user_text, "");
            assert_eq!(turn.files.len(), 3);
            assert!(turn.images.is_empty());
            assert_eq!(turn.attachments, 3);
            assert!(turn.files[0].ends_with("notes.md"));
            assert!(turn.files[1].ends_with("spec.pdf"));
            assert!(turn.files[2].ends_with("bundle.zip"));

            // Mixed document + image + prompt text.
            d.drop_paths(&[md.clone(), png.clone()], cx);
            assert_eq!(d.attach.items.len(), 2);
            d.composer
                .update(cx, |c, cx| c.set_text("summarize both", cx));
            d.submit_composer(false, false, cx);
            let turn = d.turns.last().unwrap();
            assert_eq!(turn.user_text, "summarize both");
            assert_eq!(
                (turn.files.len(), turn.images.len(), turn.attachments),
                (1, 1, 2)
            );
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_prompt_queue_daemon_holds_the_queue_and_the_desk_steers_it(cx: &mut TestAppContext) {
        use hrn_desk_core::protocol::TabStatus;
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            d.select_tab("tab_core_dag", cx);
            assert_eq!(d.selected_tab().unwrap().status, TabStatus::WaitingInput);
            let turns = d.turns.len();
            for text in ["cap first, then replay", "dropped"] {
                d.composer.update(cx, |c, cx| c.set_text(text, cx));
                d.submit_composer(false, false, cx);
            }
            assert!(d.composer.read(cx).text().is_empty(), "the composer clears");
            assert!(d.queue.is_empty(), "no second copy on the desk side");
            assert_eq!(d.turns.len(), turns, "nothing sent yet");
            let queued = d.selected_tab().unwrap().queued_prompts.clone();
            assert_eq!(
                queued.iter().map(|q| q.prompt.as_str()).collect::<Vec<_>>(),
                ["cap first, then replay", "dropped"]
            );
            assert!(d.can_steer(d.selected_tab().unwrap()));

            d.cancel_queued(&queued[1].id, cx);
            assert_eq!(d.selected_tab().unwrap().queued_prompts.len(), 1);

            d.steer_queued(&queued[0].id, cx);
            let tab = d.selected_tab().unwrap();
            assert_eq!(tab.status, TabStatus::Idle);
            assert!(
                tab.queued_prompts.is_empty(),
                "delivered once the turn stopped"
            );
            assert_eq!(d.turns.len(), turns + 1);
            assert_eq!(d.turns.last().unwrap().user_text, "cap first, then replay");

            let mut busy = d.selected_tab().unwrap().clone();
            busy.status = TabStatus::Working;
            d.store.apply_mux(&MuxEvent::TabUpdated {
                tab: Box::new(busy),
            });
            d.composer
                .update(cx, |c, cx| c.set_text("stop, do this", cx));
            d.submit_composer(false, true, cx);
            assert!(d.selected_tab().unwrap().queued_prompts.is_empty());
            assert_eq!(
                d.turns.last().unwrap().user_text,
                "stop, do this",
                "Alt+Enter steers through the daemon"
            );
        });
    }

    #[gpui::test]
    fn ctrl_e_folds_everything_then_unfolds_it(cx: &mut TestAppContext) {
        use hrn_desk_core::protocol::ToolStatus;
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            d.select_tab("tab_core_dag", cx);
            window.focus(&d.focus, cx);
            assert!(d.prefs.full_reasoning);
            assert_eq!(d.prefs.tool_cards, ToolCards::Expanded);
            assert!(d.all_unfolded());
            assert!(d.tool_default_open(ToolStatus::Ok));
            assert!(!d.tool_default_open(ToolStatus::Pending));
            d.expanded.insert((0, 0, 0));
        });
        cx.simulate_keystrokes("ctrl-e");
        desk.read_with(cx, |d, _| {
            assert_eq!(d.fold, Some(false));
            assert!(d.expanded.is_empty());
            assert!(!d.tool_default_open(ToolStatus::Error));
        });
        cx.simulate_keystrokes("ctrl-e");
        desk.update(cx, |d, _| {
            assert_eq!(d.fold, Some(true));
            d.fold = None;
            d.prefs.tool_cards = ToolCards::Compact;
            assert!(!d.tool_default_open(ToolStatus::Ok));
            assert!(d.tool_default_open(ToolStatus::Running));
            d.prefs.tool_cards = ToolCards::Collapsed;
            assert!(d.tool_default_open(ToolStatus::Error));
            assert!(!d.all_unfolded());
        });
    }

    #[gpui::test]
    fn mock_settings_save_writes_only_the_sandbox(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        let (config_path, prefs_path) = desk.read_with(cx, |d, _| {
            (
                d.settings_env.hrn_config_path().unwrap(),
                d.prefs_path.clone().unwrap(),
            )
        });
        let scratch = std::env::temp_dir();
        assert!(config_path.starts_with(&scratch), "{config_path:?}");
        assert!(prefs_path.starts_with(&scratch), "{prefs_path:?}");
        desk.update_in(cx, |d, window, cx| window.focus(&d.focus, cx));
        cx.simulate_keystrokes("ctrl-,");
        desk.update_in(cx, |d, _, cx| {
            let s = d.settings.as_mut().expect("Ctrl+, opens Settings");
            assert_eq!(s.approval_base, Some("default"));
            s.approval = Some("yolo");
            s.draft.as_mut().unwrap().default_driver =
                hrn_desk_core::protocol::AgentDriverKind::Codex;
            assert!(!d.settings_changes(cx).is_empty());
            d.save_settings(cx);
            assert_eq!(d.config_raw["default_session_driver"], "codex");
            assert_eq!(d.config_raw["workspaces"][0]["id"], "ws_core");
            assert!(
                d.settings_changes(cx).is_empty(),
                "saved state is the new base"
            );
        });
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            text.starts_with("# hrn-desk --mock scratch config"),
            "{text}"
        );
        assert!(text.contains("approval_mode = \"yolo\""), "{text}");
    }

    #[gpui::test]
    fn invalid_settings_are_not_saved(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            d.open_settings(crate::settings::Section::General, window, cx);
            let s = d.settings.as_mut().unwrap();
            s.draft.as_mut().unwrap().director.driver =
                hrn_desk_core::protocol::AgentDriverKind::Shell;
            d.save_settings(cx);
            assert_eq!(d.config_raw["director"]["driver"], "claude");
            assert_eq!(d.settings.as_ref().unwrap().errors.len(), 1);
        });
    }

    #[gpui::test]
    fn new_tab_transport_is_gated_and_checked(cx: &mut TestAppContext) {
        use hrn_desk_core::ops::TransportChoice;
        use hrn_desk_core::protocol::AgentDriverKind;
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            assert!(d.offers_transport());
            d.run_control(
                Control::NewTab {
                    workspace_id: Some("ws_core".into()),
                },
                window,
                cx,
            );
            d.set_modal_driver(AgentDriverKind::Shell, cx);
            let m = d.modal.as_mut().unwrap();
            m.advanced = true;
            m.transport = TransportChoice::Structured;
            d.submit_modal(window, cx);
            assert!(d.modal.as_ref().unwrap().error.is_some());
            d.set_modal_driver(AgentDriverKind::Hrn, cx);
            d.modal.as_mut().unwrap().transport = TransportChoice::Structured;
            d.submit_modal(window, cx);
            assert!(d.modal.is_none(), "created");
        });
        // An old daemon (no tab_events_sse) never sees the option.
        desk.update(cx, |d, _| {
            d.store.set_caps(&["file_diff".to_owned()]);
            assert!(!hrn_desk_core::ops::offers_transport(&d.store.caps, false));
        });
    }

    #[gpui::test]
    fn palette_offers_settings_and_hides_transport_strings(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.read_with(cx, |d, _| {
            let items = d.palette_items("");
            assert!(items.iter().any(|i| i.label == "Settings"));
            assert!(
                items
                    .iter()
                    .filter(|i| i.kind == "tab")
                    .all(|i| !i.detail.contains("claude_stream_json") && !i.detail.contains("pty"))
            );
        });
    }

    #[gpui::test]
    fn replay_15k_single_event_messages_into_selected_tab_is_fast_and_shares_arcs(
        cx: &mut TestAppContext,
    ) {
        const TURNS: usize = 300;
        const EVENTS_PER_TURN: usize = 50;
        const TOTAL_EVENTS: usize = TURNS * EVENTS_PER_TURN;

        let (desk, cx) = mock_desk(cx);
        let tab_id = "tab_dir".to_owned();
        let base_seq = desk.update(cx, |d, cx| {
            d.select_tab(&tab_id, cx);
            d.store.timelines.remove(&tab_id);
            d.sync_list();
            0u64
        });

        let mut msgs = Vec::with_capacity(TOTAL_EVENTS);
        let mut seq = base_seq;
        for t in 0..TURNS {
            let turn_id = format!("storm_t{t}");
            for e in 0..EVENTS_PER_TURN {
                seq += 1;
                let event = match e {
                    0 => TabEvent::TurnStart {
                        turn_id: turn_id.clone(),
                        user_text: format!("Replay storm turn {t}: {}", "a".repeat(128)),
                        client_msg_id: None,
                    },
                    1 => TabEvent::ToolStart {
                        call_id: format!("c_{t}"),
                        name: "Bash".into(),
                        arguments: format!(r#"{{"cmd":"echo {t}"}}"#),
                    },
                    2 => TabEvent::ToolDone {
                        call_id: format!("c_{t}"),
                        name: "Bash".into(),
                        output: "o".repeat(512),
                        is_error: false,
                        duration_ms: Some(5),
                        exit_code: Some(0),
                        artifact: None,
                    },
                    n if n == EVENTS_PER_TURN - 1 => TabEvent::TurnDone {
                        turn_id: turn_id.clone(),
                        model: Some("claude-sonnet-4-5".into()),
                        text: String::new(),
                        usage: None,
                        context_window: Some(200_000),
                        context_used: Some(42_000),
                    },
                    n => TabEvent::TextDelta {
                        delta: format!("delta-{t}-{n} "),
                        block_id: None,
                    },
                };
                msgs.push(CoreMsg::TabEvents {
                    tab_id: tab_id.clone(),
                    events: vec![TabEventEnvelope {
                        tab_id: tab_id.clone(),
                        seq,
                        generation: 1,
                        timestamp_ms: 1_700_000_000_000 + seq,
                        turn_id: Some(turn_id.clone()),
                        step_id: Some("s1".into()),
                        sub_id: None,
                        event,
                    }],
                    stream: 0,
                });
            }
        }

        // First half: deliver via on_core_batch in MAX_MSGS_PER_TICK chunks, capturing the
        // snapshot midway to assert Arc<Turn> pointer sharing across ticks.
        let split = msgs.len() / 2;
        let second_half = msgs.split_off(split);
        let start = Instant::now();
        let mid_turns = desk.update(cx, |d, cx| {
            let mut rest = msgs;
            while !rest.is_empty() {
                let take = rest.len().min(MAX_MSGS_PER_TICK);
                let tail = rest.split_off(take);
                d.on_core_batch(rest, cx);
                rest = tail;
            }
            d.turns.clone()
        });
        assert!(mid_turns.len() > 100);

        // Second half: push through the real unbounded channel & capped pump task.
        let emit = desk.read_with(cx, |d, _| d.emit.clone());
        for msg in second_half {
            emit(msg);
        }
        cx.run_until_parked();
        let elapsed = start.elapsed();

        desk.read_with(cx, |d, _| {
            assert_eq!(d.store.timelines[&tab_id].last_seq, TOTAL_EVENTS as u64);
            assert_eq!(d.turns.len(), TURNS);
            // Every completed turn strictly before mid_turns' tail must share the exact
            // same Arc<Turn> allocation after the remaining 7,500 events land.
            for i in 0..mid_turns.len() - 1 {
                assert!(
                    Arc::ptr_eq(&mid_turns[i], &d.turns[i]),
                    "earlier turn {i} was cloned instead of sharing Arc<Turn>"
                );
            }
        });
        assert!(
            elapsed < Duration::from_secs(1),
            "15,000 single-event CoreMsg replay took {elapsed:?} (limit <1s)"
        );
        eprintln!(
            "[bench] desk 15k single-event replay (batched + pump): turns={TURNS}, elapsed={:.1} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    #[gpui::test]
    fn wheel_smooth_scrolls_feed_detaches_tail_and_touchpad_bypasses(cx: &mut TestAppContext) {
        use gpui::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point};

        let (desk, cx) = mock_desk(cx);
        let tab_id = "tab_dir".to_owned();
        // Populate enough turns so the feed overflows the test viewport comfortably.
        desk.update(cx, |d, cx| {
            d.select_tab(&tab_id, cx);
            let mut seq = d.store.timelines.get(&tab_id).map_or(0, |t| t.last_seq);
            let mut events = Vec::new();
            for t in 0..24 {
                let turn_id = format!("scroll_t{t}");
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_100_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s1".into()),
                    sub_id: None,
                    event: TabEvent::TurnStart {
                        turn_id: turn_id.clone(),
                        user_text: format!("Turn {t} prompt line"),
                        client_msg_id: None,
                    },
                });
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_100_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s1".into()),
                    sub_id: None,
                    event: TabEvent::TextDelta {
                        delta: format!("Response body {t}\n\nLine two for turn {t}."),
                        block_id: None,
                    },
                });
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_100_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s1".into()),
                    sub_id: None,
                    event: TabEvent::TurnDone {
                        turn_id,
                        model: None,
                        text: String::new(),
                        usage: None,
                        context_window: None,
                        context_used: None,
                    },
                });
            }
            d.store.apply_tab_events(&tab_id, &events);
            d.sync_list();
            cx.notify();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        let (feed_pos, initial_count) = desk.read_with(cx, |d, _| {
            let b = d.list.viewport_bounds();
            assert!(
                f32::from(b.size.height) > 0.0,
                "feed list should be laid out"
            );
            let count = d.list.item_count();
            assert_eq!(
                d.list.logical_scroll_top().item_ix,
                count,
                "starts pinned at bottom"
            );
            (
                point(
                    b.origin.x + b.size.width / 2.0,
                    b.origin.y + b.size.height / 2.0,
                ),
                count,
            )
        });

        // 1. Mouse wheel UP (+3 lines): intercepted by our MSD layer (must NOT jump 60px immediately).
        cx.simulate_event(ScrollEvent {
            position: feed_pos,
            delta: ScrollDelta::Lines(point(0.0, 3.0)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        desk.read_with(cx, |d, _| {
            assert!(
                d.feed_smooth.is_active(),
                "wheel Lines delta must activate MSD spring"
            );
            assert!(
                d.feed_smooth.remaining() < -50.0 && d.feed_smooth.remaining() >= -102.01,
                "expected active upward MSD target near -102px, got {}",
                d.feed_smooth.remaining()
            );
        });

        // Step frames in time and confirm smooth upward detachment from the bottom.
        let mut stepped = 0;
        while stepped < 120 {
            std::thread::sleep(Duration::from_millis(6));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
            stepped += 1;
            let active = desk.read_with(cx, |d, _| d.feed_smooth.is_active());
            if !active {
                break;
            }
        }
        assert!(
            stepped >= 2,
            "expected smooth multi-frame glide, got {stepped}"
        );
        let detached_top = desk.read_with(cx, |d, _| {
            assert!(!d.feed_smooth.is_active(), "spring should settle cleanly");
            let top = d.list.logical_scroll_top();
            assert!(
                top.item_ix < initial_count,
                "scrolling up must detach from bottom tail"
            );
            top
        });

        // 2. Streaming a new turn while detached must NOT yank the user back to bottom.
        desk.update(cx, |d, cx| {
            let seq = d.store.timelines[&tab_id].last_seq + 1;
            d.store.apply_tab_events(
                &tab_id,
                &[TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_200_000,
                    turn_id: Some("stream_tail".into()),
                    step_id: Some("s1".into()),
                    sub_id: None,
                    event: TabEvent::TurnStart {
                        turn_id: "stream_tail".into(),
                        user_text: "New streamed prompt".into(),
                        client_msg_id: None,
                    },
                }],
            );
            d.sync_list();
            cx.notify();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        desk.read_with(cx, |d, _| {
            assert_eq!(
                d.list.logical_scroll_top().item_ix,
                detached_top.item_ix,
                "streaming new content must keep user's scrolled-up position"
            );
        });

        // 3. Touchpad (ScrollDelta::Pixels) cancels any active wheel spring and moves 1:1 immediately.
        cx.simulate_event(ScrollEvent {
            position: feed_pos,
            delta: ScrollDelta::Lines(point(0.0, 3.0)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        desk.read_with(cx, |d, _| assert!(d.feed_smooth.is_active()));

        let before_touchpad = desk.read_with(cx, |d, _| {
            f32::from(d.list.scroll_px_offset_for_scrollbar().y)
        });
        // Negative Pixels delta scrolls DOWN (decreasing `scroll_px_offset_for_scrollbar().y` by 40px).
        cx.simulate_event(ScrollEvent {
            position: feed_pos,
            delta: ScrollDelta::Pixels(point(px(0.0), px(-40.0))),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        desk.read_with(cx, |d, _| {
            assert!(
                !d.feed_smooth.is_active(),
                "touchpad Pixels delta must cancel active wheel spring"
            );
            let after_touchpad = f32::from(d.list.scroll_px_offset_for_scrollbar().y);
            assert!(
                (after_touchpad - (before_touchpad - 40.0)).abs() < 1.0,
                "touchpad scroll must apply immediately 1:1 ({before_touchpad} -> {after_touchpad})"
            );
        });

        // 4. Scrolling back DOWN past the end re-pins to the bottom tail automatically.
        for _ in 0..8 {
            cx.simulate_event(ScrollEvent {
                position: feed_pos,
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::none(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            });
        }
        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(6));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
            if desk.read_with(cx, |d, _| !d.feed_smooth.is_active()) {
                break;
            }
        }
        desk.read_with(cx, |d, _| {
            assert!(!d.feed_smooth.is_active(), "hitting bottom cancels spring");
            assert_eq!(
                d.list.logical_scroll_top().item_ix,
                d.list.item_count(),
                "scrolling down to the end must re-pin sticky-to-bottom"
            );
        });
    }

    #[gpui::test]
    fn wheel_smooth_scrolls_settings_and_fleet_panels_without_discrete_jump(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, size};

        let (desk, cx) = mock_desk(cx);
        cx.simulate_resize(size(px(1024.), px(360.)));
        desk.update_in(cx, |d, window, cx| {
            d.open_settings(crate::settings::Section::General, window, cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        let (settings_pos, max_y, fleet_pos, fleet_max_y) = desk.read_with(cx, |d, _| {
            let s = d.settings.as_ref().expect("settings open");
            let b = s.scroll.bounds();
            let max_y = f32::from(s.scroll.max_offset().y);
            assert!(
                max_y > 20.0,
                "expected General settings page to overflow vertically, got max_y={max_y}"
            );
            let fb = d.fleet_scroll.bounds();
            let fleet_max_y = f32::from(d.fleet_scroll.max_offset().y);
            assert!(
                fleet_max_y > 20.0,
                "expected Fleet rail to overflow vertically at 360px height, got {fleet_max_y}"
            );
            (
                point(
                    b.origin.x + b.size.width / 2.0,
                    b.origin.y + b.size.height / 2.0,
                ),
                max_y,
                point(
                    fb.origin.x + fb.size.width / 2.0,
                    fb.origin.y + fb.size.height / 2.0,
                ),
                fleet_max_y,
            )
        });

        // 1. Settings: wheel DOWN (-3 lines) activates MSD spring without immediate 60px jump.
        cx.simulate_event(ScrollEvent {
            position: settings_pos,
            delta: ScrollDelta::Lines(point(0.0, -3.0)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        desk.read_with(cx, |d, _| {
            let s = d.settings.as_ref().unwrap();
            assert!(s.smooth.is_active(), "settings wheel must activate spring");
            let y0 = -f32::from(s.scroll.offset().y);
            assert!(
                y0 < 15.0,
                "must not jump discretely on event delivery, got offset={y0}"
            );
        });

        // 2. Fleet sidebar: wheel DOWN (-3 lines) activates fleet MSD spring simultaneously.
        cx.simulate_event(ScrollEvent {
            position: fleet_pos,
            delta: ScrollDelta::Lines(point(0.0, -3.0)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        desk.read_with(cx, |d, _| {
            assert!(
                d.fleet_smooth.is_active(),
                "fleet wheel must activate spring"
            );
        });

        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(6));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
            if desk.read_with(cx, |d, _| {
                !d.settings.as_ref().unwrap().smooth.is_active() && !d.fleet_smooth.is_active()
            }) {
                break;
            }
        }
        desk.read_with(cx, |d, _| {
            let s = d.settings.as_ref().unwrap();
            assert!(!s.smooth.is_active(), "settings spring should settle");
            let expected = (3.0 * crate::scroll::PANEL_PX_PER_LINE).min(max_y);
            let actual = -f32::from(s.scroll.offset().y);
            assert!(
                (actual - expected).abs() < 2.0,
                "expected settings scroll ~{expected}, got {actual}"
            );

            assert!(!d.fleet_smooth.is_active(), "fleet spring should settle");
            let expected_fleet = (3.0 * crate::scroll::PANEL_PX_PER_LINE).min(fleet_max_y);
            let actual_fleet = -f32::from(d.fleet_scroll.offset().y);
            assert!(
                (actual_fleet - expected_fleet).abs() < 2.0,
                "expected fleet scroll ~{expected_fleet}, got {actual_fleet}"
            );
        });
    }

    #[gpui::test]
    fn message_jump_shortcuts_navigate_replies_and_work_from_composer(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(420.)));
        let tab_id = "tab_dir".to_owned();
        desk.update(cx, |d, cx| {
            d.select_tab(&tab_id, cx);
            d.store.timelines.remove(&tab_id);
            let mut seq = 0u64;
            let mut events = Vec::new();
            for t in 0..8 {
                let turn_id = format!("jmp_t{t}");
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_500_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s_tool".into()),
                    sub_id: None,
                    event: TabEvent::TurnStart {
                        turn_id: turn_id.clone(),
                        user_text: format!("User question {t}\n\nDetails for turn {t}."),
                        client_msg_id: None,
                    },
                });
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_500_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s_tool".into()),
                    sub_id: None,
                    event: TabEvent::ToolStart {
                        call_id: format!("tc_{t}"),
                        name: "Read".into(),
                        arguments: r#"{"path":"src/main.rs"}"#.into(),
                    },
                });
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_500_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s_reply".into()),
                    sub_id: None,
                    event: TabEvent::TextDelta {
                        delta: format!("Agent answer {t}\n\nParagraph for turn {t}."),
                        block_id: None,
                    },
                });
                seq += 1;
                events.push(TabEventEnvelope {
                    tab_id: tab_id.clone(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_500_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s_reply".into()),
                    sub_id: None,
                    event: TabEvent::TurnDone {
                        turn_id,
                        model: None,
                        text: String::new(),
                        usage: None,
                        context_window: None,
                        context_used: None,
                    },
                });
            }
            d.store.apply_tab_events(&tab_id, &events);
            d.sync_list();
            cx.notify();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 8 turns * (user + tool_step + reply_step) = 24 rows, 16 message stops (8 user + 8 reply).
        desk.update_in(cx, |d, window, cx| {
            window.focus(&d.focus, cx);
            assert_eq!(d.rows.len(), 24);
            let all = feed_message_stops(&d.rows, &d.turns, JumpFilter::AllMessages);
            let replies = feed_message_stops(&d.rows, &d.turns, JumpFilter::AgentReplies);
            assert_eq!(all.len(), 16);
            assert_eq!(replies.len(), 8);
            assert_eq!(d.message_nav_state(), Some((16, 16, true, false)));
        });

        // 1. Alt+Up jumps from 16/16 -> 15/16 (user prompt of last turn, skipping tool row) & flashes it.
        cx.simulate_keystrokes("alt-up");
        desk.read_with(cx, |d, _| {
            assert_eq!(d.message_nav_state(), Some((15, 16, true, true)));
            let target = d.jump_focus.expect("jump focus set");
            assert_eq!(d.rows[target].step, usize::MAX);
            assert!(d.jump_flash_alpha(target) > 0.5);
        });

        // 2. Focus composer: Alt+Up still jumps (15 -> 14, agent reply of turn 6), while '[' types normally.
        desk.update_in(cx, |d, window, cx| {
            window.focus(&d.composer.focus_handle(cx), cx);
        });
        cx.simulate_keystrokes("alt-up");
        desk.read_with(cx, |d, _| {
            assert_eq!(d.message_nav_state(), Some((14, 16, true, true)));
            let target = d.jump_focus.expect("jump focus set");
            assert_ne!(d.rows[target].step, usize::MAX, "landed on agent reply");
        });

        // 3. Alt+Shift+Up skips user prompts and jumps strictly across agent replies (14 -> 12 -> 10 -> 8).
        cx.simulate_keystrokes("alt-shift-up");
        desk.read_with(cx, |d, _| {
            assert_eq!(d.message_nav_state(), Some((12, 16, true, true)));
        });
        cx.simulate_keystrokes("alt-shift-up");
        cx.simulate_keystrokes("alt-shift-up");
        desk.read_with(cx, |d, _| {
            assert_eq!(d.message_nav_state(), Some((8, 16, true, true)));
        });

        // Step animation frames so scroll settles detached from bottom, then verify palette & jump_to_latest.
        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(5));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
            if desk.read_with(cx, |d, _| {
                d.jump_target.is_none() && !d.feed_smooth.is_active()
            }) {
                break;
            }
        }
        desk.read_with(cx, |d, _| {
            assert!(d.is_feed_scrolled_up(), "should be detached from bottom");
            let palette = d.palette_items("");
            assert!(palette.iter().any(|i| i.label == "Previous message"));
            assert!(palette.iter().any(|i| i.label == "Next agent reply"));
            assert!(palette.iter().any(|i| i.label == "Jump to latest"));
        });

        // 4. Jump to latest returns and re-pins to bottom tail.
        desk.update(cx, |d, cx| d.jump_to_latest(cx));
        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(5));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
            if desk.read_with(cx, |d, _| !d.feed_smooth.is_active()) {
                break;
            }
        }
        desk.read_with(cx, |d, _| {
            assert!(!d.is_feed_scrolled_up(), "must re-pin sticky-to-bottom");
            assert_eq!(d.message_nav_state(), Some((16, 16, true, false)));
        });
    }

    #[gpui::test]
    fn large_monolithic_claude_turn_virtualizes_rows_keeps_rail_cached_and_preserves_ux(
        cx: &mut TestAppContext,
    ) {
        use gpui::{point, size};
        use hrn_desk_core::protocol::DiffState;

        let (desk, cx) = mock_desk(cx);
        cx.simulate_resize(size(px(1480.), px(920.)));
        cx.refresh().unwrap();

        // Build a synthetic session matching the pathology of long Claude Code sessions:
        // 36 tabs in the fleet + a single turn whose events all carry `step_id: None`,
        // containing 160 tool calls (multi-line commands, a 450-line output, 26KB single-line
        // Read outputs), 30 assistant markdown messages (including a 24-block message),
        // 10 thinking blocks (including a 3.5KB multi-paragraph reasoning block), and a 500-line diff.
        let mut seq = 1u64;
        let mut push = |events: &mut Vec<TabEventEnvelope>, event: TabEvent| {
            events.push(TabEventEnvelope {
                tab_id: "tab_large".into(),
                seq,
                generation: 1,
                timestamp_ms: 1_700_000_000_000 + seq * 10,
                turn_id: Some("turn_big".into()),
                step_id: None,
                sub_id: None,
                event,
            });
            seq += 1;
        };
        let mut events = Vec::new();
        push(
            &mut events,
            TabEvent::TurnStart {
                turn_id: "turn_big".into(),
                user_text: "Refactor the UI and verify every case".into(),
                client_msg_id: None,
            },
        );
        for round in 0..30 {
            if round % 3 == 0 {
                let thinking = if round == 0 {
                    (0..14)
                        .map(|p| {
                            format!(
                                "Reasoning paragraph {p}: checking layout virtualization, scroll \
                                 stability, selection keys, and cache hit rates across the chat."
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                } else {
                    format!("Checking round {round} plan before running tools.")
                };
                push(
                    &mut events,
                    TabEvent::ThinkingDelta {
                        delta: thinking,
                        block_id: Some(format!("th_{round}")),
                    },
                );
            }
            for t in 0..5 {
                let idx = round * 5 + t;
                let call_id = format!("call_{idx}");
                let (name, args, output) = if idx == 10 {
                    let out = (0..450)
                        .map(|l| format!("test_case_{l:03} ... ok"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (
                        "Bash",
                        serde_json::json!({ "command": "cargo test --workspace" }).to_string(),
                        out,
                    )
                } else if idx == 145 || idx == 147 {
                    (
                        "Read",
                        serde_json::json!({ "file_path": "/tmp/minified.js" }).to_string(),
                        "x".repeat(26_000),
                    )
                } else {
                    let cmd = (0..18)
                        .map(|l| format!("echo round_{round}_tool_{t}_line_{l}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (
                        "Bash",
                        serde_json::json!({ "command": cmd }).to_string(),
                        format!("line 1 of {idx}\nline 2 of {idx}\nline 3 of {idx}"),
                    )
                };
                push(
                    &mut events,
                    TabEvent::ToolStart {
                        call_id: call_id.clone(),
                        name: name.into(),
                        arguments: args,
                    },
                );
                push(
                    &mut events,
                    TabEvent::ToolDone {
                        call_id,
                        name: name.into(),
                        output,
                        is_error: false,
                        duration_ms: Some(25),
                        exit_code: Some(0),
                        artifact: None,
                    },
                );
            }
            if round == 25 {
                let mut diff_body =
                    String::from("--- a/src/ui.rs\n+++ b/src/ui.rs\n@@ -1,500 +1,500 @@\n");
                for l in 0..500 {
                    diff_body.push_str(&format!("+let line_{l} = {l};\n"));
                }
                push(
                    &mut events,
                    TabEvent::FileDiff {
                        call_id: "diff_big".into(),
                        path: "src/ui.rs".into(),
                        unified_diff: diff_body,
                        state: DiffState::Applied,
                        artifact: None,
                        added: Some(500),
                        removed: Some(0),
                    },
                );
            }
            let msg = if round == 29 {
                (0..24)
                    .map(|p| format!("Final summary block {p} with `inline_code_{p}`."))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                format!("Completed round {round} cleanly.")
            };
            push(
                &mut events,
                TabEvent::AssistantMessage {
                    text: msg,
                    thinking: None,
                },
            );
        }
        push(
            &mut events,
            TabEvent::TurnDone {
                turn_id: "turn_big".into(),
                model: Some("claude-opus-4-6".into()),
                text: String::new(),
                usage: None,
                context_window: Some(200_000),
                context_used: Some(80_000),
            },
        );

        desk.update(cx, |d, cx| {
            let template = d.store.tabs[0].clone();
            let mut tabs = d.store.tabs.clone();
            while tabs.len() < 36 {
                let i = tabs.len();
                tabs.push(TabDto {
                    id: if i == 35 {
                        "tab_large".into()
                    } else {
                        format!("fleet_tab_{i}")
                    },
                    title: if i == 35 {
                        "Large Claude Session".into()
                    } else {
                        format!("Worker Tab {i}")
                    },
                    index: i,
                    ..template.clone()
                });
            }
            let ws = d.store.workspaces.clone();
            d.store.set_snapshot(ws, tabs);
            d.store.apply_tab_events("tab_large", &events);
            d.select_tab("tab_large", cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        // One non-refreshing draw settles initial fleet_scroll bounds inside RailKey.
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        // 1. Virtualization: single `step_id: None` turn projects into 200+ bounded rows instead
        //    of 2 monolithic rows.
        let rows_initial = desk.read_with(cx, |d, _| {
            assert_eq!(d.turns.len(), 1);
            assert_eq!(d.turns[0].steps.len(), 1);
            d.rows.len()
        });
        assert!(
            rows_initial > 200,
            "expected fine-grained virtualized rows, got {rows_initial}"
        );

        // 2. Cached rail isolation & bounded row heights: scrolling the feed for 40 frames must
        //    not re-render RailPanel, and every visible measured row must stay bounded in height.
        desk.update(cx, |d, cx| {
            let max_no_pad = f32::from(d.list.max_offset_for_scrollbar().y).max(0.0);
            let next_y = (max_no_pad + d.last_feed_inset - 40.0).max(0.0);
            d.list.set_offset_from_scrollbar(point(px(0.), px(-next_y)));
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let rail_before = desk.read_with(cx, |d, cx| d.rail_panel.read(cx).render_count);
        let top_before = desk.read_with(cx, |d, _| d.list.logical_scroll_top().item_ix);
        let mut visible_max_h = 0.0f32;
        for _ in 0..40 {
            desk.update(cx, |d, cx| {
                d.list.scroll_by(px(-120.));
                cx.notify();
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            desk.read_with(cx, |d, _| {
                let lo = d.list.logical_scroll_top().item_ix;
                for ix in lo..(lo + 16).min(d.rows.len()) {
                    if let Some(b) = d.list.bounds_for_item(ix) {
                        visible_max_h = visible_max_h.max(f32::from(b.size.height));
                    }
                }
            });
        }
        let (rail_after, top_after) = desk.read_with(cx, |d, cx| {
            (
                d.rail_panel.read(cx).render_count,
                d.list.logical_scroll_top().item_ix,
            )
        });
        assert!(
            visible_max_h > 0.0 && visible_max_h < 1200.0,
            "every visible row must stay bounded, got {visible_max_h}px"
        );
        assert_eq!(
            rail_after, rail_before,
            "feed scrolling must replay cached RailPanel without re-rendering"
        );
        assert!(
            top_after < top_before,
            "expected scroll to advance upward across rows ({top_before} -> {top_after})"
        );

        // 3. Streaming text deltas that do not change inbox/approvals must also keep RailPanel cached.
        desk.update(cx, |d, cx| {
            d.on_core(
                CoreMsg::TabEvents {
                    tab_id: "tab_large".into(),
                    stream: 0,
                    events: vec![TabEventEnvelope {
                        tab_id: "tab_large".into(),
                        seq: seq + 1,
                        generation: 1,
                        timestamp_ms: 1_700_000_999_000,
                        turn_id: Some("turn_big".into()),
                        step_id: None,
                        sub_id: None,
                        event: TabEvent::TextDelta {
                            delta: " streaming suffix".into(),
                            block_id: Some("stream_tail".into()),
                        },
                    }],
                },
                cx,
            );
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let rail_after_stream = desk.read_with(cx, |d, cx| d.rail_panel.read(cx).render_count);
        assert_eq!(
            rail_after_stream, rail_after,
            "streaming text deltas must not invalidate RailPanel cache"
        );

        // 4. Message navigation sees every assistant message inside the single `step_id: None` turn.
        desk.update(cx, |d, cx| {
            d.jump_to_latest(cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        desk.read_with(cx, |d, _| {
            assert_eq!(d.all_message_stops.len(), 32); // 1 prompt + 30 replies + 1 streamed tail
            assert_eq!(d.reply_stops.len(), 31);
        });
        desk.update(cx, |d, cx| {
            d.jump_message(JumpFilter::AgentReplies, JumpDir::Prev, cx);
        });
        desk.read_with(cx, |d, _| {
            assert!(
                d.jump_focus.is_some(),
                "Prev jump must focus an individual assistant message stop"
            );
        });

        // 5. Expanding a 450-line tool output and a 500-line diff splits them into chunked rows.
        let (tool_item_ix, diff_item_ix) = desk.read_with(cx, |d, _| {
            let items = &d.turns[0].steps[0].items;
            let tool_ix = items
                .iter()
                .position(|i| matches!(i, hrn_desk_core::store::Item::Tool(t) if t.call_id == "call_10"))
                .expect("450-line tool present");
            let diff_ix = items
                .iter()
                .position(|i| matches!(i, hrn_desk_core::store::Item::Diff { path, .. } if path == "src/ui.rs"))
                .expect("500-line diff present");
            (tool_ix, diff_ix)
        });
        let rows_before_expand = desk.read_with(cx, |d, _| d.rows.len());
        desk.update(cx, |d, cx| {
            d.full_output.insert((0, 0, tool_item_ix));
            d.expanded.insert((0, 0, diff_item_ix));
            d.on_feed_layout_changed(cx);
        });
        let rows_after_expand = desk.read_with(cx, |d, _| d.rows.len());
        assert!(
            rows_after_expand > rows_before_expand + 30,
            "expanding 450-line tool + 500-line diff must emit virtualized chunk rows ({rows_before_expand} -> {rows_after_expand})"
        );

        // 6. Ctrl+E (`fold_all`) collapses tool groups & thinking blocks cleanly and restores them.
        desk.update(cx, |d, cx| d.fold_all(cx));
        let rows_folded = desk.read_with(cx, |d, _| d.rows.len());
        assert!(
            rows_folded < rows_initial / 2,
            "Ctrl+E fold_all must collapse tool cards & thinking chunks ({rows_initial} -> {rows_folded})"
        );
        desk.update(cx, |d, cx| d.fold_all(cx));
        let rows_unfolded = desk.read_with(cx, |d, _| d.rows.len());
        assert!(rows_unfolded >= rows_initial);

        // 7. Selection segments cover every chunk of the 24-block message and 3.5KB thinking block.
        desk.read_with(cx, |d, _| {
            let segs = d.turn_segments(0);
            assert!(
                segs.iter()
                    .any(|s| s.text.contains("Reasoning paragraph 0"))
            );
            assert!(
                segs.iter()
                    .any(|s| s.text.contains("Reasoning paragraph 13"))
            );
            assert!(
                segs.iter()
                    .any(|s| s.text.contains("Final summary block 0"))
            );
            assert!(
                segs.iter()
                    .any(|s| s.text.contains("Final summary block 23"))
            );
        });
    }

    /// Draws frames until the feed spring settles.
    fn settle_feed(desk: &Entity<Desk>, cx: &mut VisualTestContext) {
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.refresh().unwrap();
            cx.run_until_parked();
            if desk.read_with(cx, |d, _| !d.feed_smooth.is_active()) {
                break;
            }
        }
        // The button reads the previous frame's layout.
        cx.refresh().unwrap();
        cx.run_until_parked();
    }

    /// Adds turns `from..to` to `tab`, each with a reply long enough to span several rows.
    fn push_long_turns(
        desk: &Entity<Desk>,
        tab: &str,
        turns: std::ops::Range<usize>,
        cx: &mut VisualTestContext,
    ) {
        desk.update(cx, |d, cx| {
            for t in turns {
                let turn_id = format!("long_{t}");
                let body = (0..12).fold(String::new(), |s, p| {
                    s + &format!("Paragraph {p} of answer {t}.\n\n")
                });
                for event in [
                    TabEvent::TurnStart {
                        turn_id: turn_id.clone(),
                        user_text: format!("Question {t}"),
                        client_msg_id: None,
                    },
                    TabEvent::TextDelta {
                        delta: body,
                        block_id: None,
                    },
                    TabEvent::TurnDone {
                        turn_id: turn_id.clone(),
                        model: None,
                        text: String::new(),
                        usage: None,
                        context_window: None,
                        context_used: None,
                    },
                ] {
                    let seq = d.store.timelines.get(tab).map_or(0, |t| t.last_seq) + 1;
                    let envelope = TabEventEnvelope {
                        tab_id: tab.to_owned(),
                        seq,
                        generation: 1,
                        timestamp_ms: 1_700_000_600_000 + seq,
                        turn_id: Some(turn_id.clone()),
                        step_id: Some("s1".into()),
                        sub_id: None,
                        event,
                    };
                    d.store.apply_tab_events(tab, &[envelope]);
                }
            }
            d.sync_list();
            cx.notify();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn feed_scroll_keys_and_the_scroll_to_bottom_button(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        cx.simulate_resize(gpui::size(px(1100.), px(800.)));
        desk.update(cx, |d, cx| d.select_tab("tab_dir", cx));
        push_long_turns(&desk, "tab_dir", 0..30, cx);
        desk.update_in(cx, |d, window, cx| {
            d.composer.update(cx, |i, cx| i.set_text("draft", cx));
            window.focus(&d.composer.focus_handle(cx), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        let pinned =
            |cx: &mut VisualTestContext| desk.read_with(cx, |d, _| !d.is_feed_scrolled_up());
        let visible = desk.read_with(cx, |d, _| {
            f32::from(d.list.viewport_bounds().size.height) - d.last_feed_inset
        });
        assert!(pinned(cx));
        assert!(
            cx.debug_bounds("jump-latest").is_none(),
            "hidden at the end"
        );

        // Every key scrolls by its share while the composer keeps focus and text.
        cx.simulate_keystrokes("pageup");
        settle_feed(&desk, cx);
        cx.simulate_keystrokes("pageup");
        settle_feed(&desk, cx);
        assert!(!pinned(cx));
        for (key, share) in [
            ("ctrl-down", SCROLL_STEP),
            ("ctrl-up", -SCROLL_STEP),
            ("pageup", -SCROLL_PAGE),
            ("pagedown", SCROLL_PAGE),
        ] {
            // A row that stays measured across the move.
            let (row, y0) = desk.read_with(cx, |d, _| {
                let skip = if share > 0.0 { visible * 0.95 } else { 0.0 };
                let top = d.list.logical_scroll_top().item_ix;
                (top..d.rows.len())
                    .filter_map(|ix| Some((ix, f32::from(d.list.bounds_for_item(ix)?.origin.y))))
                    .find(|(_, y)| *y >= f32::from(d.list.viewport_bounds().top()) + skip)
                    .expect("a row to track")
            });
            cx.simulate_keystrokes(key);
            settle_feed(&desk, cx);
            let y1 = desk.read_with(cx, |d, _| {
                f32::from(
                    d.list
                        .bounds_for_item(row)
                        .expect("still measured")
                        .origin
                        .y,
                )
            });
            assert!(
                (y0 - y1 - visible * share).abs() < 1.5,
                "{key}: moved {}, wanted {}",
                y0 - y1,
                visible * share
            );
        }
        desk.read_with(cx, |d, cx| assert_eq!(d.composer.read(cx).text(), "draft"));

        // Plain arrows and Home stay with the composer.
        let before = desk.read_with(cx, |d, _| d.list.logical_scroll_top());
        cx.simulate_keystrokes("up down home");
        cx.simulate_input("x");
        settle_feed(&desk, cx);
        desk.read_with(cx, |d, cx| {
            let now = d.list.logical_scroll_top();
            assert_eq!(
                (now.item_ix, now.offset_in_item),
                (before.item_ix, before.offset_in_item)
            );
            assert_eq!(d.composer.read(cx).text(), "xdraft");
        });

        // New output while scrolled up keeps the position and marks the button.
        assert!(cx.debug_bounds("jump-latest").is_some());
        assert!(!desk.read_with(cx, |d, _| d.feed_unseen));
        push_long_turns(&desk, "tab_dir", 30..31, cx);
        desk.read_with(cx, |d, _| {
            assert_eq!(d.list.logical_scroll_top().item_ix, before.item_ix);
            assert!(d.feed_unseen);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // One click lands at the end without a glide, and new output is followed again.
        let button = cx.debug_bounds("jump-latest").expect("button shown");
        desk.read_with(cx, |d, _| {
            let feed = d.list.viewport_bounds();
            assert!(button.bottom() <= feed.bottom() - px(d.last_feed_inset));
        });
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        assert!(pinned(cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("jump-latest").is_none());
        desk.update_in(cx, |d, window, cx| {
            assert!(!d.feed_smooth.is_active() && !d.feed_unseen);
            assert!(d.composer.focus_handle(cx).is_focused(window));
        });
        push_long_turns(&desk, "tab_dir", 31..33, cx);
        assert!(pinned(cx), "follows new output");

        // A nudge off the end does not flash the button.
        desk.update(cx, |d, cx| {
            let end = f32::from(d.list.max_offset_for_scrollbar().y) + d.last_feed_inset;
            d.list
                .set_offset_from_scrollbar(gpui::point(px(0.), px(20. - end)));
            cx.notify();
        });
        settle_feed(&desk, cx);
        assert!(!pinned(cx));
        assert!(cx.debug_bounds("jump-latest").is_none());

        cx.simulate_keystrokes("ctrl-home");
        settle_feed(&desk, cx);
        desk.read_with(cx, |d, _| {
            let top = d.list.logical_scroll_top();
            assert_eq!((top.item_ix, top.offset_in_item), (0, px(0.)));
        });
        // A width change drops every height: holding PageDown must not skip to the end.
        cx.simulate_resize(gpui::size(px(1000.), px(800.)));
        cx.simulate_keystrokes("pagedown pagedown pagedown");
        settle_feed(&desk, cx);
        desk.read_with(cx, |d, _| {
            let top = d.list.logical_scroll_top().item_ix;
            assert!(top > 0 && top < d.list.item_count() / 2, "landed on {top}");
        });
        cx.simulate_keystrokes("ctrl-end");
        assert!(pinned(cx));
    }

    #[gpui::test]
    fn feed_scroll_keys_stay_out_of_the_terminal_view(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update_in(cx, |d, window, cx| {
            d.select_tab("tab_ops_pty", cx);
            d.set_view_mode("tab_ops_pty", ViewMode::Terminal, cx);
            d.composer.update(cx, |i, cx| i.set_text("draft", cx));
            window.focus(&d.composer.focus_handle(cx), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        let bound = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let stack = window.context_stack();
                let keymap = cx.key_bindings();
                "ctrl-up ctrl-down pageup pagedown ctrl-home ctrl-end"
                    .split(' ')
                    .filter(|k| {
                        let key = gpui::Keystroke::parse(k).unwrap();
                        !keymap
                            .borrow()
                            .bindings_for_input(&[key], &stack)
                            .0
                            .is_empty()
                    })
                    .count()
            })
        };
        assert_eq!(bound(cx), 6);

        cx.simulate_keystrokes("ctrl-up pageup ctrl-home");
        cx.simulate_input("x");
        desk.update_in(cx, |d, window, cx| {
            assert!(!d.is_feed_scrolled_up() && !d.feed_smooth.is_active());
            assert_eq!(
                d.composer.read(cx).text(),
                "xdraft",
                "Ctrl+Home moved the caret"
            );
            window.focus(&d.terminals["tab_ops_pty"].focus_handle(cx), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(bound(cx), 0, "the terminal keeps its keys");
    }

    #[gpui::test]
    fn tab_closed_and_snapshot_drop_terminals_and_transcript_watches(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        let (watch_closed, watch_snapshot) = desk.update(cx, |d, cx| {
            d.select_tab("tab_ops_pty", cx);
            d.set_view_mode("tab_ops_pty", ViewMode::Terminal, cx);
            let h1 = StreamHandle::default();
            d.transcript_watches
                .insert("tab_ops_pty".into(), h1.clone());
            d.transcript_order.push("tab_ops_pty".into());
            d.transcripts
                .insert("tab_ops_pty".into(), Arc::new(Vec::new()));

            d.select_tab("tab_dir", cx);
            let h2 = StreamHandle::default();
            d.transcript_watches.insert("tab_dir".into(), h2.clone());
            d.transcript_order.push("tab_dir".into());
            d.transcripts.insert("tab_dir".into(), Arc::new(Vec::new()));
            d.view_modes.insert("tab_dir".into(), ViewMode::Terminal);
            (h1, h2)
        });

        desk.update(cx, |d, cx| {
            d.on_core(
                CoreMsg::Mux(Box::new(hrn_desk_core::protocol::MuxEventEnvelope {
                    seq: 1,
                    timestamp_ms: 0,
                    event: MuxEvent::TabClosed {
                        tab_id: "tab_ops_pty".into(),
                    },
                })),
                cx,
            );
            assert!(watch_closed.is_cancelled());
            assert!(!d.terminals.contains_key("tab_ops_pty"));
            assert!(!d.terminal_subs.contains_key("tab_ops_pty"));
            assert!(!d.terminal_order.contains(&"tab_ops_pty".to_owned()));
            assert!(!d.transcript_watches.contains_key("tab_ops_pty"));
            assert!(!d.transcript_order.contains(&"tab_ops_pty".to_owned()));
            assert!(!d.transcripts.contains_key("tab_ops_pty"));
            assert!(!d.view_modes.contains_key("tab_ops_pty"));
            assert!(!d.recent_tabs.contains(&"tab_ops_pty".to_owned()));

            let workspaces = d.store.workspaces.clone();
            let tabs = d
                .store
                .tabs
                .iter()
                .filter(|t| t.id != "tab_dir")
                .cloned()
                .collect();
            d.on_core(CoreMsg::Snapshot { workspaces, tabs }, cx);
            assert!(watch_snapshot.is_cancelled());
            assert!(!d.transcript_watches.contains_key("tab_dir"));
            assert!(!d.transcript_order.contains(&"tab_dir".to_owned()));
            assert!(!d.transcripts.contains_key("tab_dir"));
            assert!(!d.view_modes.contains_key("tab_dir"));
            assert!(!d.recent_tabs.contains(&"tab_dir".to_owned()));
        });
    }

    #[gpui::test]
    fn terminal_eviction_drops_subscription(cx: &mut TestAppContext) {
        let (desk, cx) = mock_desk(cx);
        desk.update(cx, |d, cx| {
            let pty_template = d.store.tab("tab_ops_pty").expect("mock pty tab").clone();
            let mut tabs = d.store.tabs.clone();
            let ids: Vec<String> = (0..=MAX_TERMINALS)
                .map(|i| format!("evict_pty_{i}"))
                .collect();
            for (i, id) in ids.iter().enumerate() {
                tabs.push(TabDto {
                    id: id.clone(),
                    pane_id: format!("pane_{i}"),
                    title: format!("PTY {i}"),
                    index: 100 + i,
                    ..pty_template.clone()
                });
            }
            let ws = d.store.workspaces.clone();
            d.store.set_snapshot(ws, tabs);

            for id in &ids {
                d.set_view_mode(id, ViewMode::Terminal, cx);
            }
            assert_eq!(d.terminal_order.len(), MAX_TERMINALS);
            assert_eq!(d.terminals.len(), MAX_TERMINALS);
            assert_eq!(d.terminal_subs.len(), MAX_TERMINALS);
            assert!(!d.terminals.contains_key(&ids[0]));
            assert!(!d.terminal_subs.contains_key(&ids[0]));
            assert!(!d.terminal_order.contains(&ids[0]));
            for id in &ids[1..] {
                assert!(d.terminals.contains_key(id));
                assert!(d.terminal_subs.contains_key(id));
            }
        });
    }
}

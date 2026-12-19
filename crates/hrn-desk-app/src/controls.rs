//! Fleet controls: the `hrn mux` operations (workspaces, tabs, prune, sub-directors) as
//! intents, the hover menus and modal forms that collect them, and their dispatch to the
//! daemon or the mock fleet.

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, Div, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    MouseDownEvent, Pixels, Point, SharedString, Stateful, Subscription, Window, div, px,
};
use hrn_desk_core::ops::{
    MuxOp, TransportChoice, interrupt_op, is_busy, is_prunable, offers_transport, optional,
};
use hrn_desk_core::protocol::{
    AgentDriverKind, CreateTabRequest, CreateWorkspaceRequest, MuxEvent, RestartTabRequest, TabDto,
    TabRole, TabStatus,
};
use hrn_desk_core::streams;

use crate::desk::{Backend, Desk, ViewMode, now_ms};
use crate::input::{InputEvent, TextInput};
use crate::theme::{
    TITLEBAR_HEIGHT, W1, W2, W3, W4, W5, fail, glass, ink, mono, mono_family, on_accent, scrim,
    tone,
};

pub const MODAL_CONTEXT: &str = "Modal";
const MENU_WIDTH: f32 = 216.;
const MODAL_WIDTH: f32 = 480.;

/// What the user asked for, before it becomes a request or a form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    NewWorkspace,
    NewTab { workspace_id: Option<String> },
    RenameTab(String),
    RenameWorkspace(String),
    RestartTab(String),
    StopTab(String),
    CloseTab(String),
    CloseWorkspace(String),
    PruneExited,
    ToggleView(String),
    SubDirector(String),
}

#[derive(Clone, Debug)]
pub struct MenuItem {
    pub label: String,
    pub control: Control,
    pub danger: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    Tab(String),
    Workspace(String),
    Fleet,
}

pub struct MenuState {
    pub target: MenuTarget,
    pub at: Point<Pixels>,
    pub selected: usize,
    pub focus: FocusHandle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameTarget {
    Tab(String),
    Workspace(String),
}

pub enum ModalKind {
    NewWorkspace,
    NewTab {
        workspace_id: Option<String>,
    },
    Rename(RenameTarget),
    Confirm {
        op: MuxOp,
        title: String,
        body: String,
        verb: &'static str,
    },
}

pub struct Field {
    pub label: &'static str,
    pub input: Entity<TextInput>,
}

pub struct ModalState {
    pub kind: ModalKind,
    pub fields: Vec<Field>,
    pub driver: AgentDriverKind,
    pub transport: TransportChoice,
    pub auto_approve: bool,
    /// The New tab "Advanced" disclosure is open.
    pub advanced: bool,
    /// Focus stop of the driver picker and of field-less dialogs.
    pub focus: FocusHandle,
    pub error: Option<String>,
    _subs: Vec<Subscription>,
}

/// Sub-director action a workspace offers, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubDirectorAction {
    Spawn,
    Resume,
    Open,
}

impl SubDirectorAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Spawn => "Spawn sub-director",
            Self::Resume => "Resume sub-director",
            Self::Open => "Open sub-director",
        }
    }
}

/// Where a menu opened from a button goes: just under the pointer, so it never hides the
/// control it came from. The layer clamps it into the window.
pub fn below(at: Point<Pixels>) -> Point<Pixels> {
    gpui::point(at.x - px(12.), at.y + px(16.))
}

/// `true` when the daemon answered that it has no such route: an older build.
pub fn is_missing_route(error: &str) -> bool {
    error.contains("HTTP 404") && error.contains("route")
}

pub(crate) fn icon(glyph: &'static str, size: f32) -> Div {
    crate::icons::glyph(glyph, size)
}

/// Small square icon button that only brightens on hover.
pub fn icon_button(id: impl Into<SharedString>, glyph: &'static str) -> Stateful<Div> {
    icon(glyph, 10.)
        .id(id.into())
        .size(px(22.))
        .flex_shrink_0()
        .rounded(px(6.))
        .text_color(ink(W4))
        .cursor_pointer()
        .hover(|d| d.bg(tone(0.07)).text_color(ink(W1)))
}

pub const GLYPH_MORE: &str = "\u{E712}";
pub const GLYPH_ADD: &str = "\u{E710}";
pub const GLYPH_STOP: &str = "\u{E71A}";
pub const GLYPH_SEARCH: &str = "\u{E721}";
pub const GLYPH_SETTINGS: &str = "\u{E713}";
pub const GLYPH_CLOSE: &str = "\u{E711}";
pub const GLYPH_CHEVRON_UP: &str = "\u{E70E}";
pub const GLYPH_CHEVRON_DOWN: &str = "\u{E70D}";

impl Desk {
    // ---- intents ----

    fn workspace_tabs(&self, ws_id: &str) -> Vec<&TabDto> {
        self.store
            .tabs
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws_id))
            .collect()
    }

    pub(crate) fn subdirector_action(&self, ws_id: &str) -> (SubDirectorAction, Option<String>) {
        let lead = self
            .workspace_tabs(ws_id)
            .into_iter()
            .find(|t| t.effective_role() == TabRole::Subdirector);
        match lead {
            None => (SubDirectorAction::Spawn, None),
            Some(t) if matches!(t.status, TabStatus::Exited | TabStatus::Error) => {
                (SubDirectorAction::Resume, Some(t.id.clone()))
            }
            Some(t) => (SubDirectorAction::Open, Some(t.id.clone())),
        }
    }

    pub(crate) fn prunable_count(&self) -> usize {
        self.store.tabs.iter().filter(|t| is_prunable(t)).count()
    }

    pub(crate) fn tab_menu(&self, id: &str) -> Vec<MenuItem> {
        let Some(tab) = self.store.tab(id) else {
            return Vec::new();
        };
        let item = |label: &str, control| MenuItem {
            label: label.into(),
            control,
            danger: false,
        };
        let mut items = Vec::new();
        if tab.status == TabStatus::Working && self.can_interrupt(tab) {
            items.push(item("Stop", Control::StopTab(id.into())));
        }
        if tab.has_pty() {
            let to = match self.view_mode(tab) {
                ViewMode::Feed => "Show terminal",
                ViewMode::Terminal => "Show transcript",
            };
            items.push(item(to, Control::ToggleView(id.into())));
        }
        items.push(item("Rename", Control::RenameTab(id.into())));
        items.push(item(
            if tab.driver.is_agent() {
                "Restart and resume"
            } else {
                "Restart"
            },
            Control::RestartTab(id.into()),
        ));
        if let Some(ws) = &tab.workspace_id {
            items.push(item(
                "New tab here",
                Control::NewTab {
                    workspace_id: Some(ws.clone()),
                },
            ));
        }
        items.push(MenuItem {
            label: "Close".into(),
            control: Control::CloseTab(id.into()),
            danger: true,
        });
        items
    }

    pub(crate) fn workspace_menu(&self, ws_id: &str) -> Vec<MenuItem> {
        let (sub, _) = self.subdirector_action(ws_id);
        vec![
            MenuItem {
                label: "New tab here".into(),
                control: Control::NewTab {
                    workspace_id: Some(ws_id.into()),
                },
                danger: false,
            },
            MenuItem {
                label: sub.label().into(),
                control: Control::SubDirector(ws_id.into()),
                danger: false,
            },
            MenuItem {
                label: "Rename".into(),
                control: Control::RenameWorkspace(ws_id.into()),
                danger: false,
            },
            MenuItem {
                label: "Close workspace".into(),
                control: Control::CloseWorkspace(ws_id.into()),
                danger: true,
            },
        ]
    }

    pub(crate) fn fleet_menu(&self) -> Vec<MenuItem> {
        let mut items = vec![
            MenuItem {
                label: "New workspace".into(),
                control: Control::NewWorkspace,
                danger: false,
            },
            MenuItem {
                label: "New tab".into(),
                control: Control::NewTab {
                    workspace_id: self.selected_workspace(),
                },
                danger: false,
            },
        ];
        let n = self.prunable_count();
        if n > 0 {
            items.push(MenuItem {
                label: format!("Prune exited ({n})"),
                control: Control::PruneExited,
                danger: true,
            });
        }
        items
    }

    pub(crate) fn selected_workspace(&self) -> Option<String> {
        self.selected_tab().and_then(|t| t.workspace_id.clone())
    }

    pub(crate) fn can_interrupt(&self, tab: &TabDto) -> bool {
        self.client().is_none() || interrupt_op(tab, &self.store.caps).is_some()
    }

    pub fn run_control(&mut self, control: Control, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        match control {
            Control::NewWorkspace => self.open_modal(ModalKind::NewWorkspace, window, cx),
            Control::NewTab { workspace_id } => {
                self.open_modal(ModalKind::NewTab { workspace_id }, window, cx);
            }
            Control::RenameTab(id) => {
                self.open_modal(ModalKind::Rename(RenameTarget::Tab(id)), window, cx);
            }
            Control::RenameWorkspace(id) => {
                self.open_modal(ModalKind::Rename(RenameTarget::Workspace(id)), window, cx);
            }
            Control::RestartTab(id) => {
                let Some(tab) = self.store.tab(&id).cloned() else {
                    return;
                };
                let op = MuxOp::RestartTab {
                    id,
                    req: RestartTabRequest::default(),
                };
                if is_busy(&tab) {
                    self.confirm(
                        op,
                        format!("Restart {}?", tab.title),
                        "The turn in progress stops. The conversation resumes in place.".into(),
                        "Restart",
                        window,
                        cx,
                    );
                } else {
                    self.run_op(op, cx);
                }
            }
            Control::StopTab(id) => self.stop_tab(&id, cx),
            Control::CloseTab(id) => {
                let Some(tab) = self.store.tab(&id).cloned() else {
                    return;
                };
                let op = MuxOp::CloseTab { id };
                if is_busy(&tab) {
                    self.confirm(
                        op,
                        format!("Close {}?", tab.title),
                        "It is still working. Closing ends the process and drops the turn in progress."
                            .into(),
                        "Close",
                        window,
                        cx,
                    );
                } else {
                    self.run_op(op, cx);
                }
            }
            Control::CloseWorkspace(id) => {
                let Some(ws) = self.store.workspace(&id).cloned() else {
                    return;
                };
                let tabs = self.workspace_tabs(&id).len();
                let body = match tabs {
                    0 => "It has no open tabs.".to_owned(),
                    1 => "Its one open tab closes with it.".to_owned(),
                    n => format!("All {n} of its tabs close with it."),
                };
                self.confirm(
                    MuxOp::CloseWorkspace { id },
                    format!("Close workspace {}?", ws.name),
                    body,
                    "Close workspace",
                    window,
                    cx,
                );
            }
            Control::PruneExited => {
                let names: Vec<String> = self
                    .store
                    .tabs
                    .iter()
                    .filter(|t| is_prunable(t))
                    .map(|t| t.title.clone())
                    .collect();
                if names.is_empty() {
                    self.show_toast("nothing to prune".into(), cx);
                    return;
                }
                let shown = names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let more = names.len().saturating_sub(4);
                let body = if more > 0 {
                    format!("{shown} and {more} more.")
                } else {
                    format!("{shown}.")
                };
                self.confirm(
                    MuxOp::PruneTabs,
                    format!(
                        "Close {} exited or failed {}?",
                        names.len(),
                        if names.len() == 1 { "tab" } else { "tabs" }
                    ),
                    body,
                    "Prune",
                    window,
                    cx,
                );
            }
            Control::ToggleView(id) => {
                if self.selected.as_deref() != Some(id.as_str()) {
                    self.select_tab(&id, cx);
                }
                self.toggle_terminal(window, cx);
            }
            Control::SubDirector(ws_id) => self.subdirector(&ws_id, cx),
        }
        cx.notify();
    }

    fn subdirector(&mut self, ws_id: &str, cx: &mut Context<Self>) {
        let Some(ws) = self.store.workspace(ws_id).cloned() else {
            return;
        };
        match self.subdirector_action(ws_id) {
            (SubDirectorAction::Open, Some(id)) => self.select_tab(&id, cx),
            (SubDirectorAction::Resume, Some(id)) => {
                self.select_tab(&id, cx);
                self.run_op(
                    MuxOp::RestartTab {
                        id,
                        req: RestartTabRequest::default(),
                    },
                    cx,
                );
            }
            _ => {
                let role = self.config.subdirector.clone();
                self.run_op(
                    MuxOp::CreateTab(CreateTabRequest {
                        driver: role.as_ref().map_or(AgentDriverKind::Claude, |r| r.driver),
                        cwd: ws.cwd,
                        workspace_id: Some(ws.id),
                        title: Some("Sub-director".into()),
                        model: role.and_then(|r| r.model),
                        role: TabRole::Subdirector,
                        initial_prompt: None,
                        transport: None,
                        auto_approve: None,
                    }),
                    cx,
                );
            }
        }
    }

    pub(crate) fn stop_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.store.tab(id).cloned() else {
            return;
        };
        match interrupt_op(&tab, &self.store.caps) {
            Some(op) => self.run_op(op, cx),
            None => self.show_toast("this daemon cannot interrupt structured tabs".into(), cx),
        }
    }

    /// Sends an operation to the daemon, or plays it against the mock fleet.
    pub fn run_op(&mut self, op: MuxOp, cx: &mut Context<Self>) {
        let label = op.label();
        match &self.backend {
            Backend::Live(client) => {
                if client.is_read_only() {
                    self.show_toast(format!("read-only session: {label} not sent"), cx);
                    return;
                }
                if let Some(cap) = op.needs()
                    && !self.store.caps.has(cap)
                {
                    self.show_toast(format!("{label} needs a newer daemon"), cx);
                    return;
                }
                streams::spawn_mux_op(client.clone(), op, self.emit.clone());
            }
            Backend::Mock => {
                let result = self.mock_daemon.apply(&op, &self.store, now_ms());
                let ok = result.is_ok();
                match result {
                    Ok(events) => self.apply_op_events(&events, cx),
                    Err(err) => self.show_toast(format!("{label}: {err}"), cx),
                }
                if ok {
                    self.show_toast(format!("{label}: done"), cx);
                }
            }
        }
        cx.notify();
    }

    /// Applies what an operation produced and follows it: a new tab gets selected, a new
    /// workspace opens.
    pub(crate) fn apply_op_events(&mut self, events: &[MuxEvent], cx: &mut Context<Self>) {
        for event in events {
            self.store.apply_mux(event);
        }
        for event in events {
            match event {
                MuxEvent::TabCreated { tab } => {
                    if let Some(ws) = &tab.workspace_id {
                        self.open_workspace(ws.clone());
                    }
                    self.select_tab(&tab.id, cx);
                }
                MuxEvent::WorkspaceCreated { workspace } => {
                    self.open_workspace(workspace.id.clone());
                }
                _ => {}
            }
        }
        if self
            .selected
            .as_ref()
            .is_none_or(|id| self.store.tab(id).is_none())
        {
            self.selected = None;
            if let Some(id) = self.store.tabs.first().map(|t| t.id.clone()) {
                self.select_tab(&id, cx);
            }
        }
        self.sync_list();
    }

    /// Reports a finished live operation. A created tab or workspace comes back in the
    /// answer, so it shows up before the event stream catches up.
    pub(crate) fn on_op_done(
        &mut self,
        op: &MuxOp,
        result: Result<serde_json::Value, String>,
        cx: &mut Context<Self>,
    ) {
        let label = op.label();
        match result {
            Ok(value) => {
                let event = match op {
                    MuxOp::CreateTab(_) => serde_json::from_value(value)
                        .ok()
                        .map(|tab| MuxEvent::TabCreated { tab: Box::new(tab) }),
                    MuxOp::CreateWorkspace(_) => serde_json::from_value(value)
                        .ok()
                        .map(|workspace| MuxEvent::WorkspaceCreated { workspace }),
                    _ => None,
                };
                if let Some(event) = event {
                    self.apply_op_events(&[event], cx);
                }
                let text = match op {
                    MuxOp::PruneTabs => "prune exited: done".to_owned(),
                    _ => format!("{label}: done"),
                };
                self.show_toast(text, cx);
            }
            Err(err) if is_missing_route(&err) => {
                self.show_toast(format!("{label} needs a newer daemon"), cx);
            }
            Err(err) => self.show_toast(format!("{label} failed: {err}"), cx),
        }
    }

    // ---- menus ----

    pub fn open_menu(
        &mut self,
        target: MenuTarget,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.palette = None;
        self.menu = Some(MenuState {
            target,
            at,
            selected: 0,
            focus,
        });
        cx.notify();
    }

    fn menu_items(&self) -> Vec<MenuItem> {
        match self.menu.as_ref().map(|m| &m.target) {
            Some(MenuTarget::Tab(id)) => self.tab_menu(id),
            Some(MenuTarget::Workspace(id)) => self.workspace_menu(id),
            Some(MenuTarget::Fleet) => self.fleet_menu(),
            None => Vec::new(),
        }
    }

    pub(crate) fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn on_menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.menu_items().len();
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        match event.keystroke.key.as_str() {
            "up" | "k" => menu.selected = menu.selected.saturating_sub(1),
            "down" | "j" | "tab" => {
                menu.selected = (menu.selected + 1).min(count.saturating_sub(1))
            }
            "escape" => self.close_menu(window, cx),
            "enter" | "space" => {
                let selected = menu.selected;
                if let Some(item) = self.menu_items().into_iter().nth(selected) {
                    window.focus(&self.focus, cx);
                    self.run_control(item.control, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn menu_layer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let menu = self.menu.as_ref()?;
        let items = self.menu_items();
        if items.is_empty() {
            return None;
        }
        let viewport = window.viewport_size();
        let height = items.len() as f32 * 30. + 12.;
        let x = f32::from(menu.at.x).min(f32::from(viewport.width) - MENU_WIDTH - 8.);
        let y = f32::from(menu.at.y).min(f32::from(viewport.height) - height - 8.);
        let rows = items.into_iter().enumerate().map(|(i, item)| {
            let control = item.control.clone();
            let active = i == menu.selected;
            div()
                .id(SharedString::from(format!("menu-{i}")))
                .h(px(30.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .text_size(crate::theme::spx(12.5))
                .text_color(if item.danger {
                    fail(0.95)
                } else {
                    ink(if active { W1 } else { W2 })
                })
                .when(active, |d| d.bg(tone(0.08)))
                .hover(|d| d.bg(tone(0.06)))
                .cursor_pointer()
                .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                    window.focus(&desk.focus, cx);
                    desk.run_control(control.clone(), window, cx);
                }))
                .child(item.label)
        });
        Some(
            glass(self.blur)
                .id("menu")
                .track_focus(&menu.focus)
                .key_context(MODAL_CONTEXT)
                .on_key_down(cx.listener(Self::on_menu_key))
                .on_mouse_down_out(cx.listener(|desk, _: &MouseDownEvent, window, cx| {
                    desk.close_menu(window, cx);
                }))
                .occlude()
                .absolute()
                .left(px(x.max(8.)))
                .top(px(y.max(TITLEBAR_HEIGHT)))
                .w(px(MENU_WIDTH))
                // 6 px padding inside a 12 px radius keeps the 6 px rows concentric.
                .rounded(px(12.))
                .p(px(6.))
                .flex()
                .flex_col()
                .children(rows),
        )
    }

    // ---- modals ----

    fn new_field(
        &mut self,
        label: &'static str,
        placeholder: &str,
        text: &str,
        multiline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Field, Subscription) {
        let input = cx.new(|cx| {
            let mut input = TextInput::new(placeholder, multiline, cx);
            input.set_text(text, cx);
            input
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |desk, input, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Submit { .. } => desk.submit_modal(window, cx),
                    InputEvent::Cancel => desk.close_modal(window, cx),
                    InputEvent::Tab { back } => {
                        let stop = desk.modal.as_ref().and_then(|m| {
                            let picker = usize::from(matches!(m.kind, ModalKind::NewTab { .. }));
                            m.fields
                                .iter()
                                .position(|f| &f.input == input)
                                .map(|i| i + picker)
                        });
                        desk.focus_modal_stop(stop.unwrap_or(0), *back, window, cx);
                    }
                    InputEvent::Changed => {
                        if let Some(modal) = desk.modal.as_mut() {
                            modal.error = None;
                        }
                    }
                    InputEvent::Up
                    | InputEvent::Down
                    | InputEvent::PasteImage(_)
                    | InputEvent::PastePaths(_) => {}
                }
                cx.notify();
            },
        );
        (Field { label, input }, sub)
    }

    pub fn open_modal(&mut self, kind: ModalKind, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.menu = None;
        let mut specs: Vec<(&'static str, String, String, bool)> = Vec::new();
        match &kind {
            ModalKind::NewWorkspace => {
                specs.push((
                    "Directory",
                    "C:\\path\\to\\project".into(),
                    String::new(),
                    false,
                ));
                specs.push((
                    "Name",
                    "Defaults to the folder name".into(),
                    String::new(),
                    false,
                ));
            }
            ModalKind::NewTab { workspace_id } => {
                let cwd = workspace_id
                    .as_deref()
                    .and_then(|id| self.store.workspace(id))
                    .map(|w| w.cwd.clone())
                    .unwrap_or_default();
                let model = self
                    .prefs
                    .model_for(self.default_driver())
                    .unwrap_or_default()
                    .to_owned();
                specs.push(("Title", "Optional".into(), String::new(), false));
                specs.push(("Model", "Driver default".into(), model, false));
                specs.push((
                    "Working directory",
                    "C:\\path\\to\\project".into(),
                    cwd,
                    false,
                ));
                specs.push((
                    "Initial prompt",
                    "Optional, sent once the agent is ready".into(),
                    String::new(),
                    true,
                ));
            }
            ModalKind::Rename(target) => {
                let current = match target {
                    RenameTarget::Tab(id) => self.store.tab(id).map(|t| t.title.clone()),
                    RenameTarget::Workspace(id) => self.store.workspace(id).map(|w| w.name.clone()),
                };
                specs.push(("Name", String::new(), current.unwrap_or_default(), false));
            }
            ModalKind::Confirm { .. } => {}
        }
        let mut fields = Vec::new();
        let mut subs = Vec::new();
        for (label, placeholder, text, multiline) in specs {
            let (field, sub) = self.new_field(label, &placeholder, &text, multiline, window, cx);
            fields.push(field);
            subs.push(sub);
        }
        let driver = self.default_driver();
        let focus = cx.focus_handle();
        let first_is_picker = matches!(kind, ModalKind::NewTab { .. });
        match fields.first() {
            Some(field) if !first_is_picker => window.focus(&field.input.focus_handle(cx), cx),
            _ => window.focus(&focus, cx),
        }
        let auto_approve = self.prefs.auto_approve;
        self.modal = Some(ModalState {
            kind,
            fields,
            driver,
            transport: TransportChoice::Auto,
            auto_approve,
            advanced: false,
            focus,
            error: None,
            _subs: subs,
        });
        cx.notify();
    }

    fn default_driver(&self) -> AgentDriverKind {
        self.config
            .default_session_driver
            .filter(|d| AgentDriverKind::ALL.contains(d))
            .unwrap_or(AgentDriverKind::Claude)
    }

    /// Picks the New tab driver. A model that was still the previous driver's preset follows
    /// the switch; one the user typed stays.
    pub(crate) fn set_modal_driver(&mut self, driver: AgentDriverKind, cx: &mut Context<Self>) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let old = std::mem::replace(&mut modal.driver, driver);
        if !TransportChoice::Structured.available(driver)
            && modal.transport == TransportChoice::Structured
        {
            modal.transport = TransportChoice::Auto;
        }
        let Some(model) = modal
            .fields
            .get(1)
            .filter(|_| matches!(modal.kind, ModalKind::NewTab { .. }))
        else {
            return;
        };
        let typed = model.input.read(cx).text().trim().to_owned();
        if typed.is_empty() || Some(typed.as_str()) == self.prefs.model_for(old) {
            let next = self.prefs.model_for(driver).unwrap_or_default().to_owned();
            model
                .input
                .update(cx, |input, cx| input.set_text(&next, cx));
        }
    }

    fn confirm(
        &mut self,
        op: MuxOp,
        title: String,
        body: String,
        verb: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_modal(
            ModalKind::Confirm {
                op,
                title,
                body,
                verb,
            },
            window,
            cx,
        );
    }

    pub(crate) fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// Focus stops are the driver picker (when shown) followed by the fields; `from` is the
    /// stop that has focus.
    fn focus_modal_stop(
        &mut self,
        from: usize,
        back: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        let picker = matches!(modal.kind, ModalKind::NewTab { .. });
        let stops = modal.fields.len() + usize::from(picker);
        if stops == 0 {
            return;
        }
        let next = if back {
            (from + stops - 1) % stops
        } else {
            (from + 1) % stops
        };
        let field = if picker {
            next.checked_sub(1)
        } else {
            Some(next)
        };
        match field.and_then(|i| modal.fields.get(i)) {
            Some(f) => window.focus(&f.input.focus_handle(cx), cx),
            None => window.focus(&modal.focus, cx),
        }
        cx.notify();
    }

    fn on_modal_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let key = event.keystroke.key.as_str();
        let picker = matches!(modal.kind, ModalKind::NewTab { .. });
        let at = AgentDriverKind::ALL
            .iter()
            .position(|d| *d == modal.driver)
            .unwrap_or(0);
        match key {
            "escape" => self.close_modal(window, cx),
            "enter" => self.submit_modal(window, cx),
            "tab" => self.focus_modal_stop(0, event.keystroke.modifiers.shift, window, cx),
            "left" if picker => self.set_modal_driver(AgentDriverKind::ALL[(at + 4) % 5], cx),
            "right" if picker => self.set_modal_driver(AgentDriverKind::ALL[(at + 1) % 5], cx),
            "1" | "2" | "3" | "4" | "5" if picker => {
                let n: usize = key.parse().unwrap_or(1);
                self.set_modal_driver(AgentDriverKind::ALL[n - 1], cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn field_text(&self, i: usize, cx: &Context<Self>) -> String {
        self.modal
            .as_ref()
            .and_then(|m| m.fields.get(i))
            .map(|f| f.input.read(cx).text().trim().to_owned())
            .unwrap_or_default()
    }

    fn modal_error(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(modal) = self.modal.as_mut() {
            modal.error = Some(text.to_owned());
        }
        cx.notify();
    }

    /// A path the daemon on this machine can open. The mock fleet's paths are made up.
    fn check_dir(&self, path: &str) -> Result<(), &'static str> {
        if path.is_empty() {
            return Err("Enter a directory.");
        }
        if self.client().is_some() && !std::path::Path::new(path).is_dir() {
            return Err("That directory does not exist on this machine.");
        }
        Ok(())
    }

    pub(crate) fn submit_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        let op = match &modal.kind {
            ModalKind::NewWorkspace => {
                let cwd = self.field_text(0, cx);
                if let Err(err) = self.check_dir(&cwd) {
                    return self.modal_error(err, cx);
                }
                MuxOp::CreateWorkspace(CreateWorkspaceRequest {
                    cwd,
                    name: optional(&self.field_text(1, cx)),
                })
            }
            ModalKind::NewTab { workspace_id } => {
                let cwd = self.field_text(2, cx);
                if let Err(err) = self.check_dir(&cwd) {
                    return self.modal_error(err, cx);
                }
                if !self.driver_available(modal.driver) {
                    return self.modal_error("That driver is not installed on this machine.", cx);
                }
                let model = self.field_text(1, cx);
                if let Err(err) = hrn_desk_core::settings::check_model(&model) {
                    return self.modal_error(&err, cx);
                }
                let transport = if modal.advanced && self.offers_transport() {
                    match modal.transport.transport(modal.driver) {
                        Ok(t) => t,
                        Err(err) => return self.modal_error(err, cx),
                    }
                } else {
                    None
                };
                MuxOp::CreateTab(CreateTabRequest {
                    driver: modal.driver,
                    cwd,
                    workspace_id: workspace_id.clone(),
                    title: optional(&self.field_text(0, cx)),
                    model: optional(&self.field_text(1, cx)),
                    role: TabRole::Session,
                    initial_prompt: optional(&self.field_text(3, cx)),
                    transport,
                    auto_approve: modal.auto_approve.then_some(true),
                })
            }
            ModalKind::Rename(target) => {
                let name = self.field_text(0, cx);
                if name.is_empty() {
                    return self.modal_error("Enter a name.", cx);
                }
                match target {
                    RenameTarget::Tab(id) => MuxOp::RenameTab {
                        id: id.clone(),
                        title: name,
                    },
                    RenameTarget::Workspace(id) => MuxOp::RenameWorkspace {
                        id: id.clone(),
                        name,
                    },
                }
            }
            ModalKind::Confirm { op, .. } => op.clone(),
        };
        self.close_modal(window, cx);
        self.run_op(op, cx);
    }

    pub(crate) fn offers_transport(&self) -> bool {
        offers_transport(&self.store.caps, self.client().is_none())
    }

    /// "Advanced" disclosure of New tab: the transport the tab starts on.
    fn advanced_block(&self, modal: &ModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let open = modal.advanced;
        let driver = modal.driver;
        let hint = match modal.transport {
            TransportChoice::Auto => "The daemon picks the driver's default.",
            TransportChoice::Pty => "The agent's own terminal UI, shown in Terminal.",
            TransportChoice::Structured => "Typed events: transcript, approvals and forms.",
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .id("modal-advanced")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(20.))
                    .cursor_pointer()
                    .text_size(crate::theme::spx(11.5))
                    .text_color(ink(W4))
                    .hover(|d| d.text_color(ink(W2)))
                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                        if let Some(m) = desk.modal.as_mut() {
                            m.advanced = !m.advanced;
                        }
                        cx.notify();
                    }))
                    .child(
                        crate::icons::glyph(if open { "\u{E70D}" } else { "\u{E76C}" }, 7.5)
                            .w(px(10.)),
                    )
                    .child("Advanced"),
            )
            .when(open, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(crate::theme::spx(11.5))
                                .text_color(ink(W4))
                                .child("Transport"),
                        )
                        .child(crate::widgets::segmented(
                            "transport",
                            TransportChoice::ALL
                                .iter()
                                .map(|t| {
                                    crate::widgets::Segment::new(t.label(), *t == modal.transport)
                                        .enabled(t.available(driver))
                                })
                                .collect(),
                            |desk, i, _, _| {
                                if let Some(m) = desk.modal.as_mut() {
                                    m.transport = TransportChoice::ALL[i];
                                    m.error = None;
                                }
                            },
                            cx,
                        ))
                        .child(
                            div()
                                .text_size(crate::theme::spx(11.5))
                                .text_color(ink(W4))
                                .child(hint),
                        ),
                )
            })
    }

    pub(crate) fn driver_available(&self, driver: AgentDriverKind) -> bool {
        self.config
            .detected_drivers
            .iter()
            .find(|d| d.driver == driver)
            .is_none_or(|d| d.available)
    }

    fn driver_picker(
        &self,
        modal: &ModalState,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let options = AgentDriverKind::ALL
            .into_iter()
            .enumerate()
            .map(|(i, driver)| {
                let active = driver == modal.driver;
                let available = self.driver_available(driver);
                div()
                    .id(SharedString::from(format!("driver-{}", driver.badge())))
                    .flex_1()
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .rounded(px(6.))
                    .text_size(crate::theme::spx(12.5))
                    .text_color(ink(if active {
                        W1
                    } else if available {
                        W3
                    } else {
                        W5
                    }))
                    .when(active, |d| d.bg(tone(0.1)))
                    .when(!active, |d| d.hover(|d| d.bg(tone(0.05))))
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                        desk.set_modal_driver(driver, cx);
                        if let Some(modal) = desk.modal.as_ref() {
                            window.focus(&modal.focus, cx);
                        }
                        cx.notify();
                    }))
                    .child(driver.label())
                    .child(mono(11., W5).child((i + 1).to_string()))
            });
        div()
            .id("driver-picker")
            .track_focus(&modal.focus)
            .flex()
            .gap(px(2.))
            .p(px(3.))
            // 3 px around 6 px options.
            .rounded(px(9.))
            .border_1()
            .border_color(tone(if focused { 0.24 } else { 0.08 }))
            .children(options)
    }

    pub(crate) fn modal_layer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let modal = self.modal.as_ref()?;
        let (title, subtitle, verb) = match &modal.kind {
            ModalKind::NewWorkspace => (
                "New workspace".to_owned(),
                "A project directory the fleet works in.".to_owned(),
                "Create",
            ),
            ModalKind::NewTab { workspace_id } => {
                let ws = workspace_id
                    .as_deref()
                    .and_then(|id| self.store.workspace(id))
                    .map_or_else(
                        || "No workspace: matched by directory.".to_owned(),
                        |w| format!("In {}", w.name),
                    );
                ("New tab".to_owned(), ws, "Create")
            }
            ModalKind::Rename(RenameTarget::Tab(_)) => {
                ("Rename tab".to_owned(), String::new(), "Rename")
            }
            ModalKind::Rename(RenameTarget::Workspace(_)) => {
                ("Rename workspace".to_owned(), String::new(), "Rename")
            }
            ModalKind::Confirm {
                title, body, verb, ..
            } => (title.clone(), body.clone(), *verb),
        };
        let danger = matches!(&modal.kind, ModalKind::Confirm { .. });
        let picker_focused = modal.focus.is_focused(window);
        let fields = modal
            .fields
            .iter()
            .map(|field| {
                let focused = field.input.focus_handle(cx).is_focused(window);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(crate::theme::spx(11.5))
                            .text_color(ink(W4))
                            .child(field.label),
                    )
                    .child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(tone(if focused { 0.24 } else { 0.08 }))
                            .bg(tone(0.03))
                            .text_size(crate::theme::spx(13.))
                            .child(field.input.clone()),
                    )
            })
            .collect::<Vec<_>>();
        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(30.))
                .px(px(14.))
                .flex()
                .items_center()
                .rounded(px(8.))
                .text_size(crate::theme::spx(12.5))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(primary && !danger, |d| {
                    d.bg(ink(W1)).text_color(on_accent())
                })
                .when(primary && danger, |d| {
                    d.bg(fail(0.9)).text_color(on_accent())
                })
                .when(!primary, |d| {
                    d.text_color(ink(W2)).hover(|d| d.bg(tone(0.06)))
                })
                .child(label)
        };
        let hint = if matches!(modal.kind, ModalKind::NewTab { .. }) {
            "\u{2190} \u{2192} driver \u{00B7} Tab next \u{00B7} Enter create"
        } else {
            "Enter confirm \u{00B7} Esc cancel"
        };
        Some(
            div()
                .id("modal-scrim")
                .absolute()
                .inset_0()
                .bg(scrim())
                .occlude()
                .flex()
                .justify_center()
                .items_center()
                // Sit a little above the optical centre.
                .pb(px(TITLEBAR_HEIGHT))
                .on_click(
                    cx.listener(|desk, _: &ClickEvent, window, cx| desk.close_modal(window, cx)),
                )
                .child(
                    glass(self.blur)
                        .id("modal")
                        .key_context(MODAL_CONTEXT)
                        .on_key_down(cx.listener(Self::on_modal_key))
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .when(modal.fields.is_empty(), |d| d.track_focus(&modal.focus))
                        .w(px(MODAL_WIDTH))
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(crate::theme::spx(15.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ink(W1))
                                        .child(title),
                                )
                                .when(!subtitle.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .text_size(crate::theme::spx(12.5))
                                            .text_color(ink(W3))
                                            .child(subtitle),
                                    )
                                }),
                        )
                        .when(matches!(modal.kind, ModalKind::NewTab { .. }), |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(crate::theme::spx(11.5))
                                            .text_color(ink(W4))
                                            .child("Driver"),
                                    )
                                    .child(self.driver_picker(modal, picker_focused, cx)),
                            )
                        })
                        .children(fields)
                        .when(matches!(modal.kind, ModalKind::NewTab { .. }), |d| {
                            let yolo = modal.auto_approve;
                            d.child(crate::widgets::switch(
                                "modal-auto-approve",
                                "Auto-approve tools (YOLO)",
                                yolo,
                                move |desk, _, cx| {
                                    if let Some(m) = desk.modal.as_mut() {
                                        m.auto_approve = !yolo;
                                    }
                                    cx.notify();
                                },
                                cx,
                            ))
                        })
                        .when(
                            matches!(modal.kind, ModalKind::NewTab { .. })
                                && self.offers_transport(),
                            |d| d.child(self.advanced_block(modal, cx)),
                        )
                        .when_some(modal.error.clone(), |d, err| {
                            d.child(
                                div()
                                    .text_size(crate::theme::spx(12.))
                                    .text_color(fail(0.95))
                                    .child(err),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .pt(px(4.))
                                .child(
                                    div()
                                        .flex_1()
                                        .font_family(mono_family())
                                        .text_size(crate::theme::spx(10.5))
                                        .text_color(ink(W5))
                                        .child(hint),
                                )
                                .child(button("modal-cancel", "Cancel", false).on_click(
                                    cx.listener(|desk, _: &ClickEvent, window, cx| {
                                        desk.close_modal(window, cx)
                                    }),
                                ))
                                .child(button("modal-ok", verb, true).on_click(cx.listener(
                                    |desk, _: &ClickEvent, window, cx| {
                                        desk.submit_modal(window, cx)
                                    },
                                ))),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_routes_read_as_an_old_daemon() {
        assert!(is_missing_route(
            "HTTP 404: {\"error\":\"unknown mux route\"}"
        ));
        assert!(!is_missing_route("HTTP 404: unknown tab `tab_9`"));
        assert!(!is_missing_route("HTTP 500: route exploded"));
        // A daemon with `typed_errors`.
        assert!(is_missing_route("unknown mux route (HTTP 404 not_found)"));
        assert!(!is_missing_route(
            "not found: unknown tab `tab_9` (HTTP 404 not_found)"
        ));
    }

    #[test]
    fn subdirector_label_matches_the_action() {
        assert_eq!(SubDirectorAction::Spawn.label(), "Spawn sub-director");
    }
}

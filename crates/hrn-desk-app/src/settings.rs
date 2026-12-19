//! The Settings screen: fleet defaults (`[mux]` through the daemon, `[tools] approval_mode`
//! in the hrn config file), per-driver models and appearance in hrn-desk's prefs, and a
//! read-only view of the connection.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, ElementId, Entity, Focusable, FontWeight,
    ScrollHandle, SharedString, Subscription, Window, div, px,
};
use hrn_desk_core::Connection;
use hrn_desk_core::autostart::{INSTALL_UNIX, INSTALL_WINDOWS, StartError};
use hrn_desk_core::protocol::{AgentDriverKind, MuxConfigDto};
use hrn_desk_core::settings::{
    APPROVAL_MODES, DeskPrefs, GRADIENT_RANGE, MuxSettings, NotifySound, SettingsField,
    SurfacePalette, TINT_RANGE, ThemeChoice, ToolCards, UI_SCALE_PRESETS, UI_SCALE_RANGE,
    approval_mode, check_model, read_approval_mode, snap_ui_scale, write_approval_mode,
};
use hrn_desk_core::streams::CoreMsg;

use crate::controls::GLYPH_CLOSE;
use crate::desk::{Backend, DaemonStart, Desk};
use crate::input::{InputEvent, TextInput};
use crate::theme::{W1, W2, W3, W4, W5, chip, fail, ink, mono, mono_family, on_accent, tone};
use crate::widgets::{Segment, field_box, segmented, slider, switch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    General,
    Appearance,
    Connection,
    Remote,
    Updates,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Appearance,
        Self::Connection,
        Self::Remote,
        Self::Updates,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Connection => "Connection",
            Self::Remote => "Remote",
            Self::Updates => "Updates",
        }
    }

    /// `--select settings` or `--select settings:<section>` opens Settings at launch.
    pub(crate) fn from_select(select: &str) -> Option<Self> {
        let select = select.trim().to_lowercase();
        let rest = select.strip_prefix("settings")?;
        let name = rest.strip_prefix(':').unwrap_or(rest);
        if name.is_empty() {
            return Some(Self::General);
        }
        Self::ALL
            .into_iter()
            .find(|s| s.label().eq_ignore_ascii_case(name))
    }
}

/// The `hrn` on `PATH` and what it says about itself.
#[derive(Clone, Debug, Default)]
pub struct HrnBinary {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
}

const ROLE_DRIVERS: [AgentDriverKind; 4] = [
    AgentDriverKind::Claude,
    AgentDriverKind::Agy,
    AgentDriverKind::Codex,
    AgentDriverKind::Hrn,
];

pub struct SettingsState {
    pub section: Section,
    /// `None` until the daemon's config arrives; the `[mux]` fields stay read-only until then.
    pub base: Option<MuxSettings>,
    pub draft: Option<MuxSettings>,
    pub approval_base: Option<&'static str>,
    pub approval: Option<&'static str>,
    /// The hrn config file could not be read, so approval mode is not editable.
    pub approval_error: Option<String>,
    pub director_model: Entity<TextInput>,
    pub subdirector_model: Entity<TextInput>,
    pub models: Vec<(AgentDriverKind, Entity<TextInput>)>,
    pub remote_url: Entity<TextInput>,
    pub errors: Vec<(SettingsField, String)>,
    pub saving: bool,
    pub scroll: ScrollHandle,
    pub smooth: crate::scroll::SmoothScroll,
    _subs: Vec<Subscription>,
}

impl SettingsState {
    fn error(&self, field: SettingsField) -> Option<&str> {
        self.errors
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, e)| e.as_str())
    }
}

fn find_hrn() -> HrnBinary {
    let path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .flat_map(|dir| ["hrn.exe", "hrn"].map(|name| dir.join(name)))
            .find(|p| p.is_file())
    });
    let version = path.as_ref().and_then(|exe| {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: a GUI parent would otherwise flash a console.
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd.output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!text.is_empty()).then_some(text)
    });
    HrnBinary { path, version }
}

impl Desk {
    pub(crate) fn mux_settings_editable(&self) -> bool {
        self.config_raw.is_object()
    }

    /// Shows `section` in open Settings, from its top.
    pub(crate) fn scroll_settings_to(&mut self, section: Section) {
        if let Some(state) = self.settings.as_mut() {
            if state.section != section {
                state.smooth.cancel();
                state.scroll.set_offset(gpui::point(px(0.), px(0.)));
            }
            state.section = section;
        }
    }

    pub fn open_settings(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.menu = None;
        self.modal = None;
        if self.settings.is_some() {
            self.scroll_settings_to(section);
            cx.notify();
            return;
        }
        let base = self
            .mux_settings_editable()
            .then(|| MuxSettings::from_config(&self.config_raw));
        let (approval_base, approval_error) = match self.settings_env.hrn_config_path() {
            Some(path) => match read_approval_mode(&path) {
                Ok(mode) => (mode, None),
                Err(err) => (None, Some(err)),
            },
            None => (
                None,
                Some("no home directory to find the hrn config in".into()),
            ),
        };
        let mut subs = Vec::new();
        let mut input = |text: &str, cx: &mut Context<Desk>| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new("Driver default", false, cx);
                input.set_text(text, cx);
                input
            });
            subs.push(cx.subscribe_in(
                &input,
                window,
                |desk, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Submit { .. } => desk.save_settings(cx),
                    InputEvent::Cancel => window.focus(&desk.focus, cx),
                    InputEvent::Changed => {
                        if let Some(s) = desk.settings.as_mut() {
                            s.errors.clear();
                        }
                        cx.notify();
                    }
                    _ => {}
                },
            ));
            input
        };
        let director_model = input(base.as_ref().map_or("", |b| b.director.model.as_str()), cx);
        let subdirector_model = input(
            base.as_ref().map_or("", |b| b.subdirector.model.as_str()),
            cx,
        );
        let mut models = Vec::new();
        for driver in AgentDriverKind::ALL {
            if driver == AgentDriverKind::Shell {
                continue;
            }
            let current = self.prefs.model_for(driver).unwrap_or_default().to_owned();
            models.push((driver, input(&current, cx)));
        }
        let remote_url = cx.new(|cx| {
            let mut input = TextInput::new("https://phone.example.ts.net", false, cx);
            let current = self
                .remote
                .status
                .as_ref()
                .map(|s| s.config.public_url.clone())
                .unwrap_or_default();
            input.set_text(&current, cx);
            input
        });
        subs.push(cx.subscribe_in(
            &remote_url,
            window,
            |desk, _, event: &InputEvent, window, cx| match event {
                InputEvent::Submit { .. } => desk.apply_remote_url(cx),
                InputEvent::Cancel => window.focus(&desk.focus, cx),
                InputEvent::Changed => cx.notify(),
                _ => {}
            },
        ));
        self.refresh_remote();
        self.refresh_daemon_update(cx);
        if self.hrn_binary.is_none() {
            self.hrn_binary = Some(HrnBinary::default());
            cx.spawn(async move |this, cx| {
                let found = cx.background_executor().spawn(async { find_hrn() }).await;
                let _ = this.update(cx, |desk, cx| {
                    desk.hrn_binary = Some(found);
                    cx.notify();
                });
            })
            .detach();
        }
        self.settings = Some(SettingsState {
            section,
            draft: base.clone(),
            base,
            approval_base,
            approval: approval_base,
            approval_error,
            director_model,
            subdirector_model,
            models,
            remote_url,
            errors: Vec::new(),
            saving: false,
            scroll: ScrollHandle::new(),
            smooth: crate::scroll::SmoothScroll::panel(),
            _subs: subs,
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            self.save_prefs(cx);
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// The draft with the model inputs read in.
    fn settings_draft(&self, cx: &Context<Self>) -> Option<MuxSettings> {
        let state = self.settings.as_ref()?;
        let mut draft = state.draft.clone()?;
        draft.director.model = state.director_model.read(cx).text().trim().to_owned();
        draft.subdirector.model = state.subdirector_model.read(cx).text().trim().to_owned();
        Some(draft)
    }

    fn model_drafts(&self, cx: &Context<Self>) -> BTreeMap<AgentDriverKind, String> {
        self.settings
            .iter()
            .flat_map(|s| &s.models)
            .map(|(d, input)| (*d, input.read(cx).text().trim().to_owned()))
            .filter(|(_, m)| !m.is_empty())
            .collect()
    }

    /// Unsaved changes, as the notes the footer shows for them.
    pub(crate) fn settings_changes(&self, cx: &Context<Self>) -> Vec<&'static str> {
        let Some(state) = self.settings.as_ref() else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        if let (Some(base), Some(draft)) = (&state.base, self.settings_draft(cx))
            && *base != draft
        {
            notes.push("Fleet defaults apply as soon as the daemon saves them.");
            if base.director != draft.director || base.subdirector != draft.subdirector {
                notes
                    .push("A running Director or Sub-director keeps its driver until it restarts.");
            }
        }
        if state.approval != state.approval_base {
            notes.push("Approval mode applies to hrn sessions started after saving.");
        }
        if self.model_drafts(cx) != self.prefs.models {
            notes.push("Driver models fill in New tab; tabs that are open keep theirs.");
        }
        notes
    }

    pub fn save_settings(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.settings.as_ref() else {
            return;
        };
        if state.saving {
            return;
        }
        let draft = self.settings_draft(cx);
        let models = self.model_drafts(cx);
        let mut errors = draft
            .as_ref()
            .map(MuxSettings::validate)
            .unwrap_or_default();
        for (driver, model) in &models {
            if let Err(err) = check_model(model) {
                errors.push((SettingsField::DriverModel(*driver), err));
            }
        }
        let mux_change = match (&state.base, &draft) {
            (Some(base), Some(draft)) if base != draft => Some(draft.apply(&self.config_raw)),
            _ => None,
        };
        let approval_change = state
            .approval
            .filter(|_| state.approval != state.approval_base);
        let models_changed = models != self.prefs.models;
        if !errors.is_empty() {
            if let Some(s) = self.settings.as_mut() {
                s.errors = errors;
            }
            cx.notify();
            return;
        }
        if mux_change.is_none() && approval_change.is_none() && !models_changed {
            self.show_toast("Nothing to save".into(), cx);
            return;
        }
        if models_changed {
            self.prefs.models = models;
            self.save_prefs(cx);
        }
        if mux_change.is_none() && approval_change.is_none() {
            self.show_toast("Settings saved".into(), cx);
            return;
        }
        let config_path = self.settings_env.hrn_config_path();
        match &self.backend {
            Backend::Live(client) if client.is_read_only() => {
                self.show_toast("read-only session: settings not saved".into(), cx);
            }
            Backend::Live(client) => {
                let client = client.clone();
                let emit = self.emit.clone();
                if let Some(s) = self.settings.as_mut() {
                    s.saving = true;
                }
                std::thread::spawn(move || {
                    let mut config = None;
                    let mut error = None;
                    if let Some(patched) = mux_change {
                        match client.put_config(&patched) {
                            Ok(saved) => config = Some(Box::new(saved)),
                            Err(err) => error = Some(format!("fleet defaults: {err}")),
                        }
                    }
                    if error.is_none()
                        && let Some(mode) = approval_change
                    {
                        error = match config_path {
                            Some(path) => write_approval_mode(&path, mode)
                                .err()
                                .map(|e| format!("approval mode: {e}")),
                            None => Some("approval mode: no hrn config path".into()),
                        };
                    }
                    emit(CoreMsg::SettingsSaved { config, error });
                });
            }
            Backend::Mock => {
                let config = mux_change.map(Box::new);
                let error = approval_change.and_then(|mode| match &config_path {
                    Some(path) => write_approval_mode(path, mode).err(),
                    None => Some("no sandbox config".into()),
                });
                self.on_settings_saved(config, error, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn on_settings_saved(
        &mut self,
        config: Option<Box<serde_json::Value>>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(config) = config {
            self.set_config(*config);
        }
        let draft = self.settings_draft(cx);
        if let Some(state) = self.settings.as_mut() {
            state.saving = false;
            if error.is_none() {
                state.approval_base = state.approval;
            }
            if self.config_raw.is_object() {
                let saved = MuxSettings::from_config(&self.config_raw);
                if draft.as_ref() == Some(&saved) {
                    state.base = Some(saved);
                }
            }
        }
        match error {
            None => self.show_toast("Settings saved".into(), cx),
            Some(err) => self.show_toast(format!("Not saved: {err}"), cx),
        }
    }

    pub(crate) fn set_config(&mut self, raw: serde_json::Value) {
        self.config = serde_json::from_value::<MuxConfigDto>(raw.clone()).unwrap_or_default();
        self.config_raw = raw;
    }

    pub fn revert_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old) = self.settings.take() else {
            return;
        };
        self.open_settings(Section::General, window, cx);
        if let Some(state) = self.settings.as_mut() {
            state.scroll = old.scroll;
            state.smooth.cancel();
        }
    }

    pub(crate) fn save_prefs(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.prefs_path.clone() else {
            return;
        };
        if let Err(err) = self.prefs.save(&path) {
            self.show_toast(format!("prefs not saved: {err}"), cx);
        }
    }

    // ---- view ----

    pub(crate) fn settings_page(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = self.settings.as_ref() else {
            return div().into_any_element();
        };
        let scroll = &state.scroll;
        let current = state.section;
        let nav = Section::ALL
            .into_iter()
            .map(|section| {
                let active = section == current;
                div()
                    .id(SharedString::from(format!(
                        "settings-nav-{}",
                        section.label()
                    )))
                    .h(px(30.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(8.))
                    .text_size(crate::theme::spx(13.))
                    .text_color(ink(if active { W1 } else { W3 }))
                    .when(active, |d| d.bg(tone(0.065)))
                    .when(!active, |d| {
                        d.hover(|d| d.bg(tone(0.035)).text_color(ink(W2)))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                        desk.open_settings(section, window, cx);
                    }))
                    .child(section.label())
            })
            .collect::<Vec<_>>();
        let body = match current {
            Section::General => self.general_section(state, window, cx),
            Section::Appearance => self.appearance_section(cx),
            Section::Connection => self.connection_section(cx),
            Section::Remote => self.remote_section(state, window, cx),
            Section::Updates => self.updates_section(cx),
        };
        let page = section_block(current, body);
        let footer = self.settings_footer(state, cx);
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(24.))
                    .h(px(48.))
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(crate::theme::spx(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink(W1))
                            .child("Settings"),
                    )
                    .child(div().flex_1())
                    .child(mono(11., W5).child("Esc"))
                    .child(
                        crate::controls::icon_button("settings-close", GLYPH_CLOSE)
                            .size(px(26.))
                            .on_click(cx.listener(|desk, _: &ClickEvent, window, cx| {
                                desk.close_settings(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .gap(px(24.))
                    .pl(px(24.))
                    .child(
                        div()
                            .w(px(168.))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(nav),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .relative()
                                    .child(
                                        div()
                                            .id("settings-body")
                                            .size_full()
                                            .overflow_y_scroll()
                                            .track_scroll(scroll)
                                            .pr(px(24.))
                                            .child(page),
                                    )
                                    .child(crate::scroll::scroll_wheel_layer({
                                        let view = cx.entity().downgrade();
                                        move |event, _, cx| {
                                            view.update(cx, |desk, cx| {
                                                let Some(state) = desk.settings.as_mut() else {
                                                    return false;
                                                };
                                                let handled = crate::scroll::handle_wheel_event(
                                                    &mut state.smooth,
                                                    event,
                                                    std::time::Instant::now(),
                                                );
                                                if handled {
                                                    cx.notify();
                                                }
                                                handled
                                            })
                                            .unwrap_or(false)
                                        }
                                    })),
                            )
                            .child(footer),
                    ),
            )
            .into_any_element()
    }

    /// Unsaved-change notes and the save buttons, pinned under the page.
    fn settings_footer(&self, state: &SettingsState, cx: &mut Context<Self>) -> Div {
        let notes = self.settings_changes(cx);
        let dirty = !notes.is_empty();
        let unavailable = state
            .draft
            .is_none()
            .then_some(match &self.store.connection {
                Connection::Offline(_) | Connection::Reconnecting(_) => {
                    "The daemon is offline, so fleet defaults can't be saved."
                }
                _ => "Waiting for the daemon's config.",
            });
        let lines: Vec<&'static str> = unavailable.into_iter().chain(notes).collect();
        div()
            .flex_shrink_0()
            .max_w(px(680.))
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(12.))
            .border_t_1()
            .border_color(tone(0.06))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(lines.is_empty(), |d| {
                        d.child(mono(11., W5).child("No unsaved changes"))
                    })
                    .children(lines.into_iter().map(note)),
            )
            .when(dirty, |d| {
                d.child(
                    button("settings-revert", "Revert", false, true).on_click(cx.listener(
                        |desk, _: &ClickEvent, window, cx| {
                            desk.revert_settings(window, cx);
                        },
                    )),
                )
            })
            .child(
                button(
                    "settings-save",
                    if state.saving { "Saving" } else { "Save" },
                    true,
                    dirty && !state.saving,
                )
                .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                    desk.save_settings(cx);
                })),
            )
    }

    fn general_section(
        &self,
        state: &SettingsState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let editable = state.draft.is_some();
        let draft = state.draft.clone().unwrap_or_else(|| {
            MuxSettings::from_config(&serde_json::Value::Object(Default::default()))
        });
        let driver_segments = |drivers: &[AgentDriverKind], current: AgentDriverKind| {
            drivers
                .iter()
                .map(|d| {
                    Segment::new(d.label(), *d == current)
                        .enabled(editable && self.driver_available(*d))
                })
                .collect::<Vec<_>>()
        };

        let mut tabs = group("New tabs").child(
            row("Default driver", Some("Preselected in New tab."))
                .child(segmented(
                    "set-default-driver",
                    driver_segments(&AgentDriverKind::ALL, draft.default_driver),
                    |desk, i, _, _| {
                        desk.edit_draft(|d| d.default_driver = AgentDriverKind::ALL[i]);
                    },
                    cx,
                ))
                .when_some(
                    state.error(SettingsField::DefaultDriver).map(str::to_owned),
                    |d, e| d.child(error_line(e)),
                ),
        );
        let approval_editable = state.approval_error.is_none();
        tabs = tabs.child(
            row(
                "Approval mode",
                Some("What hrn sessions may run without asking ([tools] approval_mode)."),
            )
            .child(segmented(
                "set-approval",
                APPROVAL_MODES
                    .iter()
                    .map(|(mode, label)| {
                        Segment::new(*label, state.approval.unwrap_or("yolo") == *mode)
                            .enabled(approval_editable)
                    })
                    .collect(),
                |desk, i, _, _| {
                    if let Some(s) = desk.settings.as_mut() {
                        s.approval = approval_mode(APPROVAL_MODES[i].0);
                    }
                },
                cx,
            ))
            .when_some(state.approval_error.clone(), |d, e| d.child(error_line(e))),
        );
        let mut models = row(
            "Model per driver",
            Some("Filled into New tab when you pick the driver."),
        );
        for pair in state.models.chunks(2) {
            let cells = pair.iter().map(|(driver, input)| {
                let focused = input.focus_handle(cx).is_focused(window);
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .w(px(52.))
                                    .flex_shrink_0()
                                    .text_size(crate::theme::spx(12.5))
                                    .text_color(ink(W3))
                                    .child(driver.label()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(field_box(focused).child(input.clone())),
                            ),
                    )
                    .when_some(
                        state
                            .error(SettingsField::DriverModel(*driver))
                            .map(str::to_owned),
                        |d, e| d.child(error_line(e)),
                    )
            });
            models = models.child(div().flex().gap(px(16.)).children(cells));
        }
        tabs = tabs.child(models);
        let auto_approve = self.prefs.auto_approve;
        tabs = tabs.child(switch(
            "set-auto-approve",
            "Auto-approve tools (YOLO) by default for new tabs",
            auto_approve,
            move |desk, _, cx| {
                desk.prefs.auto_approve = !auto_approve;
                desk.save_prefs(cx);
                cx.notify();
            },
            cx,
        ));

        let mut orchestrators = group("Orchestrators").child(
            div()
                .text_size(crate::theme::spx(11.5))
                .text_color(ink(W4))
                .child("Driver and model for the Director and for each workspace's Sub-director."),
        );
        for (label, role, input, (driver_field, model_field), director) in [
            (
                "Director",
                &draft.director,
                &state.director_model,
                (SettingsField::DirectorDriver, SettingsField::DirectorModel),
                true,
            ),
            (
                "Sub-director",
                &draft.subdirector,
                &state.subdirector_model,
                (
                    SettingsField::SubdirectorDriver,
                    SettingsField::SubdirectorModel,
                ),
                false,
            ),
        ] {
            let focused = input.focus_handle(cx).is_focused(window);
            let errors: Vec<String> = [state.error(driver_field), state.error(model_field)]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect();
            orchestrators = orchestrators.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.))
                            .child(
                                div()
                                    .w(px(92.))
                                    .flex_shrink_0()
                                    .text_size(crate::theme::spx(13.))
                                    .text_color(ink(W2))
                                    .child(label),
                            )
                            .child(div().flex_1().min_w(px(0.)).child(segmented(
                                if director {
                                    "set-director"
                                } else {
                                    "set-subdirector"
                                },
                                driver_segments(&ROLE_DRIVERS, role.driver),
                                move |desk, i, _, _| {
                                    desk.edit_draft(|d| {
                                        let role = if director {
                                            &mut d.director
                                        } else {
                                            &mut d.subdirector
                                        };
                                        role.driver = ROLE_DRIVERS[i];
                                    });
                                },
                                cx,
                            )))
                            .child(
                                div()
                                    .w(px(190.))
                                    .flex_shrink_0()
                                    .child(field_box(focused).child(input.clone())),
                            ),
                    )
                    .children(errors.into_iter().map(|e| error_line(e).ml(px(104.)))),
            );
        }

        let notify = draft.notify;
        let notifications = group("Notifications")
            .child(switch(
                "set-notify",
                "Wake a Director when the tabs it delegated to finish",
                notify,
                move |desk, _, _| desk.edit_draft(|d| d.notify = !notify),
                cx,
            ))
            .child(
                row(
                    "Sound",
                    Some("Terminal bell for finished turns and prompts."),
                )
                .child(segmented(
                    "set-sound",
                    NotifySound::ALL
                        .iter()
                        .map(|s| {
                            Segment::new(s.label(), *s == draft.notify_sound).enabled(editable)
                        })
                        .collect(),
                    |desk, i, _, _| desk.edit_draft(|d| d.notify_sound = NotifySound::ALL[i]),
                    cx,
                )),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(28.))
            .child(tabs)
            .child(orchestrators)
            .child(notifications)
    }

    fn edit_draft(&mut self, f: impl FnOnce(&mut MuxSettings)) {
        if let Some(state) = self.settings.as_mut()
            && let Some(draft) = state.draft.as_mut()
        {
            f(draft);
            state.errors.clear();
        }
    }

    fn appearance_section(&self, cx: &mut Context<Self>) -> Div {
        let span = |v: f32, (lo, hi): (f32, f32)| ((v - lo) / (hi - lo)).clamp(0., 1.);
        let from = |f: f32, (lo, hi): (f32, f32)| lo + f * (hi - lo);
        let defaults = DeskPrefs::default();
        let changed = self.prefs.tint != defaults.tint
            || self.prefs.gradient != defaults.gradient
            || self.prefs.palette != defaults.palette
            || self.prefs.glass != defaults.glass
            || (self.prefs.ui_scale - defaults.ui_scale).abs() > 1e-3;
        let full_reasoning = self.prefs.full_reasoning;
        let transcript = group("Transcript")
            .child(switch(
                "set-full-reasoning",
                "Show full reasoning by default",
                full_reasoning,
                move |desk, _, cx| {
                    desk.prefs.full_reasoning = !full_reasoning;
                    desk.fold = None;
                    desk.reset_folds();
                    desk.save_prefs(cx);
                },
                cx,
            ))
            .child(
                row(
                    "Tool calls",
                    Some("How finished calls first appear. Running and failed calls stay open; Ctrl+E opens or closes everything."),
                )
                .child(segmented(
                    "set-tool-cards",
                    ToolCards::ALL
                        .iter()
                        .map(|m| Segment::new(m.label(), *m == self.prefs.tool_cards))
                        .collect(),
                    |desk, i, _, cx| {
                        desk.prefs.tool_cards = ToolCards::ALL[i];
                        desk.fold = None;
                        desk.reset_folds();
                        desk.save_prefs(cx);
                    },
                    cx,
                )),
            );
        #[cfg(windows)]
        let (theme_note, tint_note) = (
            "System follows the Windows app theme.",
            "How much of the desktop shows through when Windows blurs behind the window.",
        );
        #[cfg(not(windows))]
        let (theme_note, tint_note) = (
            "System follows the desktop color scheme.",
            "How much of the desktop shows through when the compositor blurs behind the window.",
        );
        let glass_enabled = self.prefs.glass;
        let window = group("Window")
            .child(row("Theme", Some(theme_note)).child(segmented(
                "set-theme",
                ThemeChoice::ALL
                    .iter()
                    .map(|m| Segment::new(m.label(), *m == self.prefs.theme))
                    .collect(),
                |desk, i, window, cx| {
                    desk.prefs.theme = ThemeChoice::ALL[i];
                    desk.save_prefs(cx);
                    window.refresh();
                },
                cx,
            )))
            .child(
                row(
                    "Palette",
                    Some("Slate adds distinct graphite panels, readable borders, and calm status accents."),
                )
                .child(segmented(
                    "set-palette",
                    SurfacePalette::ALL
                        .iter()
                        .map(|p| Segment::new(p.label(), *p == self.prefs.palette))
                        .collect(),
                    |desk, i, window, cx| {
                        let next = SurfacePalette::ALL[i];
                        desk.prefs.palette = next;
                        crate::theme::set_palette(next);
                        desk.save_prefs(cx);
                        window.refresh();
                    },
                    cx,
                )),
            )
            .child(
                row(
                    "Backdrop",
                    Some("Opaque is default on Windows for crisp 60+ FPS; Glass enables blur."),
                )
                .child(segmented(
                    "set-glass",
                    vec![
                        Segment::new("Opaque", !glass_enabled),
                        Segment::new("Glass", glass_enabled),
                    ],
                    |desk, i, window, cx| {
                        desk.set_glass(i == 1, window, cx);
                    },
                    cx,
                )),
            )
            .child(
                row("Glass tint", Some(tint_note)).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(14.))
                        .child(div().flex_1().child(slider(
                            "set-tint",
                            span(self.prefs.tint, TINT_RANGE),
                            move |desk, f, _| desk.prefs.tint = from(f, TINT_RANGE),
                            |desk, cx| desk.save_prefs(cx),
                            cx,
                        )))
                        .child(value_label(format!("{:.0}%", self.prefs.tint * 100.))),
                ),
            )
            .child(
                row(
                    "Gradient",
                    Some("The ambient glow. Over remote desktop the window is opaque and this carries the look."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(14.))
                        .child(div().flex_1().child(slider(
                            "set-gradient",
                            span(self.prefs.gradient, GRADIENT_RANGE),
                            move |desk, f, _| desk.prefs.gradient = from(f, GRADIENT_RANGE),
                            |desk, cx| desk.save_prefs(cx),
                            cx,
                        )))
                        .child(value_label(format!("{:.0}%", self.prefs.gradient * 100.))),
                ),
            )
            .child(
                row(
                    "UI Scale",
                    Some("Scale fonts and labels across the window (Ctrl+= / Ctrl+- / Ctrl+0)."),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(segmented(
                            "set-ui-scale-preset",
                            UI_SCALE_PRESETS
                                .iter()
                                .map(|(s, label)| {
                                    Segment::new(
                                        format!("{label} {:.0}%", s * 100.),
                                        (self.prefs.ui_scale - *s).abs() < 0.005,
                                    )
                                })
                                .collect(),
                            |desk, i, window, cx| {
                                desk.set_ui_scale(UI_SCALE_PRESETS[i].0, false, window, cx);
                            },
                            cx,
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(14.))
                                .child(div().flex_1().child(slider(
                                    "set-ui-scale",
                                    span(self.prefs.ui_scale, UI_SCALE_RANGE),
                                    move |desk, f, _| {
                                        let next = snap_ui_scale(from(f, UI_SCALE_RANGE));
                                        desk.prefs.ui_scale = next;
                                        crate::theme::set_ui_scale(next);
                                    },
                                    |desk, cx| desk.save_prefs(cx),
                                    cx,
                                )))
                                .child(value_label(format!("{:.0}%", self.prefs.ui_scale * 100.))),
                        ),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(note("Changes show right away and are kept in hrn-desk's own prefs."))
                    .child(div().flex_1())
                    .when(changed, |d| {
                        d.child(button("appearance-reset", "Reset", false, true).on_click(
                            cx.listener(|desk, _: &ClickEvent, window, cx| {
                                desk.prefs.tint = DeskPrefs::default().tint;
                                desk.prefs.gradient = DeskPrefs::default().gradient;
                                desk.prefs.palette = DeskPrefs::default().palette;
                                crate::theme::set_palette(desk.prefs.palette);
                                desk.set_glass(DeskPrefs::default().glass, window, cx);
                                desk.set_ui_scale(DeskPrefs::default().ui_scale, false, window, cx);
                            }),
                        ))
                    }),
            );
        div()
            .flex()
            .flex_col()
            .gap(px(28.))
            .child(window)
            .child(transcript)
    }

    /// The Start button, its progress and error, or the install lines when there is no `hrn`.
    /// `None` while connected, and for a desk that may not start a daemon.
    pub(crate) fn daemon_start_panel(&self, place: &str, cx: &mut Context<Self>) -> Option<Div> {
        self.start_env.as_ref()?;
        let down = matches!(
            self.store.connection,
            Connection::Offline(_) | Connection::Reconnecting(_)
        );
        if !down && self.daemon_start == DaemonStart::Idle
            || matches!(self.store.connection, Connection::Live { .. })
        {
            return None;
        }
        let start = |label: &'static str, primary: bool, cx: &mut Context<Self>| {
            button(
                ElementId::Name(format!("{place}-start-daemon").into()),
                label,
                primary,
                true,
            )
            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.start_daemon(cx)))
        };
        let panel = div().flex().flex_col().gap(px(10.));
        Some(match &self.daemon_start {
            DaemonStart::Busy(step) => panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().size(px(7.)).rounded_full().bg(tone(0.6)))
                    .child(mono(12., W2).child(format!("Starting hrn daemon: {step}"))),
            ),
            DaemonStart::Failed(StartError::NoBinary) => {
                let line = |os: &'static str, cmd: &'static str, cx: &mut Context<Self>| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(crate::theme::spx(11.5))
                                .text_color(ink(W4))
                                .child(os),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    mono(11.5, W2)
                                        .flex_1()
                                        .min_w(px(0.))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(7.))
                                        .bg(tone(0.05))
                                        .child(cmd),
                                )
                                .child(
                                    button(
                                        ElementId::Name(format!("{place}-copy-{os}").into()),
                                        "Copy",
                                        false,
                                        true,
                                    )
                                    .on_click(cx.listener(
                                        move |desk, _: &ClickEvent, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                cmd.to_owned(),
                                            ));
                                            desk.show_toast("Copied".into(), cx);
                                        },
                                    )),
                                ),
                        )
                };
                panel
                    .child(
                        div()
                            .text_size(crate::theme::spx(12.5))
                            .text_color(ink(W2))
                            .child(
                                "hrn is not installed. Run one of these, then start the daemon:",
                            ),
                    )
                    .child(line("Windows", INSTALL_WINDOWS, cx))
                    .child(line("Linux / macOS", INSTALL_UNIX, cx))
                    .child(div().flex().child(start("Start hrn daemon", true, cx)))
            }
            DaemonStart::Failed(err) => {
                let err_text = err.to_string();
                let copy_text = err_text.clone();
                panel
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(start("Start hrn daemon", true, cx))
                            .child(
                                button(
                                    ElementId::Name(format!("{place}-copy-daemon-error").into()),
                                    "Copy error",
                                    false,
                                    true,
                                )
                                .on_click(cx.listener(
                                    move |desk, _: &ClickEvent, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_text.clone(),
                                        ));
                                        desk.show_toast("Copied error".into(), cx);
                                    },
                                )),
                            ),
                    )
                    .child(error_line(err_text))
            }
            DaemonStart::Idle => {
                panel.child(div().flex().child(start("Start hrn daemon", true, cx)))
            }
        })
    }

    fn connection_section(&self, cx: &mut Context<Self>) -> Div {
        let (status, addr, version, protocol) = match &self.store.connection {
            Connection::Live {
                addr,
                protocol_version,
                version,
            } => (
                "Connected",
                addr.clone(),
                version.clone(),
                protocol_version.to_string(),
            ),
            Connection::Connecting => ("Connecting", String::new(), String::new(), String::new()),
            Connection::Reconnecting(err) => (
                "Reconnecting",
                err.lines().next().unwrap_or_default().to_owned(),
                String::new(),
                String::new(),
            ),
            Connection::Offline(err) => (
                "Offline",
                err.lines().next().unwrap_or_default().to_owned(),
                String::new(),
                String::new(),
            ),
            Connection::Demo => (
                "Demo data",
                "--mock: nothing leaves this window".to_owned(),
                String::new(),
                String::new(),
            ),
        };
        let access = match &self.backend {
            Backend::Live(c) if c.is_read_only() => "Read-only",
            Backend::Live(_) => "Read and write",
            Backend::Mock => "Local only",
        };
        let caps: Vec<String> = self.store.caps.iter().map(str::to_owned).collect();
        let hrn = self.hrn_binary.clone().unwrap_or_default();
        let probing = self.hrn_binary.is_some() && hrn.path.is_none() && hrn.version.is_none();
        let config_path = self
            .settings_env
            .hrn_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let prefs_path = self
            .prefs_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let autostart = self.prefs.autostart;
        let local = self.start_env.is_some().then(|| {
            group("Local daemon")
                .child(
                    row(
                        "Auto-start",
                        Some("Starts hrn daemon in the background when the desk opens and none is running. Closing the desk leaves it running."),
                    )
                    .child(switch(
                        "set-autostart",
                        "Auto-start local daemon",
                        autostart,
                        move |desk, _, cx| {
                            desk.prefs.autostart = !autostart;
                            desk.save_prefs(cx);
                        },
                        cx,
                    )),
                )
                .children(self.daemon_start_panel("settings", cx))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(28.))
            .child(
                group("Daemon")
                    .child(info("Status", status))
                    .child(info("Address", addr))
                    .child(info("Version", version))
                    .child(info("Protocol", protocol))
                    .child(info("Access", access))
                    .child(
                        row("Capabilities", None).child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(6.))
                                .when(caps.is_empty(), |d| {
                                    d.child(mono(11., W4).child("none advertised"))
                                })
                                .children(caps.into_iter().map(|c| chip(W3).child(c))),
                        ),
                    ),
            )
            .children(local)
            .child(
                group("Files")
                    .child(info(
                        "hrn binary",
                        hrn.path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| {
                                if probing { "looking" } else { "not on PATH" }.to_owned()
                            }),
                    ))
                    .child(info("hrn version", hrn.version.unwrap_or_default()))
                    .child(info("hrn config", config_path))
                    .child(info("hrn-desk prefs", prefs_path)),
            )
    }
}

fn section_block(section: Section, body: Div) -> Div {
    div()
        .max_w(px(680.))
        .pb(px(36.))
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(
            div()
                .text_size(crate::theme::spx(14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink(W1))
                .child(section.label()),
        )
        .child(body)
}

pub(crate) fn group(title: &str) -> Div {
    div().flex().flex_col().gap(px(14.)).child(
        div()
            .text_size(crate::theme::spx(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(ink(W5))
            .child(title.to_uppercase()),
    )
}

pub(crate) fn row(label: &str, hint: Option<&str>) -> Div {
    div().flex().flex_col().gap(px(6.)).child(
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .text_size(crate::theme::spx(13.))
                    .text_color(ink(W2))
                    .child(label.to_owned()),
            )
            .when_some(hint, |d, h| {
                d.child(
                    div()
                        .text_size(crate::theme::spx(11.5))
                        .text_color(ink(W4))
                        .child(h.to_owned()),
                )
            }),
    )
}

pub(crate) fn info(label: &str, value: impl Into<SharedString>) -> Div {
    let value = value.into();
    div()
        .flex()
        .items_start()
        .gap(px(16.))
        .min_h(px(22.))
        .child(
            div()
                .w(px(128.))
                .flex_shrink_0()
                .text_size(crate::theme::spx(12.5))
                .text_color(ink(W4))
                .child(label.to_owned()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .font_family(mono_family())
                .text_size(crate::theme::spx(12.))
                .text_color(ink(if value.is_empty() { W5 } else { W2 }))
                .child(if value.is_empty() {
                    "\u{2014}".into()
                } else {
                    value
                }),
        )
}

fn value_label(text: String) -> Div {
    mono(11.5, W3).w(px(40.)).flex().justify_end().child(text)
}

pub(crate) fn note(text: &'static str) -> Div {
    div()
        .text_size(crate::theme::spx(12.))
        .text_color(ink(W3))
        .child(text)
}

pub(crate) fn error_line(text: String) -> Div {
    div()
        .text_size(crate::theme::spx(12.))
        .text_color(fail(0.95))
        .child(text)
}

pub(crate) fn button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    primary: bool,
    enabled: bool,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded(px(8.))
        .text_size(crate::theme::spx(12.5))
        .font_weight(FontWeight::MEDIUM)
        .when(primary && enabled, |d| {
            d.bg(ink(W1))
                .text_color(on_accent())
                .cursor_pointer()
                .hover(|d| d.bg(ink(1.)))
        })
        .when(primary && !enabled, |d| {
            d.bg(tone(0.08)).text_color(ink(W4))
        })
        .when(!primary, |d| {
            d.text_color(ink(W2))
                .cursor_pointer()
                .hover(|d| d.bg(tone(0.06)))
        })
        .child(label)
}

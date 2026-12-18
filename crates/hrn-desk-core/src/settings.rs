//! What the Settings screen edits: the daemon's `[mux]` section (sent back through
//! `PUT /v1/mux/config`), `[tools] approval_mode` in the hrn config file, and hrn-desk's own
//! prefs file. Files are edited with `toml_edit` and replaced atomically, keeping a `.bak`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table};

use crate::protocol::AgentDriverKind;

/// `hrn_kernel::PermissionMode` spellings, in the order the CLI cycles them.
pub const APPROVAL_MODES: [(&str, &str); 5] = [
    ("plan", "Plan"),
    ("default", "Ask"),
    ("always-ask-cached", "Ask, remember"),
    ("auto-edit", "Auto edit"),
    ("yolo", "Yolo"),
];

/// Canonical spelling of an approval mode, accepting the aliases the CLI accepts.
pub fn approval_mode(raw: &str) -> Option<&'static str> {
    Some(match raw.trim().to_ascii_lowercase().as_str() {
        "plan" => "plan",
        "default" | "always-ask" | "always_ask" => "default",
        "always-ask-cached" | "always_ask_cached" | "ask-cached" | "ask_cached" => {
            "always-ask-cached"
        }
        "write" | "auto-edit" | "auto_edit" | "accept-edits" => "auto-edit",
        "yolo" | "auto" => "yolo",
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotifySound {
    #[default]
    Off,
    Background,
    All,
}

impl NotifySound {
    pub const ALL: [Self; 3] = [Self::Off, Self::Background, Self::All];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Background => "background",
            Self::All => "all",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Background => "In background",
            Self::All => "Always",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "background" | "bg" => Self::Background,
            "all" | "always" | "true" => Self::All,
            _ => Self::Off,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Role {
    pub driver: AgentDriverKind,
    pub model: String,
}

/// The `[mux]` keys the desk edits. Everything else in the daemon's answer rides along
/// untouched, because `PUT /v1/mux/config` replaces the whole section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MuxSettings {
    pub default_driver: AgentDriverKind,
    pub director: Role,
    pub subdirector: Role,
    pub notify: bool,
    pub notify_sound: NotifySound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingsField {
    DefaultDriver,
    DirectorDriver,
    DirectorModel,
    SubdirectorDriver,
    SubdirectorModel,
    DriverModel(AgentDriverKind),
    ApprovalMode,
}

fn driver_of(raw: &Value) -> Option<AgentDriverKind> {
    serde_json::from_value(raw.clone())
        .ok()
        .filter(|d| *d != AgentDriverKind::Unknown)
}

impl MuxSettings {
    /// Reads a `GET /v1/mux/config` answer; missing keys take the daemon's own defaults.
    pub fn from_config(raw: &Value) -> Self {
        let role = |key: &str| Role {
            driver: raw
                .pointer(&format!("/{key}/driver"))
                .and_then(driver_of)
                .unwrap_or(AgentDriverKind::Hrn),
            model: raw
                .pointer(&format!("/{key}/model"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        };
        Self {
            default_driver: raw
                .get("default_session_driver")
                .and_then(driver_of)
                .unwrap_or(AgentDriverKind::Hrn),
            director: role("director"),
            subdirector: role("subdirector"),
            notify: raw
                .get("orchestrator_notify")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            notify_sound: raw
                .get("notify_sound")
                .and_then(Value::as_str)
                .map_or(NotifySound::Off, NotifySound::parse),
        }
    }

    /// `raw` with these values written over it, ready for `PUT /v1/mux/config`.
    pub fn apply(&self, raw: &Value) -> Value {
        let mut out = match raw {
            Value::Object(_) => raw.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        let map = out.as_object_mut().expect("object");
        // The daemon fills this one itself on every answer.
        map.remove("detected_drivers");
        map.insert(
            "default_session_driver".into(),
            driver_value(self.default_driver),
        );
        map.insert("orchestrator_notify".into(), Value::Bool(self.notify));
        map.insert(
            "notify_sound".into(),
            Value::String(self.notify_sound.as_str().into()),
        );
        for (key, role) in [
            ("director", &self.director),
            ("subdirector", &self.subdirector),
        ] {
            let slot = map
                .entry(key)
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if !slot.is_object() {
                *slot = Value::Object(serde_json::Map::new());
            }
            let obj = slot.as_object_mut().expect("object");
            obj.insert("driver".into(), driver_value(role.driver));
            match role.model.trim() {
                "" => obj.remove("model"),
                model => obj.insert("model".into(), Value::String(model.into())),
            };
        }
        out
    }

    pub fn validate(&self) -> Vec<(SettingsField, String)> {
        let mut errors = Vec::new();
        if self.default_driver == AgentDriverKind::Unknown {
            errors.push((SettingsField::DefaultDriver, "Pick a driver.".into()));
        }
        for (role, driver_field, model_field, name) in [
            (
                &self.director,
                SettingsField::DirectorDriver,
                SettingsField::DirectorModel,
                "Director",
            ),
            (
                &self.subdirector,
                SettingsField::SubdirectorDriver,
                SettingsField::SubdirectorModel,
                "Sub-director",
            ),
        ] {
            if matches!(
                role.driver,
                AgentDriverKind::Shell | AgentDriverKind::Unknown
            ) {
                errors.push((driver_field, format!("A {name} needs an agent driver.")));
            }
            if let Err(err) = check_model(&role.model) {
                errors.push((model_field, err));
            }
        }
        errors
    }
}

fn driver_value(driver: AgentDriverKind) -> Value {
    serde_json::to_value(driver).unwrap_or(Value::Null)
}

/// A model alias or id: one token, printable, of sane length. Empty means the driver default.
pub fn check_model(raw: &str) -> Result<(), String> {
    let model = raw.trim();
    if model.chars().count() > 120 {
        return Err("Model names are at most 120 characters.".into());
    }
    if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("A model name has no spaces.".into());
    }
    if model.starts_with('-') {
        return Err(
            "Flags like --dangerously-skip-permissions aren't models; use the Auto-approve toggle."
                .into(),
        );
    }
    Ok(())
}

// ---- files ----

/// Where the files live. Tests and `--mock` point every path into a scratch directory.
#[derive(Clone, Debug, Default)]
pub struct SettingsEnv {
    /// `HRN_CONFIG`.
    pub hrn_config: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub profile: Option<String>,
    /// `%APPDATA%` on Windows, `$XDG_CONFIG_HOME` or `$HOME/.config` on Unix.
    pub app_data: Option<PathBuf>,
    /// `HRN_DESK_PREFS`.
    pub prefs: Option<PathBuf>,
}

impl SettingsEnv {
    pub fn from_process() -> Self {
        Self::from_lookup(|key| std::env::var_os(key).filter(|v| !v.is_empty()))
    }

    fn from_lookup(mut var: impl FnMut(&str) -> Option<std::ffi::OsString>) -> Self {
        let home = var("USERPROFILE")
            .or_else(|| var("HOME"))
            .map(PathBuf::from);
        let app_data = var("APPDATA")
            .or_else(|| var("XDG_CONFIG_HOME"))
            .map(PathBuf::from);
        #[cfg(not(windows))]
        let app_data = app_data.or_else(|| home.as_ref().map(|h| h.join(".config")));
        Self {
            hrn_config: var("HRN_CONFIG").map(PathBuf::from),
            home,
            profile: var("HRN_PROFILE")
                .and_then(|p| p.into_string().ok())
                .filter(|p| !p.eq_ignore_ascii_case("default")),
            app_data,
            prefs: var("HRN_DESK_PREFS").map(PathBuf::from),
        }
    }

    /// Everything under `dir`: nothing outside it is read or written.
    pub fn sandbox(dir: &Path) -> Self {
        Self {
            hrn_config: Some(dir.join("config.toml")),
            home: None,
            profile: None,
            app_data: None,
            prefs: Some(dir.join("prefs.toml")),
        }
    }

    /// The file `hrn` reads: `HRN_CONFIG`, else `~/.harness[/profiles/<p>]/config.toml`.
    pub fn hrn_config_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.hrn_config {
            return Some(path.clone());
        }
        let base = self.home.as_ref()?.join(".harness");
        Some(match &self.profile {
            Some(p) => base.join("profiles").join(p).join("config.toml"),
            None => base.join("config.toml"),
        })
    }

    pub fn prefs_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.prefs {
            return Some(path.clone());
        }
        Some(self.app_data.as_ref()?.join("hrn-desk").join("prefs.toml"))
    }
}

fn read_doc(path: &Path) -> Result<DocumentMut, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse::<DocumentMut>()
            .map_err(|e| format!("{} is not valid TOML: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Reads `path`, lets `edit` change it and replaces the file through a temp file and a rename.
/// The previous contents stay in `<file>.bak`. A file that does not parse is never touched.
pub fn edit_toml(path: &Path, edit: impl FnOnce(&mut DocumentMut)) -> Result<(), String> {
    let mut doc = read_doc(path)?;
    let before = doc.to_string();
    edit(&mut doc);
    let after = doc.to_string();
    if after == before && path.exists() {
        return Ok(());
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let name = path.file_name().map_or_else(
        || "config.toml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, after).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    if path.exists()
        && let Err(e) = std::fs::copy(path, dir.join(format!("{name}.bak")))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot back up {}: {e}", path.display()));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {e}", path.display())
    })
}

fn table<'a>(doc: &'a mut DocumentMut, key: &str) -> &'a mut Table {
    let item = doc.entry(key).or_insert_with(|| Item::Table(Table::new()));
    if !item.is_table() {
        *item = Item::Table(Table::new());
    }
    item.as_table_mut().expect("table")
}

/// Sets `key`, keeping the comments around an existing entry.
fn set(table: &mut Table, key: &str, new: impl Into<toml_edit::Value>) {
    let mut new = new.into();
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            *new.decor_mut() = old.decor().clone();
            *old = new;
        }
        None => {
            table.insert(key, Item::Value(new));
        }
    }
}

/// `[tools] approval_mode`, canonicalised; `None` when unset (hrn then uses `yolo`).
pub fn read_approval_mode(path: &Path) -> Result<Option<&'static str>, String> {
    let doc = read_doc(path)?;
    Ok(doc
        .get("tools")
        .and_then(|t| t.get("approval_mode"))
        .and_then(Item::as_str)
        .and_then(approval_mode))
}

pub fn write_approval_mode(path: &Path, mode: &str) -> Result<(), String> {
    let mode = approval_mode(mode).ok_or_else(|| format!("unknown approval mode `{mode}`"))?;
    edit_toml(path, |doc| {
        set(table(doc, "tools"), "approval_mode", mode);
    })
}

// ---- hrn-desk prefs ----

pub const TINT_RANGE: (f32, f32) = (0.55, 0.97);
pub const GRADIENT_RANGE: (f32, f32) = (0., 1.5);

/// How tool calls first appear in a transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolCards {
    /// Open cards with a short output preview.
    #[default]
    Expanded,
    /// One line per call; running and failed calls stay open.
    Compact,
    /// Runs of three or more calls fold into one group line.
    Collapsed,
}

impl ToolCards {
    pub const ALL: [Self; 3] = [Self::Expanded, Self::Compact, Self::Collapsed];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Compact => "compact",
            Self::Collapsed => "collapsed",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Expanded => "Expanded",
            Self::Compact => "Compact",
            Self::Collapsed => "Collapsed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|m| m.as_str().eq_ignore_ascii_case(raw.trim()))
    }
}

/// Palette the desk paints with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Dark,
    Light,
}

/// Appearance setting: a fixed palette or the OS color scheme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[cfg_attr(not(target_os = "linux"), default)]
    Dark,
    Light,
    #[cfg_attr(target_os = "linux", default)]
    System,
}

pub const UI_SCALE_RANGE: (f32, f32) = (0.85, 1.50);
pub const UI_SCALE_STEP: f32 = 0.05;
pub const UI_SCALE_PRESETS: [(f32, &str); 4] = [
    (0.90, "Compact"),
    (1.00, "Default"),
    (1.15, "Comfortable"),
    (1.30, "Large"),
];

/// Clamp `v` to [`UI_SCALE_RANGE`] and snap to the nearest [`UI_SCALE_STEP`] (5%).
pub fn snap_ui_scale(v: f32) -> f32 {
    if !v.is_finite() {
        return 1.0;
    }
    let clamped = v.clamp(UI_SCALE_RANGE.0, UI_SCALE_RANGE.1);
    let steps = (clamped / UI_SCALE_STEP).round();
    ((steps * UI_SCALE_STEP) * 100.0).round() / 100.0
}

impl ThemeChoice {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "System",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|m| m.as_str().eq_ignore_ascii_case(raw.trim()))
    }

    pub const fn resolve(self, system_dark: bool) -> Mode {
        match self {
            Self::Dark => Mode::Dark,
            Self::Light => Mode::Light,
            Self::System if system_dark => Mode::Dark,
            Self::System => Mode::Light,
        }
    }
}

/// Palette preset controlling panel separation, borders, and status accents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfacePalette {
    #[default]
    Monochrome,
    Slate,
}

impl SurfacePalette {
    pub const ALL: [Self; 2] = [Self::Monochrome, Self::Slate];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Monochrome => "monochrome",
            Self::Slate => "slate",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Monochrome => "Monochrome",
            Self::Slate => "Slate",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(raw.trim()))
    }
}

/// Default glass backdrop setting: off on Windows to avoid DWM Acrylic/Mica frame drops,
/// on elsewhere where compositor blur is cheap.
pub const fn default_glass() -> bool {
    !cfg!(target_os = "windows")
}

/// hrn-desk's own preferences.
#[derive(Clone, Debug, PartialEq)]
pub struct DeskPrefs {
    pub theme: ThemeChoice,
    /// Surface contrast / accent preset (`Monochrome` or `Slate`).
    pub palette: SurfacePalette,
    /// Enable translucent compositor glass backdrop (defaults to opaque on Windows for 60+ FPS).
    pub glass: bool,
    /// Window base alpha over a blurring backdrop.
    pub tint: f32,
    /// Strength of the ambient gradient, which carries the look when nothing blurs (RDP).
    pub gradient: f32,
    /// UI typography scale factor (`0.85..=1.50`, step `0.05`).
    pub ui_scale: f32,
    /// Default auto-approve (YOLO) flag pre-filled in New tab.
    pub auto_approve: bool,
    /// Model a New tab starts with, per driver; the desk fills it in, the daemon never sees it.
    pub models: BTreeMap<AgentDriverKind, String>,
    /// Reasoning blocks start open.
    pub full_reasoning: bool,
    pub tool_cards: ToolCards,
    /// Start `hrn daemon` at launch when none is running.
    pub autostart: bool,
    /// Look for a new hrn-desk release in the background, at most once a day.
    pub update_check: bool,
}

impl Default for DeskPrefs {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::default(),
            palette: SurfacePalette::default(),
            glass: default_glass(),
            tint: 0.82,
            gradient: 1.,
            ui_scale: 1.0,
            auto_approve: false,
            models: BTreeMap::new(),
            full_reasoning: true,
            tool_cards: ToolCards::Expanded,
            autostart: true,
            update_check: true,
        }
    }
}

fn clamp_to(v: f32, (lo, hi): (f32, f32)) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { lo }
}

impl DeskPrefs {
    pub fn load(path: &Path) -> Result<Self, String> {
        let doc = read_doc(path)?;
        let mut prefs = Self::default();
        let num = |table: &str, key: &str| {
            doc.get(table)
                .and_then(|t| t.get(key))
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .map(|v| v as f32)
        };
        if let Some(v) = doc
            .get("appearance")
            .and_then(|t| t.get("theme"))
            .and_then(Item::as_str)
            .and_then(ThemeChoice::parse)
        {
            prefs.theme = v;
        }
        if let Some(v) = doc
            .get("appearance")
            .and_then(|t| t.get("palette"))
            .and_then(Item::as_str)
            .and_then(SurfacePalette::parse)
        {
            prefs.palette = v;
        }
        if let Some(v) = doc
            .get("appearance")
            .and_then(|t| t.get("glass"))
            .and_then(Item::as_bool)
        {
            prefs.glass = v;
        }
        if let Some(v) = num("appearance", "tint") {
            prefs.tint = clamp_to(v, TINT_RANGE);
        }
        if let Some(v) = num("appearance", "gradient") {
            prefs.gradient = clamp_to(v, GRADIENT_RANGE);
        }
        if let Some(v) = num("appearance", "ui_scale") {
            prefs.ui_scale = snap_ui_scale(v);
        }
        if let Some(v) = doc
            .get("tabs")
            .and_then(|t| t.get("auto_approve"))
            .and_then(Item::as_bool)
        {
            prefs.auto_approve = v;
        }
        let transcript = doc.get("transcript");
        if let Some(v) = transcript
            .and_then(|t| t.get("full_reasoning"))
            .and_then(Item::as_bool)
        {
            prefs.full_reasoning = v;
        }
        if let Some(v) = transcript
            .and_then(|t| t.get("tool_calls"))
            .and_then(Item::as_str)
            .and_then(ToolCards::parse)
        {
            prefs.tool_cards = v;
        }
        if let Some(v) = doc
            .get("daemon")
            .and_then(|t| t.get("autostart"))
            .and_then(Item::as_bool)
        {
            prefs.autostart = v;
        }
        if let Some(v) = doc
            .get("update")
            .and_then(|t| t.get("auto_check"))
            .and_then(Item::as_bool)
        {
            prefs.update_check = v;
        }
        if let Some(models) = doc.get("models").and_then(Item::as_table_like) {
            for (key, item) in models.iter() {
                let driver = serde_json::from_value::<AgentDriverKind>(Value::String(key.into()));
                if let (Ok(driver), Some(model)) = (driver, item.as_str())
                    && driver != AgentDriverKind::Unknown
                    && !model.trim().is_empty()
                {
                    prefs.models.insert(driver, model.trim().to_owned());
                }
            }
        }
        Ok(prefs)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        edit_toml(path, |doc| {
            let round = |v: f32| (f64::from(v) * 100.).round() / 100.;
            let appearance = table(doc, "appearance");
            set(appearance, "theme", self.theme.as_str());
            set(appearance, "palette", self.palette.as_str());
            set(appearance, "glass", self.glass);
            set(appearance, "tint", round(self.tint));
            set(appearance, "gradient", round(self.gradient));
            set(appearance, "ui_scale", round(snap_ui_scale(self.ui_scale)));
            set(table(doc, "tabs"), "auto_approve", self.auto_approve);
            let transcript = table(doc, "transcript");
            set(transcript, "full_reasoning", self.full_reasoning);
            set(transcript, "tool_calls", self.tool_cards.as_str());
            set(table(doc, "daemon"), "autostart", self.autostart);
            set(table(doc, "update"), "auto_check", self.update_check);
            let models = table(doc, "models");
            for driver in AgentDriverKind::ALL {
                let key = driver_key(driver);
                match self.models.get(&driver).map(|m| m.trim()) {
                    Some(model) if !model.is_empty() => set(models, key, model),
                    _ => {
                        models.remove(key);
                    }
                }
            }
        })
    }

    pub fn model_for(&self, driver: AgentDriverKind) -> Option<&str> {
        self.models.get(&driver).map(String::as_str)
    }
}

fn driver_key(driver: AgentDriverKind) -> &'static str {
    match driver {
        AgentDriverKind::Claude => "claude",
        AgentDriverKind::Codex => "codex",
        AgentDriverKind::Agy => "agy",
        AgentDriverKind::Hrn => "hrn",
        AgentDriverKind::Shell => "shell",
        AgentDriverKind::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hrn-desk-settings-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn live_config() -> Value {
        json!({
            "configured": true,
            "startup": "monitor",
            "director": {"driver": "claude", "model": "opus", "auto_start": true},
            "subdirector": {"driver": "hrn", "auto_start": false},
            "default_session_driver": "claude",
            "persist_workspaces": true,
            "max_total_tabs": 24,
            "orchestrator_notify": true,
            "notify_sound": "background",
            "workspaces": [{"id": "ws_core", "cwd": "C:/work/kernel"}],
            "detected_drivers": [{"driver": "claude", "available": true, "detail": "PATH"}],
            "added_later": {"keep": 1}
        })
    }

    #[test]
    fn mux_patch_keeps_every_key_it_does_not_edit() {
        let raw = live_config();
        let mut s = MuxSettings::from_config(&raw);
        assert_eq!(s.director.model, "opus");
        assert_eq!(s.notify_sound, NotifySound::Background);
        s.default_driver = AgentDriverKind::Codex;
        s.director.model = String::new();
        s.subdirector.model = " sonnet ".into();
        s.notify = false;
        let out = s.apply(&raw);
        assert_eq!(out["default_session_driver"], "codex");
        assert_eq!(out["orchestrator_notify"], false);
        assert!(out["director"].get("model").is_none());
        assert_eq!(out["director"]["auto_start"], true);
        assert_eq!(out["subdirector"]["model"], "sonnet");
        assert_eq!(out["workspaces"], raw["workspaces"]);
        assert_eq!(out["added_later"], json!({"keep": 1}));
        assert_eq!(out["max_total_tabs"], 24);
        assert!(out.get("detected_drivers").is_none());
        s.subdirector.model = "sonnet".into();
        assert_eq!(MuxSettings::from_config(&out), s);
    }

    #[test]
    fn mux_defaults_match_the_daemon() {
        let s = MuxSettings::from_config(&json!({}));
        assert_eq!(s.default_driver, AgentDriverKind::Hrn);
        assert_eq!(s.director.driver, AgentDriverKind::Hrn);
        assert!(s.notify);
        assert_eq!(s.notify_sound, NotifySound::Off);
        assert!(s.validate().is_empty());
    }

    #[test]
    fn validation_names_the_field() {
        let mut s = MuxSettings::from_config(&live_config());
        s.director.driver = AgentDriverKind::Shell;
        s.subdirector.model = "claude opus".into();
        let fields: Vec<SettingsField> = s.validate().into_iter().map(|(f, _)| f).collect();
        assert_eq!(
            fields,
            [
                SettingsField::DirectorDriver,
                SettingsField::SubdirectorModel
            ]
        );
        assert!(check_model(&"x".repeat(121)).is_err());
        assert!(check_model("").is_ok());
        assert!(check_model("claude-opus-5-5").is_ok());
    }

    #[test]
    fn approval_mode_write_keeps_comments_and_unknown_keys() {
        let dir = Scratch::new("tools");
        let path = dir.0.join("config.toml");
        let seed = "# top comment\n[llm]\ndefault = \"fast\" # inline\n\n[tools]\n# why ask\napproval_mode = \"always-ask\"\nfuture_key = [1, 2]\n\n[mux]\nconfigured = true\n";
        std::fs::write(&path, seed).unwrap();
        assert_eq!(read_approval_mode(&path).unwrap(), Some("default"));
        write_approval_mode(&path, "auto_edit").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, seed.replace("\"always-ask\"", "\"auto-edit\""));
        assert_eq!(
            std::fs::read_to_string(dir.0.join("config.toml.bak")).unwrap(),
            seed
        );
        assert_eq!(read_approval_mode(&path).unwrap(), Some("auto-edit"));
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn a_broken_file_is_never_rewritten() {
        let dir = Scratch::new("broken");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "[tools\napproval_mode = 1").unwrap();
        assert!(write_approval_mode(&path, "yolo").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[tools\napproval_mode = 1"
        );
        assert!(write_approval_mode(&dir.0.join("new.toml"), "nonsense").is_err());
    }

    #[test]
    fn missing_file_is_created_with_the_one_key() {
        let dir = Scratch::new("fresh");
        let path = dir.0.join("sub").join("config.toml");
        assert_eq!(read_approval_mode(&path).unwrap(), None);
        write_approval_mode(&path, "plan").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[tools]\napproval_mode = \"plan\"\n"
        );
    }

    #[test]
    fn prefs_round_trip_and_clamp() {
        let dir = Scratch::new("prefs");
        let path = dir.0.join("prefs.toml");
        assert_eq!(DeskPrefs::load(&path).unwrap(), DeskPrefs::default());
        std::fs::write(
            &path,
            "# mine\n[appearance]\ntint = 2.0\ngradient = 0\nfont = \"x\"\n\n[models]\nclaude = \"opus\"\nbogus = \"y\"\n",
        )
        .unwrap();
        let mut prefs = DeskPrefs::load(&path).unwrap();
        assert_eq!(prefs.tint, TINT_RANGE.1);
        assert_eq!(prefs.gradient, 0.);
        assert_eq!(prefs.model_for(AgentDriverKind::Claude), Some("opus"));
        prefs.tint = 0.7;
        prefs.models.remove(&AgentDriverKind::Claude);
        prefs
            .models
            .insert(AgentDriverKind::Codex, "gpt-5.5".into());
        prefs.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        assert!(
            text.contains("font = \"x\"") && text.contains("bogus = \"y\""),
            "{text}"
        );
        assert!(!text.contains("claude"), "{text}");
        let back = DeskPrefs::load(&path).unwrap();
        assert_eq!(back.tint, 0.7);
        assert_eq!(back.model_for(AgentDriverKind::Codex), Some("gpt-5.5"));
    }

    #[test]
    fn transcript_prefs_default_open_and_persist() {
        let dir = Scratch::new("transcript");
        let path = dir.0.join("prefs.toml");
        let prefs = DeskPrefs::load(&path).unwrap();
        assert!(prefs.full_reasoning);
        assert_eq!(prefs.tool_cards, ToolCards::Expanded);

        std::fs::write(&path, "[transcript]\ntool_calls = \"bogus\"\n").unwrap();
        assert_eq!(
            DeskPrefs::load(&path).unwrap().tool_cards,
            ToolCards::Expanded
        );

        let prefs = DeskPrefs {
            full_reasoning: false,
            tool_cards: ToolCards::Compact,
            ..DeskPrefs::default()
        };
        prefs.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("full_reasoning = false"), "{text}");
        assert!(text.contains("tool_calls = \"compact\""), "{text}");
        assert_eq!(DeskPrefs::load(&path).unwrap(), prefs);
        assert_eq!(ToolCards::parse(" Collapsed "), Some(ToolCards::Collapsed));
    }

    #[test]
    fn theme_defaults_persist_and_ignore_unknown_values() {
        let dir = Scratch::new("theme");
        let path = dir.0.join("prefs.toml");
        #[cfg(target_os = "linux")]
        assert_eq!(ThemeChoice::default(), ThemeChoice::System);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(ThemeChoice::default(), ThemeChoice::Dark);
        assert_eq!(
            DeskPrefs::load(&path).unwrap().theme,
            ThemeChoice::default()
        );
        std::fs::write(&path, "[appearance]\ntheme = \"sepia\"\ntint = 0.7\n").unwrap();
        assert_eq!(
            DeskPrefs::load(&path).unwrap().theme,
            ThemeChoice::default()
        );
        for choice in ThemeChoice::ALL {
            let prefs = DeskPrefs {
                theme: choice,
                ..DeskPrefs::load(&path).unwrap()
            };
            prefs.save(&path).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.contains(&format!("theme = \"{}\"", choice.as_str())),
                "{text}"
            );
            let back = DeskPrefs::load(&path).unwrap();
            assert_eq!(back.theme, choice);
            assert_eq!(back.tint, 0.7);
        }
        assert_eq!(ThemeChoice::parse(" LIGHT "), Some(ThemeChoice::Light));
    }

    #[test]
    fn system_theme_follows_the_os_color_scheme() {
        assert_eq!(ThemeChoice::System.resolve(true), Mode::Dark);
        assert_eq!(ThemeChoice::System.resolve(false), Mode::Light);
        for system_dark in [true, false] {
            assert_eq!(ThemeChoice::Dark.resolve(system_dark), Mode::Dark);
            assert_eq!(ThemeChoice::Light.resolve(system_dark), Mode::Light);
        }
    }

    #[test]
    fn unix_prefs_path_uses_xdg_config_home_or_home_dot_config() {
        let xdg = SettingsEnv::from_lookup(|key| match key {
            "HOME" => Some("/home/alice".into()),
            "XDG_CONFIG_HOME" => Some("/home/alice/.xdg".into()),
            _ => None,
        });
        assert_eq!(
            xdg.prefs_path(),
            Some(PathBuf::from("/home/alice/.xdg/hrn-desk/prefs.toml"))
        );

        let fallback = SettingsEnv::from_lookup(|key| match key {
            "HOME" => Some("/home/alice".into()),
            _ => None,
        });
        #[cfg(not(windows))]
        assert_eq!(
            fallback.prefs_path(),
            Some(PathBuf::from("/home/alice/.config/hrn-desk/prefs.toml"))
        );
        #[cfg(windows)]
        assert_eq!(fallback.prefs_path(), None);
    }

    #[test]
    fn autostart_defaults_on_and_persists() {
        let dir = Scratch::new("autostart");
        let path = dir.0.join("prefs.toml");
        assert!(DeskPrefs::load(&path).unwrap().autostart);
        std::fs::write(&path, "[appearance]\ntint = 0.7\n").unwrap();
        assert!(DeskPrefs::load(&path).unwrap().autostart);
        let prefs = DeskPrefs {
            autostart: false,
            ..DeskPrefs::load(&path).unwrap()
        };
        prefs.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[daemon]\nautostart = false"), "{text}");
        let back = DeskPrefs::load(&path).unwrap();
        assert!(!back.autostart);
        assert_eq!(back.tint, 0.7);
    }

    #[test]
    fn update_check_defaults_on_and_persists() {
        let dir = Scratch::new("update-check");
        let path = dir.0.join("prefs.toml");
        assert!(DeskPrefs::load(&path).unwrap().update_check);
        let prefs = DeskPrefs {
            update_check: false,
            ..DeskPrefs::default()
        };
        prefs.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[update]\nauto_check = false"), "{text}");
        assert!(!DeskPrefs::load(&path).unwrap().update_check);
    }

    #[test]
    fn paths_follow_the_cli() {
        let env = SettingsEnv {
            home: Some(PathBuf::from("C:/u")),
            profile: Some("work".into()),
            app_data: Some(PathBuf::from("C:/u/AppData/Roaming")),
            ..SettingsEnv::default()
        };
        assert_eq!(
            env.hrn_config_path().unwrap(),
            PathBuf::from("C:/u/.harness/profiles/work/config.toml")
        );
        assert_eq!(
            env.prefs_path().unwrap(),
            PathBuf::from("C:/u/AppData/Roaming/hrn-desk/prefs.toml")
        );
        let pinned = SettingsEnv {
            hrn_config: Some(PathBuf::from("D:/c.toml")),
            ..env
        };
        assert_eq!(
            pinned.hrn_config_path().unwrap(),
            PathBuf::from("D:/c.toml")
        );
        let sandbox = SettingsEnv::sandbox(Path::new("T:/s"));
        assert_eq!(
            sandbox.hrn_config_path().unwrap(),
            Path::new("T:/s").join("config.toml")
        );
    }

    #[test]
    fn ui_scale_snaps_clamps_and_persists() {
        assert_eq!(snap_ui_scale(0.5), 0.85);
        assert_eq!(snap_ui_scale(2.0), 1.50);
        assert_eq!(snap_ui_scale(1.13), 1.15);
        assert_eq!(snap_ui_scale(1.12), 1.10);
        assert_eq!(snap_ui_scale(f32::NAN), 1.0);

        let dir = Scratch::new("ui-scale");
        let path = dir.0.join("prefs.toml");
        assert_eq!(DeskPrefs::load(&path).unwrap().ui_scale, 1.0);
        let prefs = DeskPrefs {
            ui_scale: 1.24,
            ..DeskPrefs::default()
        };
        prefs.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("ui_scale = 1.25"), "{text}");
        assert_eq!(DeskPrefs::load(&path).unwrap().ui_scale, 1.25);
    }

    #[test]
    fn check_model_rejects_cli_flags() {
        let err = check_model("--dangerously-skip-permissions").unwrap_err();
        assert!(err.contains("Auto-approve toggle"), "{err}");
        assert!(check_model("  -m  ").is_err());
        assert!(check_model("gemini-2.5-pro").is_ok());
        assert!(check_model("").is_ok());
    }

    #[test]
    fn palette_glass_and_auto_approve_persist() {
        let dir = Scratch::new("palette-glass-yolo");
        let path = dir.0.join("prefs.toml");
        let defaults = DeskPrefs::default();
        assert_eq!(defaults.palette, SurfacePalette::Monochrome);
        assert_eq!(defaults.glass, !cfg!(target_os = "windows"));
        assert!(!defaults.auto_approve);

        let prefs = DeskPrefs {
            palette: SurfacePalette::Slate,
            glass: !defaults.glass,
            auto_approve: true,
            ..defaults
        };
        prefs.save(&path).unwrap();
        let loaded = DeskPrefs::load(&path).unwrap();
        assert_eq!(loaded.palette, SurfacePalette::Slate);
        assert_eq!(loaded.glass, !DeskPrefs::default().glass);
        assert!(loaded.auto_approve);
    }
}

//! Update checks for hrn-desk itself (GitHub releases, verified self-update) and for the hrn
//! daemon (its `/v1/update` routes): the titlebar pill and Settings, Updates.

use std::path::PathBuf;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{ClickEvent, ClipboardItem, Context, Div, SharedString, div, px};
use hrn_desk_core::client::StageError;
use hrn_desk_core::remote::ago;
use hrn_desk_core::update::{
    Cache, DaemonUpdate, InstallMethod, StagedUpdate, Updater, background_check_due,
    current_version, env_opt_out, install, now_secs, validate_update_url,
};

use crate::desk::{Backend, Desk};
use crate::settings::{Section, button, error_line, group, info, note, row};
use crate::theme::{W2, W3, W4, ink, mono, ok, tone};
use crate::widgets::{switch, tip};

/// First background look after launch, then how often the schedule is re-evaluated. The
/// network is only touched once [`Cache::due`] says a day has passed.
const FIRST_LOOK: Duration = Duration::from_secs(20);
const TICK: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
pub struct UpdateView {
    pub cache: Cache,
    cache_path: Option<PathBuf>,
    pub method: Option<InstallMethod>,
    checking: bool,
    installing: bool,
    error: Option<String>,
    pub daemon: Option<DaemonUpdate>,
    /// The daemon answered 404: it predates `/v1/update`.
    daemon_absent: bool,
    daemon_busy: Option<&'static str>,
    daemon_error: Option<String>,
    /// From a 409 on stage: the package manager's command.
    daemon_managed: Option<String>,
    started: bool,
}

async fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.ok()
}

fn method_label(method: InstallMethod) -> &'static str {
    match method {
        InstallMethod::Standalone => "Standalone",
        InstallMethod::Scoop => "Scoop",
        InstallMethod::Homebrew => "Homebrew",
        InstallMethod::Winget => "WinGet",
        InstallMethod::Cargo => "cargo install",
        InstallMethod::Unknown => "Unknown",
    }
}

impl UpdateView {
    fn desk_method(&self) -> InstallMethod {
        self.method.unwrap_or(InstallMethod::Unknown)
    }

    /// The hrn-desk release to offer, if newer than this build.
    pub fn desk_available(&self) -> Option<&str> {
        self.cache.update_available(current_version())
    }

    pub fn daemon_available(&self) -> Option<&str> {
        self.daemon.as_ref()?.available()
    }

    /// What the titlebar pill shows: updates not hidden for their version.
    fn unseen(&self) -> (Option<&str>, Option<&str>) {
        let desk = self
            .desk_available()
            .filter(|v| self.cache.dismissed_version.as_deref() != Some(*v));
        let daemon = self.daemon_available().filter(|v| {
            self.cache.daemon_dismissed_version.as_deref() != Some(*v)
                && self
                    .daemon
                    .as_ref()
                    .and_then(|d| d.staged.as_ref())
                    .is_none_or(|s| s.version.trim_start_matches('v') != v.trim_start_matches('v'))
        });
        (desk, daemon)
    }

    fn save(&mut self) {
        if let Some(path) = &self.cache_path {
            let _ = self.cache.save(path);
        }
    }

    /// Synthetic states for `--mock` screenshots: `HRN_DESK_MOCK_UPDATE=available|managed|staged|error`.
    fn mock(scenario: &str) -> Self {
        let mut view = Self {
            method: Some(InstallMethod::Standalone),
            started: true,
            ..Self::default()
        };
        let now = now_secs();
        view.cache = Cache {
            checked_at: Some(now - 2 * 3600),
            latest_version: Some(current_version().into()),
            ..Cache::default()
        };
        let next = next_patch(current_version());
        let daemon = |latest: Option<&str>, method: InstallMethod, staged: Option<StagedUpdate>| {
            DaemonUpdate {
                current: Some(current_version().into()),
                latest: latest.map(str::to_owned),
                update_available: latest.is_some(),
                release_url: Some("https://github.com/hrn-rs/hrn/releases/latest".into()),
                install_method: Some(method),
                checked_at: Some(now - 3600),
                staged,
                auto_check: Some(true),
            }
        };
        match scenario {
            "available" => {
                view.cache.latest_version = Some(next.clone());
                view.cache.release_url = Some(format!(
                    "https://github.com/hrn-rs/hrn-desk/releases/tag/v{next}"
                ));
                view.daemon = Some(daemon(Some(&next), InstallMethod::Standalone, None));
            }
            "managed" => {
                view.method = Some(InstallMethod::Scoop);
                view.cache.latest_version = Some(next.clone());
                view.daemon = Some(daemon(Some(&next), InstallMethod::Winget, None));
                view.daemon_managed = InstallMethod::Winget.command("hrn");
            }
            "staged" => {
                view.daemon = Some(daemon(
                    Some(&next),
                    InstallMethod::Standalone,
                    Some(StagedUpdate {
                        version: next.clone(),
                        path: r"C:\Users\demo\.local\bin\hrn.exe.new".into(),
                    }),
                ));
            }
            "error" => {
                view.error = Some(
                    "SHA-256 mismatch for hrn-desk-x86_64-pc-windows-msvc.zip: nothing was installed"
                        .into(),
                );
                view.daemon = Some(daemon(None, InstallMethod::Standalone, None));
                view.daemon_error = Some("GitHub answered HTTP 503".into());
            }
            _ => view.daemon = Some(daemon(None, InstallMethod::Standalone, None)),
        }
        view
    }
}

fn next_patch(version: &str) -> String {
    let mut parts: Vec<u64> = version
        .split(['.', '-'])
        .take(3)
        .filter_map(|p| p.parse().ok())
        .collect();
    parts.resize(3, 0);
    format!("{}.{}.{}", parts[0], parts[1], parts[2] + 1)
}

impl Desk {
    /// Loads the cache and starts the background schedule. `--mock` gets synthetic state and
    /// never touches the network.
    pub(crate) fn init_updates(&mut self, cx: &mut Context<Self>) {
        if self.updates.started {
            return;
        }
        if self.opts.mock {
            let scenario = std::env::var("HRN_DESK_MOCK_UPDATE").unwrap_or_default();
            self.updates = UpdateView::mock(scenario.trim());
            return;
        }
        install::cleanup_stale_old();
        let cache_path = self.prefs_path.as_deref().and_then(Cache::path_next_to);
        self.updates = UpdateView {
            cache: cache_path.as_deref().map(Cache::load).unwrap_or_default(),
            cache_path,
            method: Some(InstallMethod::current()),
            started: true,
            ..UpdateView::default()
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_LOOK).await;
            loop {
                let alive = this
                    .update(cx, |desk, cx| {
                        let due = background_check_due(
                            &desk.updates.cache,
                            desk.prefs.update_check,
                            env_opt_out(),
                            now_secs(),
                        );
                        if due {
                            desk.check_desk_update(cx);
                        }
                        desk.refresh_daemon_update(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor().timer(TICK).await;
            }
        })
        .detach();
    }

    /// Asks GitHub for the latest hrn-desk release now.
    pub(crate) fn check_desk_update(&mut self, cx: &mut Context<Self>) {
        if self.updates.checking || self.updates.installing {
            return;
        }
        if matches!(self.backend, Backend::Mock) {
            self.show_toast("demo: update check skipped".into(), cx);
            return;
        }
        self.updates.checking = true;
        self.updates.error = None;
        let mut cache = self.updates.cache.clone();
        cx.spawn(async move |this, cx| {
            let result = off_thread(move || {
                let res = Updater::desk().check(&mut cache, now_secs());
                (res, cache)
            })
            .await;
            let _ = this.update(cx, |desk, cx| {
                desk.updates.checking = false;
                match result {
                    Some((Ok(()), cache)) => {
                        let dismissed = desk.updates.cache.dismissed_version.clone();
                        let daemon_dismissed = desk.updates.cache.daemon_dismissed_version.clone();
                        desk.updates.cache = Cache {
                            dismissed_version: dismissed,
                            daemon_dismissed_version: daemon_dismissed,
                            ..cache
                        };
                        desk.updates.save();
                    }
                    Some((Err(err), _)) => desk.updates.error = Some(err),
                    None => desk.updates.error = Some("update check stopped".into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads, verifies and swaps in the offered release, then reopens the desk.
    fn install_desk_update(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self.updates.desk_available().map(str::to_owned) else {
            return;
        };
        if matches!(self.backend, Backend::Mock) {
            self.show_toast("demo: update skipped".into(), cx);
            return;
        }
        if self.updates.installing {
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => {
                self.updates.error = Some(format!("cannot find this exe: {err}"));
                cx.notify();
                return;
            }
        };
        let method = self.updates.desk_method();
        self.updates.installing = true;
        self.updates.error = None;
        cx.notify();
        let args: Vec<String> = std::env::args().skip(1).collect();
        cx.spawn(async move |this, cx| {
            let target = exe.clone();
            let result = off_thread(move || Updater::desk().install(&version, &target, method))
                .await
                .unwrap_or_else(|| Err("update stopped".into()));
            let _ = this.update(cx, |desk, cx| {
                match result.and_then(|()| install::relaunch(&exe, &args)) {
                    Ok(()) => {
                        desk.close_settings_quietly(cx);
                        cx.quit();
                    }
                    Err(err) => {
                        desk.updates.installing = false;
                        desk.updates.error = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// `GET /v1/update`. Cheap: the daemon answers from its own cache.
    pub(crate) fn refresh_daemon_update(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client().cloned() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = off_thread(move || client.update_status()).await;
            let _ = this.update(cx, |desk, cx| {
                match result {
                    Some(Ok(Some(status))) => {
                        desk.updates.daemon = Some(status);
                        desk.updates.daemon_absent = false;
                    }
                    Some(Ok(None)) => {
                        desk.updates.daemon = None;
                        desk.updates.daemon_absent = true;
                    }
                    // Offline or busy: keep what was shown.
                    Some(Err(_)) | None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn daemon_action(&mut self, stage: bool, cx: &mut Context<Self>) {
        if self.updates.daemon_busy.is_some() {
            return;
        }
        let Some(client) = self.client().cloned() else {
            self.show_toast(
                format!(
                    "demo: {} skipped",
                    if stage { "stage" } else { "daemon check" }
                ),
                cx,
            );
            return;
        };
        self.updates.daemon_busy = Some(if stage { "Staging" } else { "Checking" });
        self.updates.daemon_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = off_thread(move || {
                if stage {
                    client.update_stage()
                } else {
                    client.update_check().map_err(StageError::Client)
                }
            })
            .await;
            let _ = this.update(cx, |desk, cx| {
                desk.updates.daemon_busy = None;
                match result {
                    Some(Ok(status)) => {
                        if stage && let Some(staged) = &status.staged {
                            desk.show_toast(format!("hrn {} staged", staged.version), cx);
                        }
                        desk.updates.daemon = Some(status);
                    }
                    Some(Err(StageError::Managed(cmd))) => {
                        desk.updates.daemon_managed = cmd.or_else(|| {
                            desk.updates
                                .daemon
                                .as_ref()
                                .and_then(|d| d.method().command("hrn"))
                        });
                        if desk.updates.daemon_managed.is_none() {
                            desk.updates.daemon_error = Some(StageError::Managed(None).to_string());
                        }
                    }
                    Some(Err(err)) => desk.updates.daemon_error = Some(err.to_string()),
                    None => desk.updates.daemon_error = Some("request stopped".into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Hide for this version" for everything the pill currently shows.
    fn dismiss_updates(&mut self, cx: &mut Context<Self>) {
        let (desk, daemon) = self.updates.unseen();
        let (desk, daemon) = (desk.map(str::to_owned), daemon.map(str::to_owned));
        if desk.is_some() {
            self.updates.cache.dismissed_version = desk;
        }
        if daemon.is_some() {
            self.updates.cache.daemon_dismissed_version = daemon;
        }
        self.updates.save();
        cx.notify();
    }

    fn close_settings_quietly(&mut self, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            self.save_prefs(cx);
        }
    }

    // ---- view ----

    /// Titlebar pill for an update not hidden yet: opens Settings, Updates; the cross hides it
    /// until a newer version comes out.
    pub(crate) fn update_indicator(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (desk, daemon) = self.updates.unseen();
        let text = match (desk, daemon) {
            (Some(v), None) => format!("hrn-desk {v}"),
            (None, Some(v)) => format!("hrn {v}"),
            (Some(_), Some(_)) => "2 updates".to_owned(),
            (None, None) => return None,
        };
        Some(
            div()
                .flex()
                .items_center()
                .rounded(px(5.))
                .border_1()
                .border_color(tone(0.07))
                .child(
                    mono(10.5, W3)
                        .id("update-indicator")
                        .occlude()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .pl(px(7.))
                        .pr(px(5.))
                        .rounded_l(px(5.))
                        .cursor_pointer()
                        .hover(|d| d.text_color(ink(W2)).bg(tone(0.05)))
                        .tooltip(tip("Update available \u{00B7} Settings, Updates"))
                        .on_click(cx.listener(|desk, _: &ClickEvent, window, cx| {
                            desk.open_settings(Section::Updates, window, cx);
                        }))
                        .child(div().size(px(6.)).rounded_full().bg(ok(0.9)))
                        .child(text),
                )
                .child(
                    mono(10.5, W4)
                        .id("update-dismiss")
                        .occlude()
                        .px(px(5.))
                        .rounded_r(px(5.))
                        .cursor_pointer()
                        .hover(|d| d.text_color(ink(W2)).bg(tone(0.05)))
                        .tooltip(tip("Hide for this version"))
                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                            desk.dismiss_updates(cx);
                        }))
                        .child("\u{00D7}"),
                ),
        )
    }

    pub(crate) fn updates_section(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(px(28.))
            .child(self.desk_update_group(cx))
            .child(self.daemon_update_group(cx))
    }

    fn desk_update_group(&self, cx: &mut Context<Self>) -> Div {
        let u = &self.updates;
        let method = u.desk_method();
        let checked = u
            .cache
            .checked_at
            .map(|at| ago(now_secs() * 1000, at * 1000))
            .unwrap_or_else(|| "never".into());
        let latest = u
            .cache
            .latest_version
            .clone()
            .map(|v| format!("{v} \u{00B7} checked {checked}"))
            .unwrap_or_else(|| format!("checked {checked}"));
        let auto = self.prefs.update_check;
        let opted_out = env_opt_out();
        let available = u.desk_available().map(str::to_owned);
        let release_url: Option<SharedString> = u.cache.release_url.clone().map(Into::into);

        let offer = available.map(|version| {
            let body = panel(format!("hrn-desk {version} is available"));
            if let Some(cmd) = method.command("hrn-desk") {
                body.child(note_text(format!(
                    "Installed with {}, so update it there:",
                    method_label(method)
                )))
                .child(command_line("desk-update-copy", cmd, cx))
            } else if method.can_self_update() {
                body.child(note_text(
                    "Downloads the release, checks it against SHA256SUMS.txt, swaps the binary and reopens the desk in the background."
                        .into(),
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            crate::settings::button(
                                "desk-update-install",
                                if u.installing {
                                    "Updating\u{2026}"
                                } else {
                                    "Update & Restart"
                                },
                                true,
                                !u.installing,
                            )
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                desk.install_desk_update(cx);
                            })),
                        )
                        .children(release_url.clone().map(|url| release_button("desk-release", url, cx))),
                )
            } else {
                body.child(note_text(
                    "This copy was not installed in a way the desk can update; get the new build from the release page."
                        .into(),
                ))
                .children(release_url.clone().map(|url| release_button("desk-release", url, cx)))
            }
        });

        group("hrn-desk")
            .child(info("Version", current_version()))
            .child(info("Installed via", method_label(method)))
            .child(info("Latest", latest))
            .children(offer)
            .children(u.error.clone().map(error_line))
            .child(
                row(
                    "Background checks",
                    Some("Once a day, from the GitHub releases of hrn-rs/hrn-desk. Nothing about you or this machine is sent."),
                )
                .child(switch(
                    "set-update-check",
                    "Check for updates automatically",
                    auto,
                    move |desk, _, cx| {
                        desk.prefs.update_check = !auto;
                        desk.save_prefs(cx);
                    },
                    cx,
                ))
                .when(opted_out, |d| {
                    d.child(note("HRN_NO_UPDATE_CHECK is set, so background checks are off. Check now still works."))
                }),
            )
            .child(
                div().flex().child(
                    button(
                        "desk-update-check",
                        if u.checking { "Checking\u{2026}" } else { "Check now" },
                        false,
                        !u.checking && !u.installing,
                    )
                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                        desk.check_desk_update(cx);
                    })),
                ),
            )
    }

    fn daemon_update_group(&self, cx: &mut Context<Self>) -> Div {
        let u = &self.updates;
        let group = group("hrn daemon");
        let Some(d) = u.daemon.clone() else {
            let text = if u.daemon_absent {
                "This daemon does not report updates yet; hrn 0.1.5 and newer do. `hrn update --check` works from a terminal."
            } else if self.client().is_none() {
                "No daemon in demo mode."
            } else {
                "Waiting for the daemon."
            };
            return group.child(note(text));
        };
        let method = d.method();
        let checked = d
            .checked_at
            .map(|at| ago(now_secs() * 1000, at * 1000))
            .unwrap_or_else(|| "never".into());
        let latest = d
            .latest
            .clone()
            .map(|v| format!("{v} \u{00B7} checked {checked}"))
            .unwrap_or_else(|| format!("checked {checked}"));
        let read_only = self.client().is_some_and(|c| c.is_read_only());
        let busy = u.daemon_busy;
        let managed_cmd = u.daemon_managed.clone().or_else(|| method.command("hrn"));
        let staged = d.staged.clone();
        let release_url: Option<SharedString> = d.release_url.clone().map(Into::into);

        let staged_version = staged
            .as_ref()
            .map(|s| s.version.trim_start_matches('v').to_owned());
        let offer = d
            .available()
            .map(str::to_owned)
            .filter(|v| staged_version.as_deref() != Some(v.trim_start_matches('v')))
            .map(|version| {
            let body = panel(format!("hrn {version} is available"));
            if let Some(cmd) = managed_cmd.clone() {
                body.child(note_text(format!(
                    "Installed with {}, so update it there, then restart the daemon when no agent is working:",
                    method_label(method)
                )))
                .child(command_line("daemon-update-copy", cmd, cx))
            } else {
                body.child(note_text(
                    "Stage downloads and verifies the new hrn next to the running one. The daemon keeps running and no tab is touched."
                        .into(),
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            crate::settings::button(
                                "daemon-stage",
                                if busy == Some("Staging") {
                                    "Staging\u{2026}"
                                } else {
                                    "Stage update"
                                },
                                true,
                                busy.is_none() && !read_only,
                            )
                            .when(read_only, |d| d.tooltip(tip("Read-only session")))
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                desk.daemon_action(true, cx);
                            })),
                        )
                        .children(release_url.clone().map(|url| release_button("daemon-release", url, cx))),
                )
            }
        });

        let staged_panel = staged.map(|s| {
            let path = s.path.clone();
            panel(format!("hrn {} is staged", s.version))
                .child(info("File", path))
                .child(note_text(
                    "To switch, wait until no agent is working, stop the daemon, replace hrn with the staged file and start it again. The desk reconnects on its own."
                        .into(),
                ))
        });

        group
            .child(info("Version", d.current.clone().unwrap_or_default()))
            .child(info("Installed via", method_label(method)))
            .child(info("Latest", latest))
            .children(offer)
            .children(staged_panel)
            .children(u.daemon_error.clone().map(error_line))
            .child(
                div().flex().child(
                    button(
                        "daemon-update-check",
                        if busy == Some("Checking") {
                            "Checking\u{2026}"
                        } else {
                            "Check now"
                        },
                        false,
                        busy.is_none() && !read_only,
                    )
                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                        desk.daemon_action(false, cx);
                    })),
                ),
            )
    }
}

fn note_text(text: String) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .text_size(crate::theme::spx(12.))
        .text_color(ink(W3))
        .child(text)
}

fn panel(title: String) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .px(px(14.))
        .py(px(12.))
        .rounded(px(10.))
        .border_1()
        .border_color(tone(0.08))
        .bg(tone(0.03))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .text_size(crate::theme::spx(13.))
                .text_color(ink(W2))
                .child(title),
        )
}

fn release_button(id: &'static str, url: SharedString, cx: &mut Context<Desk>) -> impl IntoElement {
    button(id, "Release notes", false, true).on_click(cx.listener(
        move |desk, _: &ClickEvent, _, cx| match validate_update_url(&url) {
            Ok(()) => cx.open_url(&url),
            Err(err) => desk.show_toast(err, cx),
        },
    ))
}

fn command_line(id: &'static str, text: String, cx: &mut Context<Desk>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            mono(11., W2)
                .flex_1()
                .min_w(px(0.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(7.))
                .bg(tone(0.05))
                .child(text.clone()),
        )
        .child(button(id, "Copy", false, true).on_click(cx.listener(
            move |desk, _: &ClickEvent, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                desk.show_toast("Command copied".into(), cx);
            },
        )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_scenarios_cover_the_screens() {
        let v = UpdateView::mock("available");
        assert!(v.desk_available().is_some() && v.daemon_available().is_some());
        assert_eq!(v.unseen().0, v.desk_available());

        let v = UpdateView::mock("managed");
        assert!(v.desk_method().is_managed());
        assert_eq!(
            v.daemon_managed.as_deref(),
            Some("winget upgrade hrn-rs.hrn")
        );

        // A staged daemon update no longer nags in the titlebar.
        let v = UpdateView::mock("staged");
        assert!(v.daemon_available().is_some());
        assert_eq!(v.unseen(), (None, None));

        let v = UpdateView::mock("error");
        assert!(v.error.is_some() && v.daemon_error.is_some());
        assert_eq!(v.unseen(), (None, None));
        assert_eq!(UpdateView::mock("").unseen(), (None, None));
    }

    #[test]
    fn hiding_a_version_only_hides_that_version() {
        let mut v = UpdateView::mock("available");
        let next = v.desk_available().unwrap().to_owned();
        v.cache.dismissed_version = Some(next.clone());
        assert_eq!(v.unseen().0, None);
        assert!(v.unseen().1.is_some());
        v.cache.latest_version = Some(next_patch(&next));
        assert!(v.unseen().0.is_some());
        assert_eq!(next_patch("0.1.4"), "0.1.5");
        assert_eq!(next_patch("1.2.3-rc.1"), "1.2.4");
    }
}

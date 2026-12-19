#![cfg_attr(not(test), windows_subsystem = "windows")]

mod ask;
mod assets;
mod attach;
mod controls;
mod desk;
mod diff;
mod feed;
mod icons;
mod input;
mod markdown;
mod notice;
mod palette;
mod relay;
mod remote;
mod render;
mod scroll;
mod select;
mod settings;
mod theme;
mod updates;
mod widgets;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
use gpui::WindowDecorations;
use gpui::{
    App, AppContext, Bounds, Focusable, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, px, size,
};

use crate::desk::{Desk, Options, Smoke};
use hrn_desk_core::settings::ThemeChoice;

const USAGE: &str = "hrn-desk [--mock] [--read-only] [--profile NAME] [--no-blur] [--theme dark|light|system] [--select TAB|settings[:SECTION]] [--view feed|terminal] \
[--addr HOST:PORT] [--run-file PATH] [--smoke SECONDS] [--smoke-report PATH] [--window X,Y,W,H] [--no-activate] \
[--hidden] [--attach PATH (with --mock)] [--version]";

const VERSION: &str = concat!("hrn-desk ", env!("CARGO_PKG_VERSION"));

struct Args {
    opts: Options,
    window: Option<(f32, f32, f32, f32)>,
    /// Open behind the foreground window instead of taking focus.
    no_activate: bool,
    /// Never show the window; for headless checks that read frames through GPUI_FRAME_DUMP.
    hidden: bool,
    /// Images to put in the composer tray at start (`--mock` only).
    attach: Vec<PathBuf>,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut opts = Options {
        mock: false,
        read_only: false,
        blur: hrn_desk_core::settings::default_glass(),
        blur_override: None,
        profile: None,
        smoke: None,
        select: None,
        view: None,
        addr: None,
        run_file: None,
        theme: None,
    };
    let mut window = None;
    let mut no_activate = false;
    let mut hidden = false;
    let mut attach = Vec::new();
    let mut report = None;
    let mut smoke_seconds = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--mock" => opts.mock = true,
            "--read-only" => opts.read_only = true,
            "--no-blur" => {
                opts.blur = false;
                opts.blur_override = Some(false);
            }
            "--blur" => {
                opts.blur = true;
                opts.blur_override = Some(true);
            }
            "--theme" => {
                let raw = value("--theme")?;
                opts.theme =
                    Some(ThemeChoice::parse(&raw).ok_or_else(|| {
                        format!("--theme expects dark, light or system, got {raw}")
                    })?);
            }
            "--select" => opts.select = Some(value("--select")?),
            "--view" => {
                opts.view = Some(match value("--view")?.as_str() {
                    "feed" | "transcript" | "structured" => desk::ViewMode::Feed,
                    "terminal" => desk::ViewMode::Terminal,
                    other => return Err(format!("--view expects feed or terminal, got {other}")),
                });
            }
            "--profile" => opts.profile = Some(value("--profile")?),
            "--addr" => opts.addr = Some(value("--addr")?),
            "--run-file" => opts.run_file = Some(PathBuf::from(value("--run-file")?)),
            "--smoke" => {
                smoke_seconds = Some(
                    value("--smoke")?
                        .parse::<u64>()
                        .map_err(|e| format!("--smoke: {e}"))?,
                );
            }
            "--smoke-report" => report = Some(PathBuf::from(value("--smoke-report")?)),
            "--window" => {
                let raw = value("--window")?;
                let parts: Vec<f32> = raw
                    .split(',')
                    .filter_map(|p| p.trim().parse().ok())
                    .collect();
                let [x, y, w, h] = parts[..] else {
                    return Err(format!("--window expects X,Y,W,H, got {raw}"));
                };
                window = Some((x, y, w, h));
            }
            "--no-activate" => no_activate = true,
            "--hidden" => hidden = true,
            "--attach" => attach.push(PathBuf::from(value("--attach")?)),
            "-h" | "--help" => return Err(USAGE.into()),
            "-V" | "--version" => return Err(VERSION.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if !attach.is_empty() && !opts.mock {
        return Err("--attach needs --mock".into());
    }
    if let Some(seconds) = smoke_seconds {
        // A smoke run never writes to the daemon.
        opts.read_only = true;
        opts.smoke = Some(Smoke { seconds, report });
    }
    Ok(Args {
        opts,
        window,
        no_activate: no_activate || hidden,
        hidden,
        attach,
    })
}

/// One line to stdout or stderr that never panics: a GUI-subsystem exe may have no handle at
/// all, or a pipe its reader already closed (`$v = hrn-desk --version` in PowerShell).
fn say(line: &str, to_stderr: bool) {
    #[cfg(windows)]
    console::attach_parent();
    let _ = if to_stderr {
        write_line(&mut std::io::stderr().lock(), line)
    } else {
        write_line(&mut std::io::stdout().lock(), line)
    };
}

fn write_line(out: &mut impl std::io::Write, line: &str) -> std::io::Result<()> {
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod console {
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    /// Started from a terminal, a GUI exe gets no std handles; borrow the terminal's console.
    pub fn attach_parent() {
        // SAFETY: plain Win32 calls without pointers.
        unsafe {
            let missing = |id| {
                let h = GetStdHandle(id);
                h.is_null() || h as isize == -1
            };
            if missing(STD_OUTPUT_HANDLE) && missing(STD_ERROR_HANDLE) {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

fn window_min_size() -> gpui::Size<gpui::Pixels> {
    #[cfg(target_os = "linux")]
    {
        // Fits narrow tiling columns (e.g. Niri 1/3 column on 2560x1440) cleanly.
        size(px(720.), px(480.))
    }
    #[cfg(not(target_os = "linux"))]
    {
        size(px(960.), px(600.))
    }
}

fn window_background(blur: bool) -> WindowBackgroundAppearance {
    if blur {
        WindowBackgroundAppearance::Blurred
    } else {
        WindowBackgroundAppearance::Opaque
    }
}

fn window_decorations() -> Option<gpui::WindowDecorations> {
    #[cfg(target_os = "linux")]
    {
        // Cooperate with tiling Wayland compositors (`prefer-no-csd` in Niri) without CSD rims.
        Some(WindowDecorations::Server)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn build_window_options(
    bounds: Bounds<gpui::Pixels>,
    blur: bool,
    no_activate: bool,
    hidden: bool,
) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(window_min_size()),
        titlebar: Some(TitlebarOptions {
            title: Some("hrn desk".into()),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        window_background: window_background(blur),
        window_decorations: window_decorations(),
        app_id: Some("hrn.desk".into()),
        focus: !no_activate,
        show: !hidden,
        // GPUI 0.3 defaults these to 30/60Hz; on Wayland throttled frames fall back to a 60Hz
        // retry timer, dropping unfocused Niri columns to ~25.7 FPS when hover-scrolling or
        // watching live agent streams. Idle windows still park at 0 FPS when nothing is dirty.
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        thermal_frame_interval: None,
        ..Default::default()
    }
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) if msg == VERSION || msg == USAGE => {
            say(&msg, false);
            return;
        }
        Err(msg) => {
            say(&msg, true);
            std::process::exit(2);
        }
    };

    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            theme::init_fonts(&cx.text_system().all_font_names());
            desk::bind_keys(cx);
            let bounds = match args.window {
                Some((x, y, w, h)) => Bounds::new(gpui::point(px(x), px(y)), size(px(w), px(h))),
                None => Bounds::centered(None, size(px(1480.), px(920.)), cx),
            };
            let opts = args.opts.clone();
            let attach = args.attach.clone();
            let open_settings = opts
                .select
                .as_deref()
                .and_then(settings::Section::from_select);
            let opening = cx.open_window(
                build_window_options(bounds, opts.blur, args.no_activate, args.hidden),
                |window, cx| cx.new(|cx| Desk::new(opts, window, cx)),
            );
            cx.spawn(async move |cx| {
                let window = opening.await.expect("open window");
                window
                    .update(cx, |desk, window, cx| {
                        window.focus(&desk.focus_handle(cx), cx);
                        if !attach.is_empty() {
                            desk.drop_paths(&attach, cx);
                            window.focus(&desk.composer.focus_handle(cx), cx);
                        }
                        if let Some(section) = open_settings {
                            desk.open_settings(section, window, cx);
                        }
                        cx.notify();
                    })
                    .ok();
            })
            .detach();
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            if !args.no_activate {
                cx.activate(true);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    struct ClosedPipe;

    impl std::io::Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(232))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_an_error_not_a_panic() {
        assert!(write_line(&mut ClosedPipe, VERSION).is_err());
        let mut buf = Vec::new();
        write_line(&mut buf, VERSION).unwrap();
        assert_eq!(buf, format!("{VERSION}\n").into_bytes());
        assert_eq!(parse(&["--version"]).err().as_deref(), Some(VERSION));
        assert_eq!(parse(&["--help"]).err().as_deref(), Some(USAGE));
    }

    #[test]
    fn select_can_open_a_settings_section() {
        use settings::Section;
        assert_eq!(
            Section::from_select("settings:remote"),
            Some(Section::Remote)
        );
        assert_eq!(Section::from_select("Settings"), Some(Section::General));
        assert_eq!(
            Section::from_select("settings:updates"),
            Some(Section::Updates)
        );
        assert_eq!(Section::from_select("settings:nope"), None);
        assert_eq!(Section::from_select("director"), None);
    }

    #[test]
    fn attach_is_for_the_mock_only() {
        let args = parse(&["--mock", "--attach", "a.png", "--attach", "b.png"]).unwrap();
        assert_eq!(
            args.attach,
            [PathBuf::from("a.png"), PathBuf::from("b.png")]
        );
        assert!(parse(&["--attach", "a.png"]).is_err());
    }

    #[test]
    fn smoke_forces_read_only() {
        let args = parse(&["--smoke", "5", "--smoke-report", "r.json"]).unwrap();
        assert!(args.opts.read_only);
        assert_eq!(args.opts.smoke.unwrap().seconds, 5);
    }

    #[test]
    fn window_geometry_and_errors() {
        let args = parse(&["--mock", "--window", "10,20,800,600"]).unwrap();
        assert!(args.opts.mock);
        assert_eq!(args.window, Some((10., 20., 800., 600.)));
        assert!(!args.no_activate);
        assert!(parse(&["--no-activate"]).unwrap().no_activate);
        let hidden = parse(&["--hidden"]).unwrap();
        assert!(hidden.hidden && hidden.no_activate);
        assert!(parse(&["--window", "1,2"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        let pinned = parse(&["--addr", "127.0.0.1:1", "--run-file", "r.json"]).unwrap();
        assert_eq!(pinned.opts.addr.as_deref(), Some("127.0.0.1:1"));
        assert_eq!(pinned.opts.run_file, Some(PathBuf::from("r.json")));
    }

    #[test]
    fn linux_window_options_request_ssd_and_compositor_blur() {
        assert_eq!(window_background(true), WindowBackgroundAppearance::Blurred);
        assert_eq!(window_background(false), WindowBackgroundAppearance::Opaque);
        let opts = build_window_options(
            Bounds::new(gpui::point(px(0.), px(0.)), size(px(1200.), px(800.))),
            true,
            false,
            false,
        );
        assert_eq!(opts.inactive_frame_interval, None);
        assert_eq!(opts.low_power_frame_interval, None);
        assert_eq!(opts.thermal_frame_interval, None);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(window_decorations(), Some(WindowDecorations::Server));
            assert_eq!(window_min_size(), size(px(720.), px(480.)));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(window_decorations(), None);
        }
    }
}

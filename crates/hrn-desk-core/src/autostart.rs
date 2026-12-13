//! Starting a local `hrn daemon` when the desk finds none: where `hrn` is looked for, when the
//! desk may start one by itself, and a detached spawn that waits for `run.json`. The daemon
//! outlives the desk; a lock file next to `run.json` keeps two desks from starting two.

use std::ffi::OsString;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::client::Client;
use crate::discovery::{self, DiscoveryEnv};
use crate::protocol::RunFile;

pub const INSTALL_WINDOWS: &str =
    "irm https://raw.githubusercontent.com/hrn-rs/hrn/main/install.ps1 | iex";
pub const INSTALL_UNIX: &str =
    "curl -fsSL https://raw.githubusercontent.com/hrn-rs/hrn/main/install.sh | sh";

pub const START_TIMEOUT: Duration = Duration::from_secs(20);
const LOCK_FILE: &str = "hrn-desk-start.lock";
const STARTUP_LOG: &str = "daemon-startup.log";
const POLL: Duration = Duration::from_millis(100);

const EXE: &str = if cfg!(windows) { "hrn.exe" } else { "hrn" };

/// Where `hrn` may live: `PATH`, then `~/.cargo/bin`, `%LOCALAPPDATA%\hrn\bin` (install.ps1)
/// and `~/.local/bin` (install.sh).
#[derive(Clone, Debug, Default)]
pub struct BinaryEnv {
    pub path: Option<OsString>,
    pub home: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
}

impl BinaryEnv {
    pub fn from_process() -> Self {
        let var = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        Self {
            path: var("PATH"),
            home: var("USERPROFILE")
                .or_else(|| var("HOME"))
                .map(PathBuf::from),
            local_app_data: var("LOCALAPPDATA").map(PathBuf::from),
        }
    }

    pub fn candidates(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .path
            .as_ref()
            .map(|p| std::env::split_paths(p).collect())
            .unwrap_or_default();
        if let Some(home) = &self.home {
            dirs.push(home.join(".cargo").join("bin"));
        }
        if let Some(local) = &self.local_app_data {
            dirs.push(local.join("hrn").join("bin"));
        }
        if let Some(home) = &self.home {
            dirs.push(home.join(".local").join("bin"));
        }
        dirs.into_iter()
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| d.join(EXE))
            .collect()
    }

    pub fn find_with(&self, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        self.candidates().into_iter().find(|p| is_file(p))
    }

    pub fn find(&self) -> Option<PathBuf> {
        self.find_with(Path::is_file)
    }
}

/// What the run file says about the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonState {
    Missing,
    Answering {
        pid: u32,
    },
    /// The pid lives but its address does not answer: starting, hung, or busy.
    Silent {
        pid: u32,
    },
    Dead {
        pid: u32,
    },
}

impl DaemonState {
    pub const fn needs_start(self) -> bool {
        matches!(self, Self::Missing | Self::Dead { .. })
    }
}

/// Why the desk leaves the daemon alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    Mock,
    ReadOnly,
    /// `--addr` or `HRN_DESK_ADDR`.
    Pinned,
    RunFile,
    Disabled,
    Running,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub mock: bool,
    pub read_only: bool,
    pub pinned: bool,
    pub run_file: bool,
}

impl Mode {
    /// Whether this desk may start a daemon at all, by itself or from the Start button.
    pub const fn can_start(self) -> Result<(), Skip> {
        if self.mock {
            Err(Skip::Mock)
        } else if self.pinned {
            Err(Skip::Pinned)
        } else if self.run_file {
            Err(Skip::RunFile)
        } else if self.read_only {
            Err(Skip::ReadOnly)
        } else {
            Ok(())
        }
    }
}

/// The startup decision: `Ok` means spawn.
pub fn auto_start(mode: Mode, enabled: bool, state: DaemonState) -> Result<(), Skip> {
    mode.can_start()?;
    if !enabled {
        return Err(Skip::Disabled);
    }
    if state.needs_start() {
        Ok(())
    } else {
        Err(Skip::Running)
    }
}

fn answers(run: &RunFile) -> bool {
    let reachable = run.addr.to_socket_addrs().ok().is_some_and(|mut addrs| {
        addrs.any(|a| TcpStream::connect_timeout(&a, Duration::from_millis(500)).is_ok())
    });
    reachable && Client::new(run, true).health().is_ok()
}

pub fn probe(env: &DiscoveryEnv) -> DaemonState {
    let Ok(found) = discovery::discover(env) else {
        return DaemonState::Missing;
    };
    let pid = found.run.pid;
    if answers(&found.run) {
        DaemonState::Answering { pid }
    } else if sys::pid_alive(pid) {
        DaemonState::Silent { pid }
    } else {
        DaemonState::Dead { pid }
    }
}

/// The directory `hrn daemon` writes `run.json` to with this environment.
pub fn data_dir(env: &DiscoveryEnv) -> Option<PathBuf> {
    discovery::candidate_run_files(env)
        .into_iter()
        .next()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub exe: PathBuf,
    pub env: Vec<(String, OsString)>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Another desk holds the start lock.
    WaitingForOtherDesk,
    Spawning(PathBuf),
    Waiting {
        pid: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Started {
        pid: u32,
    },
    /// A daemon answered before this desk spawned one.
    Running {
        pid: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    NoBinary,
    NoDataDir,
    Busy { pid: u32 },
    Spawn(String),
    Exited { code: i64, log: String },
    TimedOut(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoBinary => write!(f, "hrn is not installed"),
            Self::NoDataDir => write!(f, "no LOCALAPPDATA, XDG_DATA_HOME or home directory"),
            Self::Busy { pid } => write!(f, "hrn daemon pid {pid} is running but not answering"),
            Self::Spawn(err) => write!(f, "could not start hrn daemon: {err}"),
            Self::Exited { code, log } if log.is_empty() => {
                write!(f, "hrn daemon exited with code {code}")
            }
            Self::Exited { code, log } => write!(f, "hrn daemon exited with code {code}: {log}"),
            Self::TimedOut(log) if log.is_empty() => {
                write!(f, "hrn daemon did not write run.json in time")
            }
            Self::TimedOut(log) => write!(f, "hrn daemon did not write run.json in time: {log}"),
        }
    }
}

impl std::error::Error for StartError {}

/// What the desk hears while a start runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Step(Step),
    Done(Result<Outcome, StartError>),
}

pub struct Spawned {
    pub pid: u32,
    /// `Some(code)` once the process has exited.
    pub exit_code: Box<dyn Fn() -> Option<i64> + Send>,
}

pub type SpawnFn<'a> = dyn Fn(&Launch) -> Result<Spawned, String> + Sync + 'a;
pub type ProbeFn<'a> = dyn Fn() -> DaemonState + Sync + 'a;

pub struct Starter<'a> {
    pub data_dir: PathBuf,
    pub launch: Launch,
    pub timeout: Duration,
    pub probe: &'a ProbeFn<'a>,
    pub spawn: &'a SpawnFn<'a>,
}

struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn try_lock(path: &Path, stale_after: Duration) -> Result<Option<Lock>, String> {
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                return Ok(Some(Lock(path.to_path_buf())));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // A desk that crashed mid-start leaves its lock behind.
                let age = std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok());
                if age.is_some_and(|a| a > stale_after) {
                    let _ = std::fs::remove_file(path);
                    continue;
                }
                return Ok(None);
            }
            Err(err) => return Err(format!("{}: {err}", path.display())),
        }
    }
    Ok(None)
}

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|t| t.trim().to_owned())
        .unwrap_or_default()
}

impl Starter<'_> {
    pub fn run(&self, progress: &dyn Fn(Step)) -> Result<Outcome, StartError> {
        let deadline = Instant::now() + self.timeout;
        let _ = std::fs::create_dir_all(&self.data_dir);
        let lock_path = self.data_dir.join(LOCK_FILE);
        let mut announced = false;
        loop {
            match (self.probe)() {
                DaemonState::Answering { pid } => return Ok(Outcome::Running { pid }),
                DaemonState::Silent { pid } if !announced => {
                    return Err(StartError::Busy { pid });
                }
                _ => {}
            }
            if let Some(_lock) = try_lock(&lock_path, self.timeout + Duration::from_secs(5))
                .map_err(StartError::Spawn)?
            {
                // Another desk may have finished between the probe and the lock.
                match (self.probe)() {
                    DaemonState::Answering { pid } => return Ok(Outcome::Running { pid }),
                    DaemonState::Silent { pid } => return Err(StartError::Busy { pid }),
                    DaemonState::Missing | DaemonState::Dead { .. } => {}
                }
                return self.spawn_and_wait(deadline, progress);
            }
            if !announced {
                announced = true;
                progress(Step::WaitingForOtherDesk);
            }
            if Instant::now() >= deadline {
                return Err(StartError::TimedOut(String::new()));
            }
            std::thread::sleep(POLL);
        }
    }

    fn spawn_and_wait(
        &self,
        deadline: Instant,
        progress: &dyn Fn(Step),
    ) -> Result<Outcome, StartError> {
        let log = self.data_dir.join(STARTUP_LOG);
        let _ = std::fs::remove_file(&log);
        progress(Step::Spawning(self.launch.exe.clone()));
        let spawned = (self.spawn)(&self.launch).map_err(StartError::Spawn)?;
        progress(Step::Waiting { pid: spawned.pid });
        loop {
            if let DaemonState::Answering { pid } = (self.probe)() {
                return Ok(Outcome::Started { pid });
            }
            if let Some(code) = (spawned.exit_code)() {
                return Err(StartError::Exited {
                    code,
                    log: read_log(&log),
                });
            }
            if Instant::now() >= deadline {
                return Err(StartError::TimedOut(read_log(&log)));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The spawn the desk uses: `<exe> daemon`, detached, with the run file's profile and a
/// startup log next to `run.json`.
pub fn launch_for(exe: PathBuf, discovery: &DiscoveryEnv, data_dir: &Path) -> Launch {
    let mut env = vec![(
        "HRN_DAEMON_STARTUP_LOG".to_owned(),
        data_dir.join(STARTUP_LOG).into_os_string(),
    )];
    if let Some(profile) = &discovery.profile {
        env.push(("HRN_PROFILE".to_owned(), profile.into()));
    }
    Launch {
        exe,
        env,
        cwd: discovery.home.clone().filter(|h| h.is_dir()),
    }
}

pub fn spawn_detached(launch: &Launch) -> Result<Spawned, String> {
    let child = sys::spawn(launch)?;
    let pid = child.pid();
    Ok(Spawned {
        pid,
        exit_code: Box::new(move || child.exit_code()),
    })
}

/// Finds `hrn` and starts it unless a daemon already answers.
pub fn start_local(
    discovery: &DiscoveryEnv,
    binary: &BinaryEnv,
    progress: &dyn Fn(Step),
) -> Result<Outcome, StartError> {
    let exe = binary.find().ok_or(StartError::NoBinary)?;
    let dir = data_dir(discovery).ok_or(StartError::NoDataDir)?;
    let probe = || probe(discovery);
    Starter {
        launch: launch_for(exe, discovery, &dir),
        data_dir: dir,
        timeout: START_TIMEOUT,
        probe: &probe,
        spawn: &spawn_detached,
    }
    .run(progress)
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, GetExitCodeProcess,
        OpenProcess, PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW, STARTUPINFOW,
    };

    use super::Launch;

    pub struct Child {
        pid: u32,
        process: OwnedHandle,
    }

    impl Child {
        pub const fn pid(&self) -> u32 {
            self.pid
        }

        pub fn exit_code(&self) -> Option<i64> {
            let mut code = 0u32;
            // SAFETY: the handle is open for the life of `self`.
            let ok = unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) };
            (ok != 0 && code != STILL_ACTIVE as u32).then_some(i64::from(code))
        }
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// The desk's environment with `launch.env` over it, as a sorted UTF-16 block.
    fn env_block(launch: &Launch) -> Vec<u16> {
        let mut vars: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
            .map(|(k, v)| (k.to_string_lossy().to_uppercase(), (k, v)))
            .collect();
        vars.remove("HRN_MUX_NATIVE_HOOKS");
        for (k, v) in &launch.env {
            vars.insert(k.to_uppercase(), (k.into(), v.clone()));
        }
        let mut block = Vec::new();
        for (k, v) in vars.into_values() {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    /// `CreateProcessW` with no inherited handles: `std::process::Command` always passes
    /// `bInheritHandles = TRUE`, which would hand the daemon any inheritable handle the desk
    /// got from its own parent.
    pub fn spawn(launch: &Launch) -> Result<Child, String> {
        let mut line = OsString::from("\"");
        line.push(launch.exe.as_os_str());
        line.push("\" daemon");
        let app = wide(launch.exe.as_os_str());
        let block = env_block(launch);
        let cwd = launch.cwd.as_ref().map(|c| wide(c.as_os_str()));
        let base = CREATE_NO_WINDOW
            | DETACHED_PROCESS
            | CREATE_NEW_PROCESS_GROUP
            | CREATE_UNICODE_ENVIRONMENT;
        let mut last = String::new();
        // A job that forbids breakaway refuses the first form.
        for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
            let mut cmd = wide(&line);
            // SAFETY: plain-old-data structs, zero is their documented empty value.
            let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
            si.cb = size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: every pointer is valid and NUL-terminated for the duration of the call.
            let ok = unsafe {
                CreateProcessW(
                    app.as_ptr(),
                    cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    flags,
                    block.as_ptr().cast(),
                    cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                    &si,
                    &mut pi,
                )
            };
            if ok != 0 {
                // SAFETY: both handles were just returned to us and are closed exactly once.
                unsafe { CloseHandle(pi.hThread) };
                let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess) };
                return Ok(Child {
                    pid: pi.dwProcessId,
                    process,
                });
            }
            let err = std::io::Error::last_os_error();
            last = err.to_string();
            if err.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
                break;
            }
        }
        Err(last)
    }

    /// The pid is a running process whose image looks like `hrn`; Windows reuses pids quickly.
    pub fn pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: a null handle is checked before use.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            // SAFETY: reads the calling thread's last error.
            return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        }
        // SAFETY: `raw` is an open process handle owned from here on.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut code = 0u32;
        // SAFETY: valid handle and out pointer.
        if unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut code) } == 0
            || code != STILL_ACTIVE as u32
        {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `len` holds the buffer size in u16s.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                handle.as_raw_handle(),
                PROCESS_NAME_WIN32,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if ok == 0 {
            return true;
        }
        let image = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
        image
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.starts_with("hrn"))
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod sys {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    use super::Launch;

    pub struct Child {
        pid: u32,
        inner: Arc<Mutex<std::process::Child>>,
    }

    impl Child {
        pub const fn pid(&self) -> u32 {
            self.pid
        }

        pub fn exit_code(&self) -> Option<i64> {
            let mut child = self.inner.lock().ok()?;
            match child.try_wait() {
                Ok(Some(status)) => Some(i64::from(status.code().unwrap_or(-1))),
                Ok(None) | Err(_) => None,
            }
        }
    }

    impl Drop for Child {
        /// Reaps the daemon when it exits, long after the start finished.
        fn drop(&mut self) {
            let inner = self.inner.clone();
            std::thread::spawn(move || {
                if let Ok(mut child) = inner.lock() {
                    let _ = child.wait();
                }
            });
        }
    }

    pub fn spawn(launch: &Launch) -> Result<Child, String> {
        let mut cmd = Command::new(&launch.exe);
        cmd.arg("daemon")
            .env_remove("HRN_MUX_NATIVE_HOOKS")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in &launch.env {
            cmd.env(k, v);
        }
        if let Some(cwd) = &launch.cwd {
            cmd.current_dir(cwd);
        }
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| e.to_string())?;
        Ok(Child {
            pid: child.id(),
            inner: Arc::new(Mutex::new(child)),
        })
    }

    pub fn pid_alive(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 only checks that the pid exists.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hrn-desk-autostart-{name}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn binary_lookup_order() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let env = BinaryEnv {
            path: Some(format!("/p1{sep}{sep}/p2").into()),
            home: Some("/h".into()),
            local_app_data: Some("/l".into()),
        };
        let dirs: Vec<PathBuf> = env
            .candidates()
            .iter()
            .map(|p| p.parent().unwrap().to_path_buf())
            .collect();
        let want: Vec<PathBuf> = [
            PathBuf::from("/p1"),
            PathBuf::from("/p2"),
            Path::new("/h").join(".cargo").join("bin"),
            Path::new("/l").join("hrn").join("bin"),
            Path::new("/h").join(".local").join("bin"),
        ]
        .into();
        assert_eq!(dirs, want);
        assert!(env.candidates().iter().all(|p| p.ends_with(EXE)));

        let only = |dir: PathBuf| move |p: &Path| p == dir.join(EXE);
        assert_eq!(
            env.find_with(only(Path::new("/l").join("hrn").join("bin"))),
            Some(Path::new("/l").join("hrn").join("bin").join(EXE))
        );
        // PATH wins over the fixed directories.
        let both = |p: &Path| p.starts_with("/p2") || p.starts_with("/h");
        assert_eq!(env.find_with(both), Some(Path::new("/p2").join(EXE)));
        assert_eq!(env.find_with(|_| false), None);
        assert!(BinaryEnv::default().candidates().is_empty());
    }

    #[test]
    fn startup_decision_table() {
        let live = Mode::default();
        let dead = DaemonState::Dead { pid: 4 };
        assert_eq!(auto_start(live, true, DaemonState::Missing), Ok(()));
        assert_eq!(auto_start(live, true, dead), Ok(()));
        assert_eq!(
            auto_start(live, true, DaemonState::Answering { pid: 4 }),
            Err(Skip::Running)
        );
        assert_eq!(
            auto_start(live, true, DaemonState::Silent { pid: 4 }),
            Err(Skip::Running)
        );
        assert_eq!(auto_start(live, false, dead), Err(Skip::Disabled));
        let cases = [
            (Mode { mock: true, ..live }, Skip::Mock),
            (
                Mode {
                    read_only: true,
                    ..live
                },
                Skip::ReadOnly,
            ),
            (
                Mode {
                    pinned: true,
                    ..live
                },
                Skip::Pinned,
            ),
            (
                Mode {
                    run_file: true,
                    ..live
                },
                Skip::RunFile,
            ),
        ];
        for (mode, skip) in cases {
            assert_eq!(auto_start(mode, true, DaemonState::Missing), Err(skip));
            assert_eq!(mode.can_start(), Err(skip));
        }
    }

    #[test]
    fn a_dead_pid_is_not_alive() {
        assert!(!sys::pid_alive(0));
        assert!(!sys::pid_alive(u32::MAX - 1));
        // The test binary is hrn_desk_core-<hash>, which passes the image check.
        assert!(sys::pid_alive(std::process::id()));
    }

    #[test]
    fn probe_reads_a_stale_run_file_as_dead() {
        let dir = Scratch::new("probe");
        let env = DiscoveryEnv {
            local_app_data: Some(dir.0.display().to_string()),
            ..DiscoveryEnv::default()
        };
        assert_eq!(probe(&env), DaemonState::Missing);
        std::fs::create_dir_all(dir.0.join("harness")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        std::fs::write(
            dir.0.join("harness").join("run.json"),
            serde_json::json!({"pid": 0, "addr": addr, "token": "t"}).to_string(),
        )
        .unwrap();
        assert_eq!(probe(&env), DaemonState::Dead { pid: 0 });
        assert_eq!(data_dir(&env), Some(dir.0.join("harness")));
    }

    /// A fake daemon world: `run.json` is a pid in a file, and spawning writes it after a
    /// short delay, like a daemon binding its port.
    fn fake_world(
        dir: &Path,
    ) -> (
        impl Fn() -> DaemonState + Sync,
        impl Fn(&Launch) -> Result<Spawned, String> + Sync,
        Arc<AtomicU32>,
    ) {
        let run = dir.join("run.pid");
        let spawns = Arc::new(AtomicU32::new(0));
        let probe_run = run.clone();
        // A file caught mid-write reads as no daemon yet.
        let probe = move || match std::fs::read_to_string(&probe_run).map(|p| p.trim().parse()) {
            Ok(Ok(pid)) => DaemonState::Answering { pid },
            _ => DaemonState::Missing,
        };
        let counter = spawns.clone();
        let spawn = move |_: &Launch| {
            let pid = 100 + counter.fetch_add(1, Ordering::SeqCst);
            let run = run.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                std::fs::write(run, pid.to_string()).unwrap();
            });
            Ok(Spawned {
                pid,
                exit_code: Box::new(|| None),
            })
        };
        (probe, spawn, spawns)
    }

    fn launch() -> Launch {
        Launch {
            exe: PathBuf::from("hrn"),
            env: Vec::new(),
            cwd: None,
        }
    }

    #[test]
    fn racing_desks_spawn_one_daemon() {
        let dir = Scratch::new("race");
        let (probe, spawn, spawns) = fake_world(&dir.0);
        let steps = Mutex::new(Vec::new());
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        Starter {
                            data_dir: dir.0.clone(),
                            launch: launch(),
                            timeout: Duration::from_secs(5),
                            probe: &probe,
                            spawn: &spawn,
                        }
                        .run(&|step| steps.lock().unwrap().push(step))
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        let started = results
            .iter()
            .filter(|r| matches!(r, Ok(Outcome::Started { pid: 100 })))
            .count();
        assert_eq!(started, 1, "{results:?}");
        assert!(
            results.iter().all(|r| matches!(
                r,
                Ok(Outcome::Started { pid: 100 } | Outcome::Running { pid: 100 })
            )),
            "{results:?}"
        );
        assert!(!dir.0.join(LOCK_FILE).exists());
        // An answering daemon is never started again.
        let again = Starter {
            data_dir: dir.0.clone(),
            launch: launch(),
            timeout: Duration::from_secs(1),
            probe: &probe,
            spawn: &spawn,
        }
        .run(&|_| {});
        assert_eq!(again, Ok(Outcome::Running { pid: 100 }));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stale_lock_is_taken_over_and_a_fresh_one_waits() {
        let dir = Scratch::new("lock");
        let path = dir.0.join(LOCK_FILE);
        std::fs::write(&path, "1").unwrap();
        assert!(try_lock(&path, Duration::from_secs(60)).unwrap().is_none());
        let lock = try_lock(&path, Duration::ZERO).unwrap();
        assert!(lock.is_some());
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn a_daemon_that_exits_reports_its_log() {
        let dir = Scratch::new("exit");
        let log = dir.0.join(STARTUP_LOG);
        let spawn = |_: &Launch| {
            std::fs::write(&log, "error: config: bad key\n").unwrap();
            Ok(Spawned {
                pid: 7,
                exit_code: Box::new(|| Some(1)),
            })
        };
        let err = Starter {
            data_dir: dir.0.clone(),
            launch: launch(),
            timeout: Duration::from_secs(5),
            probe: &|| DaemonState::Missing,
            spawn: &spawn,
        }
        .run(&|_| {})
        .unwrap_err();
        assert_eq!(
            err,
            StartError::Exited {
                code: 1,
                log: "error: config: bad key".into()
            }
        );
        let busy = Starter {
            data_dir: dir.0.clone(),
            launch: launch(),
            timeout: Duration::from_secs(5),
            probe: &|| DaemonState::Silent { pid: 9 },
            spawn: &|_: &Launch| panic!("a live pid is never doubled"),
        }
        .run(&|_| {});
        assert_eq!(busy, Err(StartError::Busy { pid: 9 }));
    }

    #[test]
    fn launch_carries_profile_and_startup_log() {
        let env = DiscoveryEnv {
            profile: Some("work".into()),
            ..DiscoveryEnv::default()
        };
        let launch = launch_for(PathBuf::from("hrn"), &env, Path::new("/d"));
        assert!(launch.env.contains(&("HRN_PROFILE".into(), "work".into())));
        assert!(launch.env.contains(&(
            "HRN_DAEMON_STARTUP_LOG".into(),
            Path::new("/d").join(STARTUP_LOG).into_os_string()
        )));
    }
}

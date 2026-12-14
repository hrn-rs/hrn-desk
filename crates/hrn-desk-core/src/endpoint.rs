//! The daemon endpoint a [`Client`](crate::Client) talks to. A restarted daemon writes a new
//! `run.json` (another port, token or pid), so every request reads the current endpoint from
//! one shared [`DaemonEndpoint`], and the mux stream asks it to re-read the file whenever the
//! connection drops. An explicit `--addr` pins it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::discovery::{self, DiscoveryEnv};
use crate::http::loopback_addr;
use crate::protocol::RunFile;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub addr: String,
    pub token: String,
    pub pid: u32,
    pub protocol_version: u32,
}

impl From<&RunFile> for Endpoint {
    fn from(run: &RunFile) -> Self {
        Self {
            addr: run.addr.clone(),
            token: run.token.clone(),
            pid: run.pid,
            protocol_version: run.protocol_version,
        }
    }
}

#[derive(Clone, Debug)]
pub enum EndpointSource {
    /// The `run.json` search path `hrn` itself uses.
    Discover(DiscoveryEnv),
    /// One run file, e.g. `--run-file`.
    RunFile(PathBuf),
    /// `--addr` or `HRN_DESK_ADDR`: never re-read.
    Pinned,
}

impl EndpointSource {
    pub fn read(&self) -> Result<RunFile, String> {
        match self {
            Self::Discover(env) => discovery::discover(env).map(|found| found.run),
            Self::RunFile(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
            }
            Self::Pinned => Err("endpoint is pinned".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Keep,
    Switch(Endpoint),
    /// No usable run file; the current endpoint stays.
    Unavailable(String),
}

pub fn decide(
    current: Option<&Endpoint>,
    pinned: bool,
    read: impl FnOnce() -> Result<RunFile, String>,
) -> Decision {
    if pinned {
        return Decision::Keep;
    }
    match read() {
        Ok(run) => {
            if let Err(err) = loopback_addr(&run.addr) {
                return Decision::Unavailable(err);
            }
            let next = Endpoint::from(&run);
            if current == Some(&next) {
                Decision::Keep
            } else {
                Decision::Switch(next)
            }
        }
        Err(err) => Decision::Unavailable(err),
    }
}

#[derive(Default)]
struct State {
    current: Option<Arc<Endpoint>>,
    /// Bumped on every switch; streams compare it to know they should reconnect now.
    generation: u64,
}

pub struct DaemonEndpoint {
    source: EndpointSource,
    state: RwLock<State>,
}

impl std::fmt::Debug for DaemonEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonEndpoint")
            .field("source", &self.source)
            .field("current", &self.current())
            .field("generation", &self.generation())
            .finish()
    }
}

impl DaemonEndpoint {
    pub fn pinned(endpoint: Endpoint) -> Self {
        Self {
            source: EndpointSource::Pinned,
            state: RwLock::new(State {
                current: Some(Arc::new(endpoint)),
                generation: 0,
            }),
        }
    }

    /// Reads the source once; a missing file leaves it empty until [`Self::rediscover`] finds one.
    pub fn discover(source: EndpointSource) -> (Self, Option<String>) {
        let this = Self {
            source,
            state: RwLock::new(State::default()),
        };
        let err = match this.rediscover() {
            Decision::Unavailable(err) => Some(err),
            Decision::Keep | Decision::Switch(_) => None,
        };
        (this, err)
    }

    pub fn current(&self) -> Option<Arc<Endpoint>> {
        self.state.read().ok().and_then(|s| s.current.clone())
    }

    pub fn generation(&self) -> u64 {
        self.state.read().map_or(0, |s| s.generation)
    }

    pub const fn is_pinned(&self) -> bool {
        matches!(self.source, EndpointSource::Pinned)
    }

    /// The directory holding the run file this endpoint follows, i.e. the daemon's data
    /// directory; `None` for a pinned address.
    pub fn data_dir(&self) -> Option<PathBuf> {
        match &self.source {
            EndpointSource::Discover(env) => discovery::discover(env)
                .ok()
                .and_then(|found| found.path.parent().map(Path::to_path_buf)),
            EndpointSource::RunFile(path) => path.parent().map(Path::to_path_buf),
            EndpointSource::Pinned => None,
        }
    }

    pub fn rediscover(&self) -> Decision {
        let current = self.current();
        let decision = decide(current.as_deref(), self.is_pinned(), || self.source.read());
        if let Decision::Switch(next) = &decision
            && let Ok(mut state) = self.state.write()
        {
            state.current = Some(Arc::new(next.clone()));
            state.generation += 1;
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(addr: &str, token: &str, pid: u32) -> RunFile {
        serde_json::from_value(serde_json::json!({"pid": pid, "addr": addr, "token": token}))
            .unwrap()
    }

    #[test]
    fn rediscovery_decision() {
        let cur = Endpoint::from(&run("127.0.0.1:11399", "a", 7));
        assert_eq!(
            decide(Some(&cur), false, || Ok(run("127.0.0.1:11399", "a", 7))),
            Decision::Keep
        );
        let moved = decide(Some(&cur), false, || Ok(run("127.0.0.1:44711", "a", 7)));
        assert_eq!(
            moved,
            Decision::Switch(Endpoint::from(&run("127.0.0.1:44711", "a", 7)))
        );
        assert!(matches!(
            decide(Some(&cur), false, || Ok(run("127.0.0.1:11399", "b", 7))),
            Decision::Switch(_)
        ));
        assert!(matches!(
            decide(Some(&cur), false, || Ok(run("127.0.0.1:11399", "a", 8))),
            Decision::Switch(_)
        ));
        assert!(matches!(
            decide(None, false, || Ok(run("127.0.0.1:1", "a", 1))),
            Decision::Switch(_)
        ));
        assert!(matches!(
            decide(Some(&cur), false, || Err("gone".into())),
            Decision::Unavailable(_)
        ));
        assert_eq!(
            decide(Some(&cur), true, || panic!("a pinned endpoint never reads")),
            Decision::Keep
        );
    }

    #[test]
    fn a_non_loopback_run_file_is_refused() {
        let cur = Endpoint::from(&run("127.0.0.1:11399", "a", 7));
        for addr in ["192.168.1.5:11399", "0.0.0.0:11399", "evil.example:11399"] {
            match decide(Some(&cur), false, || Ok(run(addr, "a", 7))) {
                Decision::Unavailable(err) => assert!(err.contains(addr), "{err}"),
                other => panic!("{addr}: {other:?}"),
            }
        }

        let dir = std::env::temp_dir().join(format!("hrn-desk-endpoint-lo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.json");
        std::fs::write(
            &path,
            serde_json::json!({"pid": 1, "addr": "203.0.113.9:11399", "token": "t"}).to_string(),
        )
        .unwrap();
        let (ep, err) = DaemonEndpoint::discover(EndpointSource::RunFile(path));
        assert!(err.unwrap().contains("not a loopback address"));
        assert!(ep.current().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_file_source_swaps_and_bumps_generation() {
        let dir = std::env::temp_dir().join(format!("hrn-desk-endpoint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.json");
        let write = |addr: &str| {
            std::fs::write(
                &path,
                serde_json::json!({"pid": 1, "addr": addr, "token": "t"}).to_string(),
            )
            .unwrap();
        };
        write("127.0.0.1:1");
        let (ep, err) = DaemonEndpoint::discover(EndpointSource::RunFile(path.clone()));
        assert!(err.is_none());
        assert_eq!(ep.generation(), 1);
        assert_eq!(ep.rediscover(), Decision::Keep);
        write("127.0.0.1:2");
        assert!(matches!(ep.rediscover(), Decision::Switch(_)));
        assert_eq!(ep.current().unwrap().addr, "127.0.0.1:2");
        assert_eq!(ep.generation(), 2);

        let pinned = DaemonEndpoint::pinned(Endpoint::from(&run("127.0.0.1:3", "t", 1)));
        assert_eq!(pinned.rediscover(), Decision::Keep);
        assert_eq!(pinned.current().unwrap().addr, "127.0.0.1:3");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

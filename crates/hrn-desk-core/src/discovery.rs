//! Finds the running daemon the same way `hrn` does: `<data dir>[/profiles/<p>]/run.json` where
//! the data dir is `%LOCALAPPDATA%/harness`, then `$XDG_DATA_HOME/harness`, then
//! `~/.local/share/harness`. `~/.harness/run.json` is checked last for older layouts.

use std::path::{Path, PathBuf};

use crate::protocol::RunFile;

#[derive(Clone, Debug, Default)]
pub struct DiscoveryEnv {
    pub local_app_data: Option<String>,
    pub xdg_data_home: Option<String>,
    pub home: Option<PathBuf>,
    pub profile: Option<String>,
}

impl DiscoveryEnv {
    pub fn from_process() -> Self {
        let var = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        Self {
            local_app_data: var("LOCALAPPDATA"),
            xdg_data_home: var("XDG_DATA_HOME"),
            home: var("USERPROFILE")
                .or_else(|| var("HOME"))
                .map(PathBuf::from),
            profile: var("HRN_PROFILE"),
        }
    }
}

pub fn candidate_run_files(env: &DiscoveryEnv) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(dir) = &env.local_app_data {
        bases.push(Path::new(dir).join("harness"));
    }
    if let Some(dir) = &env.xdg_data_home {
        bases.push(Path::new(dir).join("harness"));
    }
    if let Some(home) = &env.home {
        bases.push(home.join(".local").join("share").join("harness"));
    }
    let mut out: Vec<PathBuf> = bases
        .into_iter()
        .map(|base| match env.profile.as_deref() {
            Some(profile) => base.join("profiles").join(profile).join("run.json"),
            None => base.join("run.json"),
        })
        .collect();
    if let Some(home) = &env.home {
        out.push(home.join(".harness").join("run.json"));
    }
    out
}

#[derive(Clone, Debug)]
pub struct Discovered {
    pub path: PathBuf,
    pub run: RunFile,
}

/// First readable and parseable run file. Liveness is checked by the client (`/v1/health`).
pub fn discover(env: &DiscoveryEnv) -> Result<Discovered, String> {
    let candidates = candidate_run_files(env);
    for path in &candidates {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        match serde_json::from_str::<RunFile>(&text) {
            Ok(run) => {
                return Ok(Discovered {
                    path: path.clone(),
                    run,
                });
            }
            Err(err) => return Err(format!("{}: {err}", path.display())),
        }
    }
    Err(format!(
        "no run.json found (looked in {})",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localappdata_wins_and_profile_nests() {
        let env = DiscoveryEnv {
            local_app_data: Some("C:/L".into()),
            xdg_data_home: None,
            home: Some("C:/H".into()),
            profile: Some("work".into()),
        };
        let paths = candidate_run_files(&env);
        assert_eq!(
            paths[0],
            Path::new("C:/L/harness/profiles/work/run.json").to_path_buf()
        );
        assert_eq!(
            paths.last().unwrap(),
            &Path::new("C:/H/.harness/run.json").to_path_buf()
        );
    }

    #[test]
    fn legacy_run_file_defaults_protocol_1() {
        let run: RunFile = serde_json::from_str(
            r#"{"pid":1,"addr":"127.0.0.1:1","token":"t","host_key":"SHA256:x","started_at_ms":5}"#,
        )
        .unwrap();
        assert_eq!(run.protocol_version, 1);
    }
}

//! Update checks and verified self-update for hrn-desk, on the same rules as hrn's `update.rs`:
//! https only to the GitHub host allowlist with every redirect hop re-checked (at most 5),
//! size caps on every body, the release `SHA256SUMS.txt` line compared in constant time before
//! anything is extracted, and the binary swapped through `<exe>.old`. Package-manager installs
//! get the manager's command instead of a self-replace. No identifiers or tokens are sent.

pub mod archive;
pub mod install;
pub mod net;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DESK_REPO: &str = "hrn-rs/hrn-desk";
pub const DAEMON_REPO: &str = "hrn-rs/hrn";
pub const MAX_META_BYTES: usize = 1024 * 1024;
pub const MAX_ASSET_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 5;
/// Background checks run at most this often; Check now ignores it.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Whole-request budgets, redirect hops included.
pub const META_DEADLINE: Duration = Duration::from_secs(60);
pub const ASSET_DEADLINE: Duration = Duration::from_secs(10 * 60);
const MAX_CACHE_BYTES: u64 = 64 * 1024;
pub const ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const SUMS_ASSET: &str = "SHA256SUMS.txt";

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// `HRN_NO_UPDATE_CHECK=1` turns off background checks; Check now still works.
pub fn env_opt_out() -> bool {
    opt_out_value(std::env::var("HRN_NO_UPDATE_CHECK").ok().as_deref())
}

fn opt_out_value(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---- URL policy ----

/// https, port 443, no userinfo, and a host on [`ALLOWED_HOSTS`].
pub fn validate_update_url(url: &str) -> Result<(), String> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("refused non-HTTPS update URL `{url}`"));
    };
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(format!("refused malformed update URL `{url}`"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!(
            "refused update URL with empty host or userinfo `{url}`"
        ));
    }
    let host = match authority.split_once(':') {
        Some((h, "443")) => h,
        Some(_) => return Err(format!("refused update URL with non-443 port `{url}`")),
        None => authority,
    };
    if !ALLOWED_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return Err(format!("refused untrusted update host `{host}`"));
    }
    Ok(())
}

/// A version as it may appear in a tag and a URL path: `[0-9A-Za-z.+-]`, starting with a digit.
pub fn valid_version(raw: &str) -> bool {
    let v = raw.strip_prefix('v').unwrap_or(raw);
    !v.is_empty()
        && v.len() <= 64
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The release page of `repo` at `tag`, only when it is exactly
/// `https://github.com/<repo>/releases/tag/<tag>` with a [`valid_version`] tag.
pub fn release_tag_url(url: &str, repo: &str) -> Option<String> {
    let tag = url
        .strip_prefix("https://github.com/")?
        .strip_prefix(repo)?
        .strip_prefix("/releases/tag/")?;
    (tag.starts_with('v') && valid_version(tag)).then(|| url.to_owned())
}

/// `true` when `remote` is newer than `current` (a leading `v` is ignored).
pub fn is_newer_version(current: &str, remote: &str) -> bool {
    match (semver(current), semver(remote)) {
        (Some((c, c_pre)), Some((r, r_pre))) => {
            if r != c {
                return r > c;
            }
            match (c_pre.is_empty(), r_pre.is_empty()) {
                (false, true) => true,
                (true, false) => false,
                _ => r_pre > c_pre,
            }
        }
        _ => current.trim_start_matches('v') != remote.trim_start_matches('v'),
    }
}

fn semver(raw: &str) -> Option<((u64, u64, u64), String)> {
    let cleaned = raw.trim().trim_start_matches('v');
    let (core, pre) = match cleaned.split_once('-') {
        Some((c, p)) => (c, p.split('+').next().unwrap_or(p).to_owned()),
        None => (cleaned.split('+').next().unwrap_or(cleaned), String::new()),
    };
    let mut nums = core.split('.').map(|n| n.parse::<u64>().ok());
    Some(((nums.next()??, nums.next()??, nums.next()??), pre))
}

// ---- checksums ----

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The digest on the `SHA256SUMS.txt` line for exactly `asset_name`.
pub fn parse_sha256_for_asset(body: &str, asset_name: &str) -> Result<String, String> {
    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = name.trim_start_matches('*').trim_start_matches("./");
        if name == asset_name && is_sha256_hex(digest) {
            return Ok(digest.to_ascii_lowercase());
        }
    }
    Err(format!(
        "no SHA-256 entry for `{asset_name}` in {SUMS_ASSET}"
    ))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Equal-length comparison that touches every byte.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if !is_sha256_hex(&expected) {
        return Err("invalid expected SHA-256 digest".into());
    }
    let actual = sha256_hex(bytes);
    if !ct_eq(actual.as_bytes(), expected.as_bytes()) {
        return Err(format!(
            "SHA-256 mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

// ---- install method ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallMethod {
    Standalone,
    Scoop,
    Homebrew,
    Winget,
    Cargo,
    #[serde(other)]
    Unknown,
}

impl InstallMethod {
    /// Decided from the exe path alone.
    pub fn detect(exe: &Path) -> Self {
        let lower = exe
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace('/', "\\");
        if lower.contains("\\scoop\\apps\\") {
            Self::Scoop
        } else if lower.starts_with("\\opt\\homebrew\\")
            || lower.starts_with("\\usr\\local\\cellar\\")
            || lower.starts_with("\\home\\linuxbrew\\")
        {
            Self::Homebrew
        } else if lower.contains("\\winget\\packages\\")
            || lower.contains("\\microsoft\\winget\\links\\")
        {
            Self::Winget
        } else if lower.contains("\\.cargo\\bin\\") {
            Self::Cargo
        } else if exe.is_absolute() {
            Self::Standalone
        } else {
            Self::Unknown
        }
    }

    pub fn current() -> Self {
        std::env::current_exe().map_or(Self::Unknown, |p| Self::detect(&p))
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Scoop => "scoop",
            Self::Homebrew => "homebrew",
            Self::Winget => "winget",
            Self::Cargo => "cargo",
            Self::Unknown => "unknown",
        }
    }

    pub const fn is_managed(self) -> bool {
        matches!(self, Self::Scoop | Self::Homebrew | Self::Winget)
    }

    /// The package manager's update command for `product` (`hrn` or `hrn-desk`).
    pub fn command(self, product: &str) -> Option<String> {
        match self {
            Self::Scoop => Some(format!("scoop update {product}")),
            Self::Homebrew => Some(format!("brew upgrade hrn-rs/tap/{product}")),
            Self::Winget => Some(format!("winget upgrade hrn-rs.{product}")),
            _ => None,
        }
    }

    pub const fn can_self_update(self) -> bool {
        matches!(self, Self::Standalone | Self::Cargo)
    }
}

// ---- cache ----

/// `update-check.json` in hrn-desk's config dir.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub checked_at: Option<u64>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub dismissed_version: Option<String>,
    /// "Hide for this version" on the daemon's update.
    #[serde(default)]
    pub daemon_dismissed_version: Option<String>,
}

impl Cache {
    pub fn path_next_to(prefs: &Path) -> Option<PathBuf> {
        Some(prefs.parent()?.join("update-check.json"))
    }

    /// A missing, oversized, non-regular or unreadable file is an empty cache.
    pub fn load(path: &Path) -> Self {
        Self::read_capped(path)
            .and_then(|b| serde_json::from_slice::<Self>(&b).ok())
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    fn read_capped(path: &Path) -> Option<Vec<u8>> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_CACHE_BYTES {
            return None;
        }
        let mut body = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_CACHE_BYTES + 1)
            .read_to_end(&mut body)
            .ok()?;
        (body.len() as u64 <= MAX_CACHE_BYTES).then_some(body)
    }

    fn sanitized(mut self) -> Self {
        if self
            .latest_version
            .as_deref()
            .is_some_and(|v| !valid_version(v))
        {
            self.latest_version = None;
            self.etag = None;
        }
        if self
            .release_url
            .as_deref()
            .is_some_and(|u| validate_update_url(u).is_err())
        {
            self.release_url = None;
        }
        self
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let (mut file, tmp) =
            create_unique_temp(path).map_err(|e| format!("{}: {e}", path.display()))?;
        file.write_all(&body)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                std::fs::rename(&tmp, path)
            })
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("{}: {e}", path.display())
            })
    }

    /// The cached release is newer than this build.
    pub fn update_available(&self, current: &str) -> Option<&str> {
        self.latest_version
            .as_deref()
            .filter(|v| is_newer_version(current, v))
    }

    pub fn due(&self, now: u64) -> bool {
        self.checked_at
            .is_none_or(|at| at > now || now - at >= CHECK_INTERVAL_SECS)
    }
}

/// `create_new` refuses an existing name, a planted symlink included, so a fresh name is
/// tried until one is free.
fn create_unique_temp(path: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map_or_else(|| "cache".into(), |n| n.to_string_lossy().into_owned());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut last = None;
    for _ in 0..16 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            ".{name}.{}.{nanos:x}.{seq}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((file, tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free temp name")))
}

/// Whether a background check should hit the network now; `opt_out` is [`env_opt_out`].
pub fn background_check_due(cache: &Cache, auto_check: bool, opt_out: bool, now: u64) -> bool {
    auto_check && !opt_out && cache.due(now)
}

// ---- GitHub ----

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    html_url: String,
}

/// Talks to GitHub for one repo. Tests point the bases at a loopback server.
#[derive(Clone, Debug)]
pub struct Updater {
    pub repo: String,
    pub current: String,
    api_base: String,
    web_base: String,
    #[cfg(test)]
    loopback: Option<String>,
}

impl Updater {
    pub fn desk() -> Self {
        Self {
            repo: DESK_REPO.into(),
            current: current_version().into(),
            api_base: "https://api.github.com".into(),
            web_base: "https://github.com".into(),
            #[cfg(test)]
            loopback: None,
        }
    }

    #[cfg(test)]
    fn loopback(base: &str, current: &str) -> Self {
        Self {
            repo: DESK_REPO.into(),
            current: current.into(),
            api_base: base.into(),
            web_base: base.into(),
            loopback: Some(base.into()),
        }
    }

    fn check_hop(&self, url: &str) -> Result<(), String> {
        #[cfg(test)]
        if let Some(prefix) = &self.loopback
            && url.starts_with(prefix.as_str())
        {
            return Ok(());
        }
        validate_update_url(url)
    }

    fn headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("User-Agent", format!("hrn-desk/{}", self.current)),
            ("Accept", "application/vnd.github+json".into()),
        ]
    }

    /// GET that follows at most [`MAX_REDIRECTS`] redirects, each checked before it is sent.
    /// 304 and error statuses come back to the caller.
    fn get(
        &self,
        url: &str,
        extra: Option<(&'static str, String)>,
        max_bytes: usize,
    ) -> Result<net::Response, String> {
        let mut url = url.to_owned();
        let mut headers = self.headers();
        headers.extend(extra);
        let budget = if max_bytes > MAX_META_BYTES {
            ASSET_DEADLINE
        } else {
            META_DEADLINE
        };
        let deadline = Instant::now() + budget;
        for hop in 0..=MAX_REDIRECTS {
            self.check_hop(&url)?;
            let resp = net::send("GET", &url, &headers, max_bytes, deadline)?;
            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    break;
                }
                url = resp
                    .header("location")
                    .ok_or("redirect without a Location header")?
                    .to_owned();
                continue;
            }
            if resp.truncated {
                return Err(format!(
                    "response exceeded the size cap ({max_bytes} bytes)"
                ));
            }
            return Ok(resp);
        }
        Err(format!("more than {MAX_REDIRECTS} redirects"))
    }

    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let resp = self.get(url, None, max_bytes)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("HTTP {} for {url}", resp.status));
        }
        Ok(resp.body)
    }

    /// Asks GitHub for the latest release, sending the cached ETag, and updates `cache`.
    /// On a 403/429 rate limit it reads the tag from the `releases/latest` redirect instead.
    pub fn check(&self, cache: &mut Cache, now: u64) -> Result<(), String> {
        let url = format!("{}/repos/{}/releases/latest", self.api_base, self.repo);
        let etag = cache
            .etag
            .clone()
            .filter(|_| cache.latest_version.is_some())
            .map(|e| ("If-None-Match", e));
        let resp = self.get(&url, etag, MAX_META_BYTES)?;
        match resp.status {
            304 => {}
            200..=299 => {
                let release: Release = serde_json::from_slice(&resp.body)
                    .map_err(|e| format!("bad release JSON: {e}"))?;
                if release.draft {
                    return Err("latest release is a draft".into());
                }
                let version = release.tag_name.trim_start_matches('v').to_owned();
                if !valid_version(&version) {
                    return Err(format!("unexpected release tag {:?}", release.tag_name));
                }
                cache.release_url = Some(self.release_page(&release.html_url, &version));
                cache.latest_version = Some(version);
                cache.etag = resp
                    .header("etag")
                    .filter(|e| e.len() <= 256 && !e.contains(['\r', '\n']))
                    .map(str::to_owned);
            }
            403 | 429 => {
                let version = self.latest_from_redirect()?;
                cache.release_url = Some(self.release_page("", &version));
                cache.latest_version = Some(version);
                cache.etag = None;
            }
            status => return Err(format!("GitHub answered HTTP {status}")),
        }
        cache.checked_at = Some(now);
        Ok(())
    }

    fn release_page(&self, html_url: &str, version: &str) -> String {
        if self.check_hop(html_url).is_ok() {
            return html_url.to_owned();
        }
        format!("{}/{}/releases/tag/v{version}", self.web_base, self.repo)
    }

    /// `HEAD github.com/<repo>/releases/latest` answers with a redirect to
    /// `.../releases/tag/<tag>`; the Location is read, checked and never followed.
    fn latest_from_redirect(&self) -> Result<String, String> {
        let url = format!("{}/{}/releases/latest", self.web_base, self.repo);
        self.check_hop(&url)?;
        let resp = net::send(
            "HEAD",
            &url,
            &self.headers(),
            0,
            Instant::now() + META_DEADLINE,
        )?;
        if !(300..400).contains(&resp.status) {
            return Err(format!(
                "GitHub rate limit, and releases/latest answered HTTP {}",
                resp.status
            ));
        }
        let location = resp
            .header("location")
            .ok_or("releases/latest redirect without a Location header")?;
        let absolute = if location.starts_with('/') {
            format!("{}{location}", self.web_base)
        } else {
            location.to_owned()
        };
        self.check_hop(&absolute)?;
        let prefix = format!("/{}/releases/tag/", self.repo);
        let tag = absolute
            .split_once(&prefix)
            .map(|(_, tag)| tag.split(['?', '#', '/']).next().unwrap_or_default())
            .ok_or_else(|| format!("unexpected releases/latest redirect `{absolute}`"))?;
        let version = tag.trim_start_matches('v');
        if !valid_version(version) {
            return Err(format!("unexpected release tag {tag:?}"));
        }
        Ok(version.to_owned())
    }

    /// Downloads `version` for this platform, checks it against the release's
    /// `SHA256SUMS.txt`, extracts the binary and swaps it in at `exe`.
    pub fn install(&self, version: &str, exe: &Path, method: InstallMethod) -> Result<(), String> {
        if !method.can_self_update() {
            return Err(match method.command("hrn-desk") {
                Some(cmd) => format!("installed by {}: run `{cmd}`", method.as_str()),
                None => "this install cannot update itself".into(),
            });
        }
        let version = version.trim_start_matches('v');
        if !valid_version(version) {
            return Err(format!("invalid version {version:?}"));
        }
        let asset = platform_asset().ok_or("no hrn-desk release build for this platform")?;
        let base = format!(
            "{}/{}/releases/download/v{version}",
            self.web_base, self.repo
        );
        let sums = self.download(&format!("{base}/{SUMS_ASSET}"), MAX_META_BYTES)?;
        let expected = parse_sha256_for_asset(&String::from_utf8_lossy(&sums), &asset)?;
        let bytes = self.download(&format!("{base}/{asset}"), MAX_ASSET_BYTES)?;
        verify_sha256(&bytes, &expected)?;
        let binary =
            archive::extract_binary(&asset, &bytes, archive::desk_exe_name(), MAX_ASSET_BYTES)?;
        install::replace_binary_atomic(exe, &binary)
    }
}

/// Release asset name for this build, as `release.yml` names it.
pub fn platform_asset() -> Option<String> {
    let (triple, ext) = if cfg!(all(windows, target_arch = "x86_64")) {
        ("x86_64-pc-windows-msvc", "zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        ("x86_64-unknown-linux-gnu", "tar.gz")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        ("aarch64-apple-darwin", "tar.gz")
    } else {
        return None;
    };
    Some(format!("hrn-desk-{triple}.{ext}"))
}

// ---- daemon ----

/// `GET /v1/update` from the hrn daemon. Every field is optional so an older or newer daemon
/// still decodes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct DaemonUpdate {
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub update_available: bool,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub install_method: Option<InstallMethod>,
    #[serde(default)]
    pub checked_at: Option<u64>,
    #[serde(default)]
    pub staged: Option<StagedUpdate>,
    #[serde(default)]
    pub auto_check: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct StagedUpdate {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub path: String,
}

impl DaemonUpdate {
    /// Drops what the daemon sent that is not a plain version or the hrn release page.
    /// The page falls back to the one for `latest`.
    pub fn sanitized(mut self) -> Self {
        self.latest = self.latest.filter(|v| valid_version(v));
        self.current = self.current.filter(|v| valid_version(v));
        self.staged = self.staged.filter(|s| valid_version(&s.version));
        self.release_url = self
            .release_url
            .as_deref()
            .and_then(|u| release_tag_url(u, DAEMON_REPO))
            .or_else(|| {
                self.latest.as_deref().map(|v| {
                    format!(
                        "https://github.com/{DAEMON_REPO}/releases/tag/v{}",
                        v.trim_start_matches('v')
                    )
                })
            });
        self
    }

    pub fn available(&self) -> Option<&str> {
        let latest = self.latest.as_deref()?;
        let newer = match self.current.as_deref() {
            Some(cur) => is_newer_version(cur, latest),
            None => self.update_available,
        };
        newer.then_some(latest)
    }

    pub fn method(&self) -> InstallMethod {
        self.install_method.unwrap_or(InstallMethod::Unknown)
    }
}

/// `POST /v1/update/stage` refused because a package manager owns the daemon binary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ManagedRefusal {
    pub error: String,
    #[serde(default)]
    pub command: Option<String>,
}

/// Why a 409 `command` was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownCommand;

impl ManagedRefusal {
    /// The command to show and copy: one of the three known `hrn` commands, else none.
    pub fn known_command(&self) -> Result<Option<String>, UnknownCommand> {
        let Some(cmd) = self.command.as_deref() else {
            return Ok(None);
        };
        [
            InstallMethod::Scoop,
            InstallMethod::Homebrew,
            InstallMethod::Winget,
        ]
        .into_iter()
        .filter_map(|m| m.command("hrn"))
        .find(|known| known == cmd)
        .map(Some)
        .ok_or(UnknownCommand)
    }
}

#[cfg(test)]
mod tests;

//! Binary swap through `<exe>.old` (a running Windows exe can be renamed, not overwritten),
//! stale `.old` cleanup, and the relaunch after an update. Same contract as hrn's
//! `update_install.rs`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn old_backup_path(target: &Path) -> PathBuf {
    let mut raw = target.as_os_str().to_os_string();
    raw.push(".old");
    PathBuf::from(raw)
}

/// Writes `new_bytes` next to `target`, moves `target` to `<target>.old` and the new file into
/// its place, putting the old one back when the second rename fails.
pub fn replace_binary_atomic(target: &Path, new_bytes: &[u8]) -> Result<(), String> {
    if new_bytes.is_empty() {
        return Err("refusing to install an empty binary".into());
    }
    if fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "refusing to replace symlink target `{}`",
            target.display()
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| format!("`{}` has no parent directory", target.display()))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid target executable file name")?;

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .and_then(|mut f| {
            f.write_all(new_bytes)?;
            f.sync_all()
        });
    if let Err(err) = written {
        let _ = fs::remove_file(&staged);
        return Err(format!("cannot stage `{}`: {err}", staged.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(err) = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&staged);
            return Err(format!(
                "cannot mark `{}` executable: {err}",
                staged.display()
            ));
        }
    }

    let old = old_backup_path(target);
    if let Ok(meta) = fs::symlink_metadata(&old) {
        if meta.file_type().is_file() {
            let _ = fs::remove_file(&old);
        } else {
            let _ = fs::remove_file(&staged);
            return Err(format!(
                "refusing to overwrite non-regular backup path `{}`",
                old.display()
            ));
        }
    }
    let moved = target.exists();
    if moved && let Err(err) = fs::rename(target, &old) {
        let _ = fs::remove_file(&staged);
        return Err(format!(
            "cannot move `{}` to `{}`: {err}",
            target.display(),
            old.display()
        ));
    }
    if let Err(err) = fs::rename(&staged, target) {
        if moved {
            let _ = fs::rename(&old, target);
        }
        let _ = fs::remove_file(&staged);
        return Err(format!(
            "cannot install `{}` (rolled back): {err}",
            target.display()
        ));
    }
    Ok(())
}

/// Removes `<exe>.old` left by an earlier update. Never follows a symlink; a file the previous
/// process still holds stays until the next start.
pub fn cleanup_stale_old_for(exe: &Path) -> bool {
    let old = old_backup_path(exe);
    match fs::symlink_metadata(&old) {
        Ok(meta) if meta.file_type().is_file() => fs::remove_file(&old).is_ok(),
        Ok(_) => false,
        Err(_) => true,
    }
}

/// Startup cleanup for the running exe. The process that just updated may still be exiting
/// and hold the file, so this retries for a few seconds on a background thread.
pub fn cleanup_stale_old() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if !old_backup_path(&exe).exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            if cleanup_stale_old_for(&exe) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
}

pub fn relaunch_args(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|a| a.as_str() != "--no-activate")
        .cloned()
        .chain(["--no-activate".to_owned()])
        .collect()
}

/// Starts `exe` with `args` plus `--no-activate`, detached from this process, so the new
/// window opens without taking focus from whatever the user moved to meanwhile.
pub fn relaunch(exe: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(relaunch_args(args))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    cmd.spawn()
        .map(drop)
        .map_err(|e| format!("cannot start `{}`: {e}", exe.display()))
}

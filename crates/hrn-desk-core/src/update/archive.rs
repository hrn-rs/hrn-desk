//! `.zip` and `.tar.gz` release archive extraction, ported from hrn's `update_archive.rs`.
//!
//! Every entry path is checked before anything is read: `..`, a leading `/` or `\`, a drive
//! prefix, control bytes, or symlink/hardlink/device metadata rejects the whole archive. Only
//! the one expected binary name is extracted, capped at `max_bytes` after decompression.

use std::io::{self, Read};
use std::path::Path;

use flate2::read::{DeflateDecoder, GzDecoder};

const EOCD_SIG: u32 = 0x0605_4b50;
const CEN_SIG: u32 = 0x0201_4b50;
const LOC_SIG: u32 = 0x0403_4b50;
const TAR_BLOCK: usize = 512;

type Result<T> = std::result::Result<T, String>;

/// `hrn-desk.exe` on Windows, `hrn-desk` elsewhere.
pub const fn desk_exe_name() -> &'static str {
    if cfg!(windows) {
        "hrn-desk.exe"
    } else {
        "hrn-desk"
    }
}

/// Pulls `exe_name` out of a verified release asset (`.zip`, `.tar.gz` / `.tgz`).
pub fn extract_binary(
    asset_name: &str,
    bytes: &[u8],
    exe_name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let ext = Path::new(asset_name).extension();
    let lower = asset_name.to_ascii_lowercase();
    let found = if ext.is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
        extract_zip(bytes, exe_name, max_bytes)?
    } else if lower.ends_with(".tar.gz") || ext.is_some_and(|e| e.eq_ignore_ascii_case("tgz")) {
        extract_tar_gz(bytes, exe_name, max_bytes)?
    } else {
        return Err(format!("unsupported release asset type `{asset_name}`"));
    };
    match found {
        Some(bin) if !bin.is_empty() => Ok(bin),
        _ => Err(format!("release archive did not contain `{exe_name}`")),
    }
}

/// The clean slash-separated segments of an archive entry path, or an error for anything that
/// could land outside the extraction root.
pub fn validate_entry_path(raw: &str) -> Result<Vec<&str>> {
    if raw.is_empty() {
        return Err("archive contains an empty entry path".into());
    }
    if raw.chars().any(char::is_control) {
        return Err("archive entry path contains control characters".into());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!("rejected absolute archive entry path `{raw}`"));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "rejected drive-prefixed archive entry path `{raw}`"
        ));
    }
    let mut parts = Vec::new();
    for seg in raw.trim_end_matches(['/', '\\']).split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return Err(format!("rejected path-traversal archive entry `{raw}`"));
        }
        parts.push(seg);
    }
    Ok(parts)
}

/// The binary sits at the archive root or one folder down.
fn is_target(segments: &[&str], exe_name: &str) -> bool {
    (1..=2).contains(&segments.len()) && segments.last() == Some(&exe_name)
}

fn put(slot: &mut Option<Vec<u8>>, payload: Vec<u8>, name: &str) -> Result<()> {
    if slot.is_some() {
        return Err(format!("duplicate binary `{name}` in release archive"));
    }
    *slot = Some(payload);
    Ok(())
}

fn extract_zip(bytes: &[u8], exe_name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let len = bytes.len();
    if len < 22 {
        return Err("corrupt zip archive".into());
    }
    let tail = &bytes[len - len.min(22 + 0xFFFF)..];
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|&i| u32_le(tail, i).is_ok_and(|s| s == EOCD_SIG))
        .ok_or("missing zip end-of-central-directory")?;
    let count = usize::from(u16_le(tail, eocd + 10)?);
    let cd_size = u32_le(tail, eocd + 12)? as usize;
    let cd_offset = u32_le(tail, eocd + 16)? as usize;
    let cd = cd_offset
        .checked_add(cd_size)
        .and_then(|end| bytes.get(cd_offset..end))
        .ok_or("zip central directory out of bounds")?;

    let mut out = None;
    let mut at = 0usize;
    for _ in 0..count {
        if u32_le(cd, at)? != CEN_SIG {
            return Err("corrupt zip central directory entry".into());
        }
        let ver_made = u16_le(cd, at + 4)?;
        let flags = u16_le(cd, at + 8)?;
        let method = u16_le(cd, at + 10)?;
        let comp_size = u32_le(cd, at + 20)? as usize;
        let uncomp_size = u32_le(cd, at + 24)? as usize;
        let name_len = usize::from(u16_le(cd, at + 28)?);
        let extra_len = usize::from(u16_le(cd, at + 30)?);
        let comment_len = usize::from(u16_le(cd, at + 32)?);
        let ext_attr = u32_le(cd, at + 38)?;
        let local_off = u32_le(cd, at + 42)? as usize;
        let name = cd
            .get(at + 46..at + 46 + name_len)
            .ok_or("zip entry name out of bounds")?;
        let name = std::str::from_utf8(name).map_err(|_| "zip entry name is not UTF-8")?;
        at += 46 + name_len + extra_len + comment_len;

        if flags & 1 != 0 {
            return Err(format!("rejected encrypted zip entry `{name}`"));
        }
        // Unix symlink: S_IFLNK in the upper half of the external attributes.
        if (ver_made >> 8) == 3 && ((ext_attr >> 16) & 0o170_000) == 0o120_000 {
            return Err(format!("rejected symlink zip entry `{name}`"));
        }
        let segments = validate_entry_path(name)?;
        if name.ends_with('/') || !is_target(&segments, exe_name) {
            continue;
        }
        if uncomp_size > max_bytes {
            return Err(format!(
                "zip entry `{name}` exceeds the size cap ({max_bytes} bytes)"
            ));
        }
        let payload = read_zip_entry(bytes, local_off, method, comp_size, max_bytes)?;
        put(&mut out, payload, name)?;
    }
    Ok(out)
}

fn read_zip_entry(
    bytes: &[u8],
    local_off: usize,
    method: u16,
    comp_size: usize,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if u32_le(bytes, local_off)? != LOC_SIG {
        return Err("corrupt zip local header".into());
    }
    let name_len = usize::from(u16_le(bytes, local_off + 26)?);
    let extra_len = usize::from(u16_le(bytes, local_off + 28)?);
    let start = local_off
        .checked_add(30 + name_len + extra_len)
        .ok_or("zip data offset overflow")?;
    let slice = start
        .checked_add(comp_size)
        .and_then(|end| bytes.get(start..end))
        .ok_or("zip entry data out of bounds")?;
    match method {
        0 if slice.len() > max_bytes => Err("zip entry exceeds the size cap".into()),
        0 => Ok(slice.to_vec()),
        8 => read_bounded(DeflateDecoder::new(slice), max_bytes),
        other => Err(format!("unsupported zip compression method {other}")),
    }
}

fn extract_tar_gz(bytes: &[u8], exe_name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut gz = GzDecoder::new(bytes);
    let mut out = None;
    let mut long_name: Option<String> = None;
    let max_total = (max_bytes as u64).saturating_mul(4);
    let mut total = 0u64;
    loop {
        let mut header = [0u8; TAR_BLOCK];
        match gz.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("tar.gz read failed: {e}")),
        }
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let size = parse_octal(&header[124..136])?;
        if size > max_bytes as u64 {
            return Err(format!(
                "tar entry exceeds the size cap ({max_bytes} bytes)"
            ));
        }
        let padded = size.div_ceil(TAR_BLOCK as u64) * TAR_BLOCK as u64;
        total = total
            .checked_add(padded)
            .filter(|&n| n <= max_total)
            .ok_or("tar.gz total size exceeds the cap")?;
        let flag = header[156];

        if matches!(flag, b'L' | b'x' | b'g') {
            if size > 1024 * 1024 {
                return Err("tar extended header too large".into());
            }
            let buf = read_exact(&mut gz, padded)?;
            let body = &buf[..size as usize];
            if flag == b'L' {
                long_name = Some(c_str(body));
            } else if flag == b'x' {
                long_name = pax_path(body).or(long_name);
            }
            continue;
        }
        let name = long_name.take().unwrap_or_else(|| {
            let prefix = c_str(&header[345..500]);
            let base = c_str(&header[0..100]);
            if prefix.is_empty() {
                base
            } else {
                format!("{prefix}/{base}")
            }
        });
        // Only regular files and directories: no symlinks, hardlinks, devices or FIFOs.
        if !matches!(flag, b'0' | 0 | b'5') {
            return Err(format!(
                "rejected non-regular tar entry `{name}` (typeflag {flag})"
            ));
        }
        let segments = validate_entry_path(&name)?;
        if flag == b'5' || !is_target(&segments, exe_name) {
            skip(&mut gz, padded)?;
            continue;
        }
        let payload = read_exact(&mut gz, size)?;
        skip(&mut gz, padded - size)?;
        put(&mut out, payload, &name)?;
    }
    Ok(out)
}

fn read_bounded(reader: impl Read, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("archive decompression failed: {e}"))?;
    if out.len() > max_bytes {
        return Err(format!(
            "decompressed archive member exceeds the size cap ({max_bytes} bytes)"
        ));
    }
    Ok(out)
}

fn read_exact(r: &mut impl Read, n: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(n).map_err(|_| "tar size overflow")?];
    r.read_exact(&mut buf)
        .map_err(|e| format!("tar read failed: {e}"))?;
    Ok(buf)
}

fn skip(r: &mut impl Read, n: u64) -> Result<()> {
    let copied =
        io::copy(&mut r.take(n), &mut io::sink()).map_err(|e| format!("tar skip failed: {e}"))?;
    if copied < n {
        return Err("truncated tar archive".into());
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64> {
    if let Some(&first) = field.first()
        && first & 0x80 != 0
    {
        if first & 0x40 != 0 {
            return Err("negative tar base-256 size".into());
        }
        let mut acc = u64::from(first & 0x7f);
        for &b in &field[1..] {
            if acc > (u64::MAX >> 8) {
                return Err("tar base-256 size overflow".into());
            }
            acc = (acc << 8) | u64::from(b);
        }
        return Ok(acc);
    }
    let mut acc = 0u64;
    for &b in field {
        if b == 0 || b == b' ' {
            if acc > 0 {
                break;
            }
            continue;
        }
        if !(b'0'..=b'7').contains(&b) {
            return Err("corrupt tar octal size field".into());
        }
        acc = acc
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or("tar size overflow")?;
    }
    Ok(acc)
}

fn c_str(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn pax_path(data: &[u8]) -> Option<String> {
    String::from_utf8_lossy(data)
        .split('\n')
        .filter_map(|rec| rec.split_once(' ').map(|(_, kv)| kv))
        .find_map(|kv| kv.strip_prefix("path=").map(str::to_owned))
}

fn u16_le(b: &[u8], at: usize) -> Result<u16> {
    b.get(at..at + 2)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or_else(|| "corrupt zip field".into())
}

fn u32_le(b: &[u8], at: usize) -> Result<u32> {
    b.get(at..at + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| "corrupt zip field".into())
}

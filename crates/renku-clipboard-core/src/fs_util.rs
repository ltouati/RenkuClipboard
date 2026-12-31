// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Hardened file I/O (`O_NOFOLLOW | O_NONBLOCK`, private `0o700`/`0o600`
//! permissions, advisory `flock`, atomic rename), SHA-256 hashing, path
//! validation, and ANSI/BiDi display sanitization.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Returns current Unix timestamp in seconds (monotonic fallback `0`).
pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Validates an absolute CLI path without `..` traversal or NUL bytes.
pub fn validate_abs_path(raw: &str, flag: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(format!("invalid path for {flag}"));
    }
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        return Err(format!("{flag} must be an absolute path"));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{flag} must not contain '..'"));
    }
    Ok(p)
}

/// Resolves the user home directory with fallback to `/boot/home` on RenkuOS.
pub fn user_home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home);
        if p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir)) {
            return p;
        }
    }
    PathBuf::from("/boot/home")
}

/// Default settings/data directory for RenkuClipboard.
pub fn default_data_dir() -> PathBuf {
    user_home_dir().join("config/settings/RenkuClipboard")
}

/// Ensures `dir` exists as a private `0o700` non-symlink directory.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlinked directory {}", dir.display()));
        }
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
    } else {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    // Re-check symlink_metadata before chmod
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to stat {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("refusing non-directory {}", dir.display()));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed to chmod {}: {e}", dir.display()))?;
    Ok(())
}

/// Advisory cross-process exclusive file lock (`std::fs::File::lock`, released on drop).
pub struct DirLockGuard {
    _file: File,
}

pub fn acquire_dir_lock(dir: &Path, lock_name: &str) -> Result<DirLockGuard, String> {
    ensure_private_dir(dir)?;
    let lock_path = dir.join(lock_name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|e| format!("failed to open lock {}: {e}", lock_path.display()))?;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    file.lock()
        .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;
    Ok(DirLockGuard { _file: file })
}

/// Non-blocking exclusive advisory file lock (`try_lock`). Returns `Ok(None)`
/// if another live process currently holds the lock.
pub fn try_acquire_dir_lock(dir: &Path, lock_name: &str) -> Result<Option<DirLockGuard>, String> {
    ensure_private_dir(dir)?;
    let lock_path = dir.join(lock_name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|e| format!("failed to open lock {}: {e}", lock_path.display()))?;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    match file.try_lock() {
        Ok(()) => Ok(Some(DirLockGuard { _file: file })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => {
            Err(format!("failed to try_lock {}: {e}", lock_path.display()))
        }
    }
}

/// Reads a regular non-symlink file capped at `max_bytes`.
pub fn read_file_capped(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    match read_file_capped_opt(path, max_bytes)? {
        Some(bytes) => Ok(bytes),
        None => Err(format!("file not found: {}", path.display())),
    }
}

/// Reads a regular non-symlink file capped at `max_bytes`, returning `Ok(None)`
/// strictly on `ErrorKind::NotFound` (preserving `ELOOP` / symlink rejection).
pub fn read_file_capped_opt(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to open {}: {e}", path.display())),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds limit of {max_bytes} bytes",
            path.display()
        ));
    }
    let mut out = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    let mut limited = Read::by_ref(&mut f).take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut out)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if out.len() > max_bytes {
        return Err(format!(
            "{} exceeds limit of {max_bytes} bytes",
            path.display()
        ));
    }
    Ok(Some(out))
}

/// Checks whether `path` is a regular non-symlink file.
pub fn is_regular_file_nofollow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

/// Atomically writes `data` to `path` with `0o600` permissions using `O_EXCL | O_NOFOLLOW`.
pub fn atomic_write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write_private_mode(path, data, 0o600)
}

/// Atomically writes `data` to `path` with explicit owner-only Unix `mode`
/// (e.g. `0o600` for data files, `0o700` for boot launch scripts) using
/// `O_EXCL | O_NOFOLLOW` and `fsync`.
pub fn atomic_write_private_mode(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    let safe_mode = mode & 0o700;
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to overwrite symlink {}", path.display()));
    }

    let pid = std::process::id();
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clipboard");
    let parent = path
        .parent()
        .ok_or_else(|| format!("path {} has no parent", path.display()))?;

    let mut chosen: Option<(PathBuf, File)> = None;
    for attempt in 0u32..64 {
        let tmp = parent.join(format!(".{base_name}.{pid}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(safe_mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(f) => {
                chosen = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to create temp file: {e}")),
        }
    }
    let (tmp_path, mut file) =
        chosen.ok_or_else(|| "could not allocate unique temp file".to_string())?;

    let write_res = (|| -> Result<(), String> {
        file.set_permissions(fs::Permissions::from_mode(safe_mode))
            .map_err(|e| format!("failed to chmod temp file: {e}"))?;
        file.write_all(data)
            .map_err(|e| format!("failed to write temp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync temp file: {e}"))?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to commit {}: {e}", path.display())
    })?;
    Ok(())
}

/// Atomically writes a diagnostic E2E marker strictly inside canonicalized `/tmp`
/// or `/boot/system/cache/tmp` without altering parent directory permissions.
pub fn write_e2e_marker(path: &Path, content: &str) -> Result<(), String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("marker path must be absolute without '..'".to_string());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "marker path has no parent".to_string())?;
    let canon_parent =
        fs::canonicalize(parent).map_err(|e| format!("failed to canonicalize marker dir: {e}"))?;
    let allowed_roots: Vec<PathBuf> = ["/tmp", "/boot/system/cache/tmp"]
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();
    if !allowed_roots.iter().any(|r| canon_parent.starts_with(r)) {
        return Err("marker path outside allowed temp directories".to_string());
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err("refusing to overwrite symlink marker".to_string());
    }

    let pid = std::process::id();
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("marker");
    let mut chosen: Option<(PathBuf, File)> = None;
    for attempt in 0u32..64 {
        let tmp = parent.join(format!(".{base_name}.{pid}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(f) => {
                chosen = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to create marker temp file: {e}")),
        }
    }
    let (tmp_path, mut file) =
        chosen.ok_or_else(|| "could not allocate unique marker temp file".to_string())?;
    let write_res = (|| -> Result<(), String> {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to chmod marker: {e}"))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("failed to write marker: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync marker: {e}"))?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to commit marker: {e}")
    })
}

/// Returns a UTF-8 safe prefix slice capped at `max_bytes`.
pub fn prefix_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strips ANSI CSI/OSC escape sequences, Unicode BiDi controls, and C0/C1 control
/// characters from untrusted text before UI rendering.
pub fn sanitize_display_text(input: &str, preserve_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len().min(4096));
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for esc_c in chars.by_ref() {
                        if ('@'..='~').contains(&esc_c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    let mut prev_esc = false;
                    for esc_c in chars.by_ref() {
                        if esc_c == '\x07' || (prev_esc && esc_c == '\\') {
                            break;
                        }
                        prev_esc = esc_c == '\x1b';
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(
            c,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
                | '\u{FEFF}'
        ) {
            continue;
        }
        if c == '\r' {
            if preserve_newlines {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\n' {
            if preserve_newlines {
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    out
}

/// UTF-8 safe truncation by character count with ellipsis.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut iter = s.chars();
    let taken: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        let mut trimmed: String = taken.chars().take(max_chars.saturating_sub(1)).collect();
        trimmed.push('…');
        trimmed
    } else {
        taken
    }
}

/// Validates a safe single-component PNG filename (non-hidden, no slashes, no `..`).
pub fn is_safe_image_filename(name: &str) -> bool {
    name.len() > 4
        && name.len() <= 80
        && !name.starts_with('.')
        && name.ends_with(".png")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_and_bidi_controls() {
        let dirty = "\x1b[31mRed\x1b[0m \u{202E}evil\u{2066} text\nline2";
        assert_eq!(sanitize_display_text(dirty, false), "Red evil text line2");
        assert_eq!(sanitize_display_text(dirty, true), "Red evil text\nline2");
    }

    #[test]
    fn truncate_and_prefix_are_utf8_safe() {
        assert_eq!(truncate_chars("éàü日本語", 4), "éàü…");
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(prefix_utf8_bytes("éàü", 3), "é");
        assert!(!is_safe_image_filename(".png"));
        assert!(!is_safe_image_filename("../a.png"));
        assert!(is_safe_image_filename("deadbeef01234567.png"));
    }

    #[test]
    fn atomic_write_refuses_symlinks_and_enforces_0600() {
        let dir = std::env::temp_dir().join("renku_clip_fs_util_test");
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("test.json");
        atomic_write_private(&file, b"{}").unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_file_capped(&file, 1024).unwrap(), b"{}");

        let sym = dir.join("sym.json");
        std::os::unix::fs::symlink(&file, &sym).unwrap();
        assert!(atomic_write_private(&sym, b"bad").is_err());
        assert!(read_file_capped(&sym, 1024).is_err());
        let dangling = dir.join("dangling.json");
        std::os::unix::fs::symlink(dir.join("missing.json"), &dangling).unwrap();
        assert!(read_file_capped_opt(&dangling, 1024).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_e2e_marker_enforces_safe_temp_paths_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!("renku_clip_marker_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let ok_path = dir.join("m_ok.txt");
        write_e2e_marker(&ok_path, "mode=main\n").unwrap();
        assert_eq!(fs::read_to_string(&ok_path).unwrap(), "mode=main\n");

        // Relative and traversal paths rejected
        assert!(write_e2e_marker(Path::new("rel.txt"), "x").is_err());
        assert!(write_e2e_marker(&dir.join("../escape.txt"), "x").is_err());

        // Symlink target rejected
        let sym = dir.join("m_sym.txt");
        std::os::unix::fs::symlink(&ok_path, &sym).unwrap();
        assert!(write_e2e_marker(&sym, "bad").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}

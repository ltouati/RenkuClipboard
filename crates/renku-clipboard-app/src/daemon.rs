// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Headless background clipboard watcher daemon (`renku-clipboard watch-daemon`)
//! and opt-in RenkuOS boot autostart management (`renku-clipboardd`).
//!
//! Uses Haiku's native `BClipboard::StartWatching` event loop (near-zero idle
//! CPU) instead of intercepting `Ctrl+C`/`Alt+C` via global shortcuts, so every
//! system copy is recorded cleanly across all apps while honoring `PrivacyConfig`.

#![forbid(unsafe_code)]

use renku_clipboard_core::fs_util::{
    atomic_write_private, atomic_write_private_mode, is_regular_file_nofollow, now_unix_secs,
    try_acquire_dir_lock, user_home_dir, validate_abs_path,
};
use renku_clipboard_core::store::{ClipboardStore, RecordOutcome};
use renku_clipboard_sys::{
    ClipboardWatcher, NativeClipboardData, clipboard_read, clipboard_system_count,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const AUTOSTART_SCRIPT_NAME: &str = "renku-clipboardd";
pub const DAEMON_LOCK_FILE: &str = ".daemon.lock";
pub const DAEMON_STOP_FILE: &str = ".daemon.stop";
const WATCH_WAIT_MS: u32 = 250;

/// Returns the RenkuOS boot launch directory (`~/config/settings/boot/launch`).
pub fn default_boot_launch_dir() -> PathBuf {
    user_home_dir().join("config/settings/boot/launch")
}

/// Returns the path of the managed boot autostart script.
pub fn autostart_script_path_in(launch_dir: &Path) -> PathBuf {
    launch_dir.join(AUTOSTART_SCRIPT_NAME)
}

/// Returns `true` if the boot autostart script exists as a regular non-symlink file.
pub fn is_autostart_enabled_in(launch_dir: &Path) -> bool {
    is_regular_file_nofollow(&autostart_script_path_in(launch_dir))
}

/// Returns `true` if boot autostart is enabled in the user's boot launch directory.
pub fn is_autostart_enabled() -> bool {
    is_autostart_enabled_in(&default_boot_launch_dir())
}

/// Resolves the `renku-clipboard` CLI binary for background daemon launch.
pub fn resolve_daemon_binary() -> String {
    let sys_bin = "/boot/system/bin/renku-clipboard";
    if is_regular_file_nofollow(Path::new(sys_bin)) {
        return sys_bin.to_string();
    }
    let user_bin = user_home_dir().join("config/bin/renku-clipboard");
    if is_regular_file_nofollow(&user_bin) {
        return user_bin.to_string_lossy().into_owned();
    }
    if let Ok(cur) = std::env::current_exe()
        && is_regular_file_nofollow(&cur)
    {
        return cur.to_string_lossy().into_owned();
    }
    sys_bin.to_string()
}

fn validate_shell_safe_path(raw: &str, label: &str) -> Result<String, String> {
    let _ = validate_abs_path(raw, label)?;
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\'' | '"' | '`' | '$' | ';' | '&' | '|' | '\\'))
    {
        return Err(format!("{label} contains disallowed shell characters"));
    }
    Ok(raw.to_string())
}

/// Installs an owner-only (`0o700`) boot launch script in `launch_dir`.
pub fn install_autostart_in(
    launch_dir: &Path,
    bin_path: &str,
    data_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let safe_bin = validate_shell_safe_path(bin_path, "daemon binary")?;
    let data_arg = match data_dir {
        Some(dir) => {
            let s = dir.to_string_lossy();
            let safe_dir = validate_shell_safe_path(&s, "--data-dir")?;
            format!(" --data-dir '{safe_dir}'")
        }
        None => String::new(),
    };
    let script_path = autostart_script_path_in(launch_dir);
    let script = format!(
        "#!/bin/sh\n# RenkuClipboard background history watcher (managed by Clipboard)\nexec '{safe_bin}' watch-daemon{data_arg} >/dev/null 2>&1 &\n"
    );
    atomic_write_private_mode(&script_path, script.as_bytes(), 0o700)?;
    Ok(script_path)
}

/// Removes the managed boot launch script from `launch_dir` (idempotent, rejects symlinks).
pub fn uninstall_autostart_in(launch_dir: &Path) -> Result<bool, String> {
    let script_path = autostart_script_path_in(launch_dir);
    match fs::symlink_metadata(&script_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed to stat {}: {e}", script_path.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "refusing to remove non-regular or symlinked script {}",
                    script_path.display()
                ));
            }
            fs::remove_file(&script_path)
                .map_err(|e| format!("failed to remove {}: {e}", script_path.display()))?;
            Ok(true)
        }
    }
}

/// Returns `true` if a live `watch-daemon` process currently holds `.daemon.lock`.
pub fn is_daemon_running(data_dir: &Path) -> bool {
    if !data_dir.is_dir() {
        return false;
    }
    match try_acquire_dir_lock(data_dir, DAEMON_LOCK_FILE) {
        Ok(Some(_guard)) => false,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Signals any running `watch-daemon` for `data_dir` to exit cleanly via `.daemon.stop`
/// and waits briefly for `.daemon.lock` to be released.
pub fn stop_daemon(data_dir: &Path) -> Result<bool, String> {
    if !is_daemon_running(data_dir) {
        let _ = remove_stop_sentinel(data_dir);
        return Ok(false);
    }
    let stop_path = data_dir.join(DAEMON_STOP_FILE);
    atomic_write_private(&stop_path, b"stop\n")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !is_daemon_running(data_dir) {
            let _ = remove_stop_sentinel(data_dir);
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(!is_daemon_running(data_dir))
}

fn remove_stop_sentinel(data_dir: &Path) -> Result<(), String> {
    let stop_path = data_dir.join(DAEMON_STOP_FILE);
    match fs::symlink_metadata(&stop_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to stat {}: {e}", stop_path.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "refusing to remove non-regular stop sentinel {}",
                    stop_path.display()
                ));
            }
            fs::remove_file(&stop_path)
                .map_err(|e| format!("failed to remove {}: {e}", stop_path.display()))
        }
    }
}

fn stop_requested(data_dir: &Path) -> bool {
    is_regular_file_nofollow(&data_dir.join(DAEMON_STOP_FILE))
}

/// Spawns `renku-clipboard watch-daemon` detached in the background if not already running.
pub fn spawn_daemon_background(bin_path: &str, data_dir: Option<&Path>) -> Result<bool, String> {
    let resolved_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(renku_clipboard_core::fs_util::default_data_dir);
    if is_daemon_running(&resolved_dir) {
        return Ok(false);
    }
    let _ = remove_stop_sentinel(&resolved_dir);
    let mut cmd = Command::new(bin_path);
    cmd.arg("watch-daemon");
    if let Some(dir) = data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start background clipboard watcher ({bin_path}): {e}"))?;
    Ok(true)
}

/// Enables or disables background capture at boot and starts/stops the live daemon.
pub fn set_background_capture_in(
    launch_dir: &Path,
    bin_path: &str,
    data_dir: &Path,
    use_explicit_data_dir: bool,
    enabled: bool,
    manage_process: bool,
) -> Result<String, String> {
    let opt_dir = use_explicit_data_dir.then_some(data_dir);
    let effective_data_dir = if use_explicit_data_dir {
        data_dir.to_path_buf()
    } else {
        renku_clipboard_core::fs_util::default_data_dir()
    };
    if enabled {
        let script = install_autostart_in(launch_dir, bin_path, opt_dir)?;
        if manage_process {
            let _ = spawn_daemon_background(bin_path, opt_dir);
        }
        Ok(format!(
            "Background clipboard capture enabled at boot ({})",
            script.display()
        ))
    } else {
        let _ = uninstall_autostart_in(launch_dir)?;
        if manage_process {
            let _ = stop_daemon(&effective_data_dir);
        }
        Ok("Background clipboard capture at boot disabled".to_string())
    }
}

/// Records a native clipboard snapshot safely using `ClipboardStore::update_locked`
/// so live GUI edits, pause state, and excluded-app rules are always honored.
pub fn record_native_snapshot(
    store: &ClipboardStore,
    snap: NativeClipboardData,
    now: u64,
) -> Result<RecordOutcome, String> {
    match snap {
        NativeClipboardData::Empty | NativeClipboardData::Concealed => {
            Ok(RecordOutcome::SkippedEmpty)
        }
        NativeClipboardData::Text { text, source_app } => store.update_locked(|ws| {
            store.record_text_in_mem(ws, &text, source_app.as_deref(), false, now)
        }),
        NativeClipboardData::Png { bytes, source_app } => store.update_locked(|ws| {
            store.record_png_in_mem(ws, &bytes, None, source_app.as_deref(), false, now)
        }),
    }
}

/// Runs the headless single-instance background clipboard watcher until `.daemon.stop`
/// is written or `max_duration` elapses (when bounded for tests).
pub fn run_watch_daemon(data_dir: &Path, max_duration: Option<Duration>) -> Result<(), String> {
    let Some(_lock) = try_acquire_dir_lock(data_dir, DAEMON_LOCK_FILE)? else {
        // Another live watcher daemon already owns this data_dir.
        return Ok(());
    };
    let _ = remove_stop_sentinel(data_dir);

    let store = ClipboardStore::new(data_dir.to_path_buf());
    let watcher = ClipboardWatcher::start();
    let mut last_count = clipboard_system_count();
    let started = Instant::now();

    loop {
        if stop_requested(data_dir) {
            let _ = remove_stop_sentinel(data_dir);
            break;
        }
        if let Some(limit) = max_duration
            && started.elapsed() >= limit
        {
            break;
        }

        let woke = if let Some(ref w) = watcher {
            w.wait_for_change(WATCH_WAIT_MS)
        } else {
            std::thread::sleep(Duration::from_millis(u64::from(WATCH_WAIT_MS)));
            false
        };

        if stop_requested(data_dir) {
            let _ = remove_stop_sentinel(data_dir);
            break;
        }

        let cur_count = clipboard_system_count();
        let changed = match (last_count, cur_count) {
            (Some(prev), Some(cur)) => cur != prev,
            (None, Some(_)) => true,
            _ => woke,
        };
        if !changed {
            continue;
        }
        last_count = cur_count;

        if let Some(snap) = clipboard_read() {
            let _ = record_native_snapshot(&store, snap, now_unix_secs());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "renku_clip_daemon_{name}_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn autostart_install_uninstall_is_0700_idempotent_and_rejects_symlinks() {
        let root = temp_dir("autostart");
        let launch_dir = root.join("launch");

        assert!(!is_autostart_enabled_in(&launch_dir));
        let p1 = install_autostart_in(&launch_dir, "/boot/system/bin/renku-clipboard", None)
            .expect("install autostart");
        assert!(is_autostart_enabled_in(&launch_dir));
        let meta = fs::symlink_metadata(&p1).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let content = fs::read_to_string(&p1).unwrap();
        assert!(content.contains("watch-daemon"));
        assert!(content.contains("/boot/system/bin/renku-clipboard"));

        // Idempotent reinstall
        let p2 = install_autostart_in(&launch_dir, "/boot/system/bin/renku-clipboard", None)
            .expect("reinstall autostart");
        assert_eq!(p1, p2);

        // Clean uninstall
        assert!(uninstall_autostart_in(&launch_dir).unwrap());
        assert!(!is_autostart_enabled_in(&launch_dir));
        assert!(!uninstall_autostart_in(&launch_dir).unwrap());

        // Reject symlinked script on install & uninstall
        let decoy = root.join("decoy");
        fs::write(&decoy, "decoy").unwrap();
        std::os::unix::fs::symlink(&decoy, &p1).unwrap();
        assert!(!is_autostart_enabled_in(&launch_dir));
        assert!(install_autostart_in(&launch_dir, "/boot/system/bin/renku-clipboard", None).is_err());
        assert!(uninstall_autostart_in(&launch_dir).is_err());

        // Reject shell injection characters in binary path
        let launch2 = root.join("launch2");
        assert!(install_autostart_in(&launch2, "/boot/system/bin/a;rm", None).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn record_native_snapshot_honors_privacy_concealed_pause_and_dedup() {
        let dir = temp_dir("snapshot");
        let store = ClipboardStore::new(dir.clone());

        // Normal text is recorded
        let r1 = record_native_snapshot(
            &store,
            NativeClipboardData::Text {
                text: "Hello from background daemon".to_string(),
                source_app: Some("Terminal".to_string()),
            },
            1000,
        )
        .unwrap();
        assert!(matches!(r1, RecordOutcome::Recorded(_)));

        // Concealed clipboard entry is skipped
        let r_conc = record_native_snapshot(&store, NativeClipboardData::Concealed, 1001).unwrap();
        assert_eq!(r_conc, RecordOutcome::SkippedEmpty);

        // Password-like text and excluded apps are skipped
        let r_sec = record_native_snapshot(
            &store,
            NativeClipboardData::Text {
                text: "ghp_1234567890abcdef1234567890abcdef1234".to_string(),
                source_app: Some("WebPositive".to_string()),
            },
            1002,
        )
        .unwrap();
        assert_eq!(r_sec, RecordOutcome::SkippedSecret);

        let r_app = record_native_snapshot(
            &store,
            NativeClipboardData::Text {
                text: "regular text from passwords".to_string(),
                source_app: Some("Passwords".to_string()),
            },
            1003,
        )
        .unwrap();
        assert_eq!(r_app, RecordOutcome::SkippedExcludedApp);

        // Paused state is picked up live from disk via update_locked
        store
            .update_locked(|ws| {
                ws.privacy.paused = true;
                Ok(())
            })
            .unwrap();
        let r_paused = record_native_snapshot(
            &store,
            NativeClipboardData::Text {
                text: "should not record while paused".to_string(),
                source_app: Some("Notes".to_string()),
            },
            1004,
        )
        .unwrap();
        assert_eq!(r_paused, RecordOutcome::SkippedPaused);

        let ws = store.load().unwrap();
        assert_eq!(ws.clips.len(), 1);
        assert_eq!(ws.clips[0].text, "Hello from background daemon");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_single_instance_lock_and_stop_sentinel_work_cleanly() {
        let dir = temp_dir("lock");
        assert!(!is_daemon_running(&dir));

        let hold = try_acquire_dir_lock(&dir, DAEMON_LOCK_FILE)
            .unwrap()
            .expect("first lock succeeds");
        assert!(is_daemon_running(&dir));
        // Second daemon exits immediately without error when lock is held
        run_watch_daemon(&dir, Some(Duration::from_secs(5))).unwrap();
        drop(hold);
        assert!(!is_daemon_running(&dir));

        // Spawn daemon thread, verify live lock, then stop cleanly via stop_daemon()
        let dir_bg = dir.clone();
        let handle = std::thread::spawn(move || {
            run_watch_daemon(&dir_bg, Some(Duration::from_secs(10))).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !is_daemon_running(&dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(is_daemon_running(&dir));
        assert!(stop_daemon(&dir).unwrap());
        handle.join().unwrap();
        assert!(!is_daemon_running(&dir));

        let _ = fs::remove_dir_all(&dir);
    }
}

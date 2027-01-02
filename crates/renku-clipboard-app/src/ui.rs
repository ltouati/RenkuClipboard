// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **RenkuClipboard**:
//! - `WindowMode::Main`: Apple × RenkuOS 2-pane Clipboard History & Snippets Manager
//! - `WindowMode::QuickPaste`: Compact `Alt+Shift+V` floating picker with native shadow

use crate::daemon::{
    default_boot_launch_dir, is_autostart_enabled_in, resolve_daemon_binary,
    set_background_capture_in,
};
use crate::icons::{ClipIcon, clip_icon_image};
use crate::notify::NotifyReaper;
use crate::shortcuts::install_clipboard_shortcuts;
use gpui::{
    AnyElement, AnyWindowHandle, AppContext, Context, Div, FocusHandle, Focusable, ImageSource,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString,
    Stateful, Styled, Task, Window, div, img, px, rgb, rgba, size,
};
use renku_clipboard_core::classify::parse_color;
use renku_clipboard_core::fs_util::{
    default_data_dir, now_unix_secs, prefix_utf8_bytes, read_file_capped, sanitize_display_text,
    sha256_hex, truncate_chars, write_e2e_marker,
};
use renku_clipboard_core::i18n::Catalog;
use renku_clipboard_core::model::{
    ClipEntry, ClipKind, ClipboardWorkspace, DEFAULT_COLLECTION_ID, SidebarFilter,
};
use renku_clipboard_core::store::{
    ClipboardStore, MAX_TEXT_CLIP_BYTES, RecordOutcome, decode_png_safely,
};
use renku_clipboard_core::transforms::{QuickTransform, apply_transform};
use renku_clipboard_sys::{
    NativeClipboardData, clipboard_read, clipboard_system_count, clipboard_write_png,
    clipboard_write_text,
};
use renku_kit::{
    CaretBlinkState, HaikuTheme, MenuBarState, MenuItem, ScrollBarState, TopMenu,
    drain_evicted_aa_images, renku_menu_bar_backdrop, renku_menu_bar_interactive,
    renku_popup_menu_items, renku_vertical_scrollbar,
};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

const MAX_FEED_RENDER_ROWS: usize = 200;
const FEED_VISIBLE_WINDOW: usize = 7;
const QUICK_PASTE_VISIBLE_WINDOW: usize = 6;
const MAX_DISPLAY_SANITIZE_BYTES: usize = 16 * 1024;
const MAX_SEARCH_BYTES: usize = 512;
const MAX_SNIPPET_TITLE_BYTES: usize = 256;
const MAX_COLLECTION_NAME_BYTES: usize = 128;
const TOAST_AUTO_DISMISS_DURATION: Duration = Duration::from_secs(4);
const IDLE_DISK_POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
enum E2eAction {
    SleepMs(u64),
    ClearField,
    TypeText(String),
    Key(String),
    Cmd(String),
    Marker(String),
}

fn parse_e2e_actions(script: &str) -> Vec<E2eAction> {
    let mut out = Vec::new();
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Backwards-compatible legacy shorthand lines
        if matches!(
            trimmed,
            "open-new-snippet" | "open-privacy" | "switch-quick-paste" | "quit"
        ) || trimmed.starts_with("filter:")
            || trimmed.starts_with("select-index:")
        {
            out.push(E2eAction::Cmd(trimmed.to_string()));
            continue;
        }
        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (trimmed, ""),
        };
        match verb {
            "sleep" => {
                if let Ok(ms) = rest.parse::<u64>() {
                    out.push(E2eAction::SleepMs(ms.clamp(10, 10_000)));
                }
            }
            "clear" => out.push(E2eAction::ClearField),
            "type" if !rest.is_empty() => out.push(E2eAction::TypeText(rest.to_string())),
            "key" if !rest.is_empty() => out.push(E2eAction::Key(rest.to_ascii_lowercase())),
            "cmd" if !rest.is_empty() => out.push(E2eAction::Cmd(rest.to_string())),
            "marker" if !rest.is_empty() => out.push(E2eAction::Marker(rest.to_string())),
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Main,
    QuickPaste,
}

#[derive(Debug, Clone)]
pub struct ClipboardLaunchConfig {
    pub mode: WindowMode,
    pub data_dir: Option<PathBuf>,
    pub demo_mode: bool,
    pub e2e_actions_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppCmd {
    NewSnippet,
    AddCollection,
    ToggleQuickPasteMode,
    InstallGlobalShortcut,
    Quit,
    CopySelected,
    CopySelectedPlain,
    EditSelected,
    TogglePinSelected,
    SaveSelectedAsSnippet,
    DeleteSelected,
    TogglePause,
    ToggleBackgroundAutostart,
    ClearUnpinned,
    ClearAll,
    OpenPrivacyModal,
    OpenShortcutsModal,
    OpenAboutModal,
    FocusSearch,
    FilterAll,
    FilterPinned,
    FilterText,
    FilterImages,
    FilterLinks,
    FilterCode,
    FilterColors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    None,
    Search,
    SnippetTitle,
    SnippetBody,
    EditClipText,
    CollectionName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfirmAction {
    DeleteClip { clip_id: String, title: String },
    ClearUnpinned { count: usize },
    ClearAll { count: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModalKind {
    None,
    NewSnippet {
        title: String,
        body: String,
        collection_id: String,
        editing_clip_id: Option<String>,
        error: Option<String>,
    },
    EditText {
        clip_id: String,
        text: String,
        error: Option<String>,
    },
    AddCollection {
        name: String,
        error: Option<String>,
    },
    ConfirmAction {
        action: ConfirmAction,
    },
    Privacy,
    Shortcuts,
    About,
}

#[derive(Debug, Clone)]
struct ContextMenuState {
    x: f32,
    y: f32,
    clip_id: String,
}

#[derive(Debug, Clone)]
struct CachedPng {
    render_image: Arc<RenderImage>,
    last_used: u64,
}

pub struct ClipboardView {
    theme: HaikuTheme,
    catalog: Catalog,
    focus_handle: FocusHandle,
    mode: WindowMode,
    demo_mode: bool,
    store: ClipboardStore,
    ws: ClipboardWorkspace,
    last_history_stamp: Option<(SystemTime, u64)>,
    filter: SidebarFilter,
    search_query: String,
    selected_clip_id: Option<String>,
    feed_scroll_offset: usize,
    feed_scrollbar: ScrollBarState,
    feed_scrollbar_travel_px: f32,
    focus_field: FocusField,
    caret_blink: CaretBlinkState,
    menu_state: MenuBarState,
    menu_cmds: Vec<Vec<Option<AppCmd>>>,
    context_menu: Option<ContextMenuState>,
    modal: ModalKind,
    status_toast: Option<String>,
    toast_seq: u64,
    toast_clear_task: Option<Task<()>>,
    last_sys_count: Option<u32>,
    last_written_hash: Option<String>,
    image_cache: HashMap<String, CachedPng>,
    image_lru_tick: u64,
    evicted_images: Vec<Arc<RenderImage>>,
    now_secs: u64,
    poller_started: bool,
    poller_stop: Arc<AtomicBool>,
    poller_wake_tx: Option<std::sync::mpsc::SyncSender<()>>,
    launch_dir: PathBuf,
    autostart_enabled: bool,
    notify_reaper: NotifyReaper,
}

impl Drop for ClipboardView {
    fn drop(&mut self) {
        self.poller_stop.store(true, Ordering::Release);
        if let Some(tx) = self.poller_wake_tx.take() {
            let _ = tx.try_send(());
        }
        self.caret_blink.disarm();
    }
}

fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |ca: u32, cb: u32| -> u32 {
        ((ca as f32) + ((cb as f32) - (ca as f32)) * t)
            .round()
            .clamp(0.0, 255.0) as u32
    };
    let r = mix((a >> 16) & 0xff, (b >> 16) & 0xff);
    let g = mix((a >> 8) & 0xff, (b >> 8) & 0xff);
    let bl = mix(a & 0xff, b & 0xff);
    (r << 16) | (g << 8) | bl
}

impl ClipboardView {
    pub fn new(
        theme: HaikuTheme,
        catalog: Catalog,
        cfg: ClipboardLaunchConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let data_dir = cfg.data_dir.unwrap_or_else(default_data_dir);
        let store = ClipboardStore::new(data_dir);
        let now_secs = now_unix_secs();
        let launch_dir = default_boot_launch_dir();
        let autostart_enabled = if cfg.demo_mode {
            false
        } else {
            is_autostart_enabled_in(&launch_dir)
        };

        let (ws, stamp) = if cfg.demo_mode {
            (ClipboardWorkspace::demo(now_secs), None)
        } else {
            (store.load().unwrap_or_default(), store.history_stamp())
        };

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let mut view = Self {
            theme,
            catalog,
            focus_handle,
            mode: cfg.mode,
            demo_mode: cfg.demo_mode,
            store,
            ws,
            last_history_stamp: stamp,
            filter: SidebarFilter::All,
            search_query: String::new(),
            selected_clip_id: None,
            feed_scroll_offset: 0,
            feed_scrollbar: ScrollBarState::new(),
            feed_scrollbar_travel_px: 0.0,
            focus_field: if cfg.mode == WindowMode::QuickPaste {
                FocusField::Search
            } else {
                FocusField::None
            },
            caret_blink: CaretBlinkState::new(),
            menu_state: MenuBarState::new(Vec::new()),
            menu_cmds: Vec::new(),
            context_menu: None,
            modal: ModalKind::None,
            status_toast: None,
            toast_seq: 0,
            toast_clear_task: None,
            last_sys_count: clipboard_system_count(),
            last_written_hash: None,
            image_cache: HashMap::new(),
            image_lru_tick: 0,
            evicted_images: Vec::new(),
            now_secs,
            poller_started: false,
            poller_stop: Arc::new(AtomicBool::new(false)),
            poller_wake_tx: None,
            launch_dir,
            autostart_enabled,
            notify_reaper: NotifyReaper::default(),
        };

        let visible = view.visible_clip_ids();
        if cfg.demo_mode && visible.len() >= 2 {
            view.selected_clip_id = Some(visible[1].clone());
        } else {
            view.selected_clip_id = visible.first().cloned();
        }
        view.rebuild_menus();

        if let Some(actions_path) = cfg.e2e_actions_path {
            let win_handle = window.window_handle();
            view.start_e2e_actions(&actions_path, win_handle, window, cx);
        }

        // Only spawn background clipboard poller in Main window (avoid racing with QuickPaste)
        if !cfg.demo_mode && cfg.mode == WindowMode::Main {
            view.ensure_poller_started(cx);
        }

        view
    }

    fn ensure_poller_started(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.poller_started {
            return;
        }
        self.poller_started = true;
        self.poller_stop.store(false, Ordering::Release);

        if cfg!(target_os = "haiku") && !cfg!(test) {
            let stop = self.poller_stop.clone();
            let store = self.store.clone();
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            self.poller_wake_tx = Some(tx.clone());
            std::thread::spawn(move || {
                use renku_clipboard_sys::ClipboardWatcher;
                let mut watcher = ClipboardWatcher::start();
                let mut last_retry = std::time::Instant::now();
                let mut last_count = clipboard_system_count();
                let mut last_stamp = store.history_stamp();
                while !stop.load(Ordering::Acquire) {
                    if watcher.is_none() && last_retry.elapsed() >= Duration::from_secs(30) {
                        watcher = ClipboardWatcher::start();
                        last_retry = std::time::Instant::now();
                    }
                    let woke = if let Some(ref w) = watcher {
                        w.wait_for_change(2_000)
                    } else {
                        std::thread::sleep(Duration::from_secs(2));
                        false
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let cur_count = clipboard_system_count();
                    let cur_stamp = store.history_stamp();
                    if woke || cur_count != last_count || cur_stamp != last_stamp {
                        last_count = cur_count;
                        last_stamp = cur_stamp;
                        let _ = tx.try_send(());
                    }
                }
            });

            let stop_async = self.poller_stop.clone();
            cx.spawn(async move |this, cx| {
                let rx = Arc::new(std::sync::Mutex::new(rx));
                while !stop_async.load(Ordering::Acquire) {
                    let rx_bg = rx.clone();
                    let signaled = cx
                        .background_executor()
                        .spawn(async move {
                            let guard = rx_bg.lock().ok()?;
                            match guard.recv_timeout(IDLE_DISK_POLL_INTERVAL) {
                                Ok(()) => Some(true),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(false),
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                            }
                        })
                        .await;
                    let Some(has_event) = signaled else {
                        break;
                    };
                    if stop_async.load(Ordering::Acquire) {
                        break;
                    }
                    if this.upgrade().is_none() {
                        stop_async.store(true, Ordering::Release);
                        break;
                    }
                    if has_event {
                        let keep_going = this
                            .update(cx, |v, cx| {
                                if v.mode == WindowMode::Main {
                                    v.poll_system_clipboard(cx);
                                }
                            })
                            .is_ok();
                        if !keep_going {
                            stop_async.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            })
            .detach();
            return;
        }

        // Non-Haiku host (and unit tests): coarse 5s disk-stamp watcher that never
        // wakes the UI thread while idle.
        let store = self.store.clone();
        let stop = self.poller_stop.clone();
        let mut last_seen_stamp = self.last_history_stamp;
        cx.spawn(async move |this, cx| {
            while !stop.load(Ordering::Acquire) {
                cx.background_executor()
                    .timer(IDLE_DISK_POLL_INTERVAL)
                    .await;
                if stop.load(Ordering::Acquire) || this.upgrade().is_none() {
                    break;
                }
                let cur_stamp = store.history_stamp();
                if cur_stamp != last_seen_stamp {
                    last_seen_stamp = cur_stamp;
                    let keep_going = this
                        .update(cx, |v, cx| {
                            if v.mode == WindowMode::Main {
                                v.poll_system_clipboard(cx);
                            }
                        })
                        .is_ok();
                    if !keep_going {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn set_status_toast(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.set_status_toast_with_duration(msg, TOAST_AUTO_DISMISS_DURATION, cx);
    }

    fn set_status_toast_with_duration(
        &mut self,
        msg: impl Into<String>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let seq = self.toast_seq;
        self.status_toast = Some(msg.into());
        self.toast_clear_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |v, cx| {
                if v.toast_seq == seq && v.status_toast.is_some() {
                    v.status_toast = None;
                    v.toast_clear_task = None;
                    cx.notify();
                }
            });
        }));
    }

    fn clear_status_toast(&mut self) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        self.status_toast = None;
        self.toast_clear_task = None;
    }

    fn is_text_input_focused(&self) -> bool {
        if self.mode == WindowMode::QuickPaste {
            return true;
        }
        match self.modal {
            ModalKind::None => self.focus_field == FocusField::Search,
            ModalKind::NewSnippet { .. } => {
                matches!(
                    self.focus_field,
                    FocusField::SnippetTitle | FocusField::SnippetBody
                )
            }
            ModalKind::EditText { .. } => self.focus_field == FocusField::EditClipText,
            ModalKind::AddCollection { .. } => self.focus_field == FocusField::CollectionName,
            ModalKind::ConfirmAction { .. }
            | ModalKind::Privacy
            | ModalKind::Shortcuts
            | ModalKind::About => false,
        }
    }

    fn set_focus_field(&mut self, field: FocusField) {
        self.focus_field = field;
        if self.is_text_input_focused() {
            self.caret_blink.reset();
        } else {
            self.caret_blink.disarm();
        }
    }

    fn has_active_filter(&self) -> bool {
        !self.search_query.is_empty() || self.filter != SidebarFilter::All
    }

    fn reset_search_and_filter(&mut self) {
        self.search_query.clear();
        self.filter = SidebarFilter::All;
        self.feed_scroll_offset = 0;
        self.ensure_valid_selection();
        self.rebuild_menus();
    }

    fn footer_privacy_status(&self) -> (ClipIcon, u32, &'static str) {
        let dark = self.is_dark();
        let ok_green = if dark { 0x4ADE80 } else { 0x2E7D32 };
        let warn_amber = if dark { 0xFBBF24 } else { 0xB45309 };

        if self.ws.privacy.paused {
            (ClipIcon::Pause, warn_amber, "Paused")
        } else if !self.ws.privacy.exclude_passwords {
            (ClipIcon::Lock, warn_amber, "Passwords included")
        } else if self.autostart_enabled {
            (ClipIcon::Check, ok_green, "Background at boot")
        } else {
            (ClipIcon::Check, ok_green, "Passwords excluded")
        }
    }

    fn localize_error(&self, raw: &str) -> String {
        match raw {
            "Not valid JSON" => self.tr("Not valid JSON").to_string(),
            "Decoded bytes are not valid UTF-8" => {
                self.tr("Decoded bytes are not valid UTF-8").to_string()
            }
            "text cannot be empty" => self.tr("Text cannot be empty.").to_string(),
            "cannot edit text of an image clip" => {
                self.tr("Cannot edit text of an image clip.").to_string()
            }
            "collection name cannot be empty" => {
                self.tr("Collection name cannot be empty.").to_string()
            }
            "snippet title cannot be empty" | "snippet body cannot be empty" => {
                self.tr("Title and content are required.").to_string()
            }
            other if other.starts_with("Failed to format JSON") => {
                self.tr("Could not format JSON.").to_string()
            }
            other if other.starts_with("collection '") && other.ends_with("' already exists") => {
                self.tr("A collection with that name already exists.")
                    .to_string()
            }
            other if other.starts_with("maximum of ") => {
                self.tr("Maximum number of collections reached.")
                    .to_string()
            }
            other if other.contains("exceeds") => {
                self.tr("Text exceeds maximum allowed size.").to_string()
            }
            other => self.tr(other).to_string(),
        }
    }

    fn resize_window_for_mode(&self, window: &mut Window, cx: &Context<Self>) {
        let ui_scale = self.ui_scale();
        let (max_w, max_h) = cx
            .primary_display()
            .map(|d| {
                let sz = d.bounds().size;
                (
                    (f32::from(sz.width) - 48.0).max(640.0),
                    (f32::from(sz.height) - 96.0).max(420.0),
                )
            })
            .unwrap_or((1120.0, 680.0));
        let (base_w, base_h) = match self.mode {
            WindowMode::Main => (900.0, 590.0),
            WindowMode::QuickPaste => (780.0, 500.0),
        };
        let win_w = (base_w * ui_scale).round().min(max_w);
        let win_h = (base_h * ui_scale).round().min(max_h);
        window.resize(size(px(win_w), px(win_h)));
        let title = match self.mode {
            WindowMode::Main => self.tr("Clipboard"),
            WindowMode::QuickPaste => self.tr("Quick Paste"),
        };
        window.set_window_title(title);
    }

    fn visible_window_size(&self) -> usize {
        match self.mode {
            WindowMode::Main => FEED_VISIBLE_WINDOW,
            WindowMode::QuickPaste => QUICK_PASTE_VISIBLE_WINDOW,
        }
    }

    fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.catalog.tr(key)
    }

    fn format_age(&self, created_at: u64) -> String {
        let diff = self.now_secs.saturating_sub(created_at);
        if diff < 60 {
            self.tr("Just now").to_string()
        } else if diff < 3600 {
            let n = (diff / 60).to_string();
            self.catalog.tr_fmt("{n}m ago", &[("{n}", &n)])
        } else if diff < 86_400 {
            let n = (diff / 3600).to_string();
            self.catalog.tr_fmt("{n}h ago", &[("{n}", &n)])
        } else {
            let n = (diff / 86_400).to_string();
            self.catalog.tr_fmt("{n}d ago", &[("{n}", &n)])
        }
    }

    fn accent_color(&self) -> u32 {
        if self.is_dark() { 0x4C86BD } else { 0x336698 }
    }

    fn sel_tint_colors(&self) -> (u32, u32) {
        if self.is_dark() {
            (0x233447, 0x8CC0F0)
        } else {
            (0xE4EEF7, 0x26527C)
        }
    }

    fn is_dark(&self) -> bool {
        let bg = self.theme.panel_bg;
        let r = (bg >> 16) & 0xff;
        let g = (bg >> 8) & 0xff;
        let b = bg & 0xff;
        (r * 299 + g * 587 + b * 114) / 1000 < 128
    }

    fn ui_scale(&self) -> f32 {
        (self.theme.plain_font_size / 12.0).clamp(1.0, 2.0)
    }

    fn s(&self, v: f32) -> f32 {
        (v * self.ui_scale()).round()
    }

    fn visible_clip_ids(&self) -> Vec<String> {
        self.ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .map(|c| c.id.clone())
            .collect()
    }

    fn selected_clip(&self) -> Option<&ClipEntry> {
        let id = self.selected_clip_id.as_deref()?;
        self.ws.clips.iter().find(|c| c.id == id)
    }

    fn ensure_valid_selection(&mut self) {
        let ids = self.visible_clip_ids();
        if let Some(ref cur) = self.selected_clip_id
            && let Some(pos) = ids.iter().position(|id| id == cur)
        {
            self.ensure_pos_visible(pos, ids.len());
            return;
        }
        self.selected_clip_id = ids.first().cloned();
        self.feed_scroll_offset = 0;
    }

    fn ensure_pos_visible(&mut self, pos: usize, total: usize) {
        let win = self.visible_window_size();
        if pos < self.feed_scroll_offset {
            self.feed_scroll_offset = pos;
        } else if pos >= self.feed_scroll_offset + win {
            self.feed_scroll_offset = pos + 1 - win;
        }
        let max_off = total.saturating_sub(win);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
    }

    fn prune_image_cache(&mut self) {
        let live: HashSet<String> = self
            .ws
            .clips
            .iter()
            .filter_map(|c| c.image_file.clone())
            .collect();
        let stale: Vec<String> = self
            .image_cache
            .keys()
            .filter(|k| !live.contains(*k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(removed) = self.image_cache.remove(&k) {
                self.evicted_images.push(removed.render_image);
            }
        }
    }

    fn reload_if_changed_on_disk(&mut self) -> bool {
        if self.demo_mode {
            return false;
        }
        let cur_stamp = self.store.history_stamp();
        if cur_stamp == self.last_history_stamp {
            return false;
        }
        if let Ok(fresh) = self.store.load() {
            self.ws = fresh;
            self.last_history_stamp = cur_stamp;
            self.prune_image_cache();
            self.ensure_valid_selection();
            self.rebuild_menus();
            return true;
        }
        false
    }

    fn persist_ws(&mut self) {
        if !self.demo_mode && self.store.save(&self.ws).is_ok() {
            self.last_history_stamp = self.store.history_stamp();
        }
        self.prune_image_cache();
    }

    fn toggle_background_autostart(&mut self, cx: &mut Context<Self>) {
        let next = !self.autostart_enabled;
        if self.demo_mode {
            self.autostart_enabled = next;
            self.rebuild_menus();
            cx.notify();
            return;
        }
        let launch_dir = self.launch_dir.clone();
        let bin = resolve_daemon_binary();
        let data_dir = self.store.data_dir().to_path_buf();
        let manage_proc = cfg!(target_os = "haiku") && !cfg!(test);
        if !manage_proc {
            match set_background_capture_in(&launch_dir, &bin, &data_dir, false, next, false) {
                Ok(msg) => {
                    self.autostart_enabled = is_autostart_enabled_in(&self.launch_dir);
                    let localized = self.tr(&msg).to_string();
                    self.set_status_toast(localized, cx);
                }
                Err(_) => {
                    let localized = self
                        .tr("Could not update background capture setting.")
                        .to_string();
                    self.set_status_toast(localized, cx);
                }
            }
            self.rebuild_menus();
            cx.notify();
            return;
        }
        // Optimistically update checkbox; perform daemon spawn/stop off the UI thread so rendering never freezes.
        self.autostart_enabled = next;
        self.rebuild_menus();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let msg = set_background_capture_in(
                        &launch_dir,
                        &bin,
                        &data_dir,
                        false,
                        next,
                        true,
                    );
                    let actual = is_autostart_enabled_in(&launch_dir);
                    (msg, actual)
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                let (msg, actual) = res;
                v.autostart_enabled = actual;
                match msg {
                    Ok(m) => {
                        let localized = v.tr(&m).to_string();
                        v.set_status_toast(localized, cx);
                    }
                    Err(e) => {
                        let localized = if e.contains("did not stop in time") {
                            v.tr(&e).to_string()
                        } else {
                            v.tr("Could not update background capture setting.")
                                .to_string()
                        };
                        v.set_status_toast(localized, cx);
                    }
                }
                v.rebuild_menus();
                cx.notify();
            });
        })
        .detach();
    }

    fn poll_system_clipboard(&mut self, cx: &mut Context<Self>) {
        self.now_secs = now_unix_secs();
        let reloaded = self.reload_if_changed_on_disk();
        let Some(cur_count) = clipboard_system_count() else {
            if reloaded {
                cx.notify();
            }
            return;
        };
        if self.last_sys_count == Some(cur_count) {
            if reloaded {
                cx.notify();
            }
            return;
        }
        self.last_sys_count = Some(cur_count);
        if self.ws.privacy.paused {
            if reloaded {
                cx.notify();
            }
            return;
        }
        let Some(snap) = clipboard_read() else {
            if reloaded {
                cx.notify();
            }
            return;
        };
        match snap {
            NativeClipboardData::Empty
            | NativeClipboardData::Concealed
            | NativeClipboardData::SelfEcho => {
                self.last_written_hash = None;
            }
            NativeClipboardData::Text { text, source_app } => {
                let h = ClipEntry::text_content_hash(&text);
                if self.last_written_hash.as_deref() == Some(h.as_str()) {
                    // Consume single self-write echo so future copies of same text still promote
                    self.last_written_hash = None;
                    return;
                }
                self.last_written_hash = None;
                let now = self.now_secs;
                let store = self.store.clone();
                if let Ok(RecordOutcome::Recorded(id) | RecordOutcome::Promoted(id)) =
                    store.update_locked(|ws| {
                        store.record_text_in_mem(ws, &text, source_app.as_deref(), false, now)
                    })
                {
                    if let Ok(fresh) = self.store.load() {
                        self.ws = fresh;
                    }
                    self.last_history_stamp = self.store.history_stamp();
                    self.selected_clip_id = Some(id);
                    self.feed_scroll_offset = 0;
                    self.prune_image_cache();
                    self.rebuild_menus();
                    cx.notify();
                    return;
                }
            }
            NativeClipboardData::Png { bytes, source_app } => {
                let h = sha256_hex(&bytes);
                if self.last_written_hash.as_deref() == Some(h.as_str()) {
                    self.last_written_hash = None;
                    return;
                }
                self.last_written_hash = None;
                let now = self.now_secs;
                let store = self.store.clone();
                if let Ok(RecordOutcome::Recorded(id) | RecordOutcome::Promoted(id)) =
                    store.update_locked(|ws| {
                        store.record_png_in_mem(ws, &bytes, None, source_app.as_deref(), false, now)
                    })
                {
                    if let Ok(fresh) = self.store.load() {
                        self.ws = fresh;
                    }
                    self.last_history_stamp = self.store.history_stamp();
                    self.selected_clip_id = Some(id);
                    self.feed_scroll_offset = 0;
                    self.prune_image_cache();
                    self.rebuild_menus();
                    cx.notify();
                    return;
                }
            }
        }
        if reloaded {
            cx.notify();
        }
    }

    fn copy_text_to_system(&mut self, text: &str, plain: bool, cx: &mut Context<Self>) {
        let final_text = if plain {
            apply_transform(text, QuickTransform::StripFormatting)
                .unwrap_or_else(|_| text.to_string())
        } else {
            text.to_string()
        };
        self.last_written_hash = Some(ClipEntry::text_content_hash(&final_text));
        if cfg!(target_os = "haiku") {
            let _ = clipboard_write_text(&final_text);
        } else {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(final_text.clone()));
        }
        self.last_sys_count = clipboard_system_count();
        let (title, toast) = if plain {
            (
                self.tr("Copied plain text").to_string(),
                self.tr("Copied plain text — press Alt+V to paste").to_string(),
            )
        } else {
            (
                self.tr("Copied to clipboard").to_string(),
                self.tr("Copied — press Alt+V to paste").to_string(),
            )
        };
        let paste_hint = self.tr("Press Alt+V to paste").to_string();
        self.notify_reaper
            .notify_copied(&title, Some(&final_text), &paste_hint);
        self.set_status_toast(toast, cx);
    }

    fn copy_clip_by_id(&mut self, id: &str, plain: bool, cx: &mut Context<Self>) {
        let Some(clip) = self.ws.clips.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if clip.kind == ClipKind::Image
            && !plain
            && let Ok(bytes) = self.store.read_image_bytes(&clip)
        {
            self.last_written_hash = Some(sha256_hex(&bytes));
            let _ = clipboard_write_png(&bytes);
            self.last_sys_count = clipboard_system_count();
            let title = self.tr("Copied to clipboard").to_string();
            let paste_hint = self.tr("Press Alt+V to paste").to_string();
            let preview = format!(
                "{} ({}×{})",
                self.tr("Image"),
                clip.image_width.unwrap_or(0),
                clip.image_height.unwrap_or(0)
            );
            self.notify_reaper
                .notify_copied(&title, Some(&preview), &paste_hint);
            let toast = self.tr("Copied — press Alt+V to paste").to_string();
            self.set_status_toast(toast, cx);
            return;
        }
        self.copy_text_to_system(&clip.text, plain, cx);
    }

    fn apply_quick_transform(&mut self, op: QuickTransform, cx: &mut Context<Self>) {
        self.reload_if_changed_on_disk();
        let Some(id) = self.selected_clip_id.clone() else {
            return;
        };
        let Some(clip) = self.ws.clips.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if clip.kind == ClipKind::Image {
            return;
        }
        match apply_transform(&clip.text, op) {
            Ok(transformed) => {
                if transformed.len() > MAX_TEXT_CLIP_BYTES {
                    let msg = self.tr("Transformed text exceeds limit").to_string();
                    self.set_status_toast(msg, cx);
                    return;
                }
                if let Some(target) = self.ws.clips.iter_mut().find(|c| c.id == id)
                    && let Err(e) = target.update_text(transformed.clone())
                {
                    let msg = self.localize_error(&e);
                    self.set_status_toast(msg, cx);
                    return;
                }
                self.persist_ws();
                self.copy_text_to_system(&transformed, false, cx);
                let msg = self.tr("Transformed and copied").to_string();
                self.set_status_toast(msg, cx);
            }
            Err(e) => {
                let msg = self.localize_error(&e);
                self.set_status_toast(msg, cx);
            }
        }
    }

    fn decode_clip_image(&mut self, clip: &ClipEntry) -> Option<Arc<RenderImage>> {
        let file = clip.image_file.as_ref()?;
        self.image_lru_tick = self.image_lru_tick.saturating_add(1);
        let tick = self.image_lru_tick;
        if let Some(hit) = self.image_cache.get_mut(file) {
            hit.last_used = tick;
            return Some(hit.render_image.clone());
        }
        let bytes = self.store.read_image_bytes(clip).ok()?;
        let dyn_img = decode_png_safely(&bytes).ok()?;
        // Downscale to preview size before uploading to GPU atlas (prevents 8K OOM)
        let scaled = dyn_img.thumbnail(520, 300);
        let mut rgba_img = scaled.to_rgba8();
        for px_chunk in rgba_img.as_chunks_mut::<4>().0 {
            px_chunk.swap(0, 2);
        }
        let frame = image::Frame::new(rgba_img);
        let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1)));
        if self.image_cache.len() >= 24
            && let Some(lru_k) = self
                .image_cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            && let Some(evicted) = self.image_cache.remove(&lru_k)
        {
            self.evicted_images.push(evicted.render_image);
        }
        self.image_cache.insert(
            file.clone(),
            CachedPng {
                render_image: render_image.clone(),
                last_used: tick,
            },
        );
        Some(render_image)
    }

    fn rebuild_menus(&mut self) {
        let sel = self.selected_clip();
        let has_sel = sel.is_some();
        let is_text = sel.is_some_and(|c| c.kind != ClipKind::Image);
        let pause_label = if self.ws.privacy.paused {
            self.tr("Resume Capture")
        } else {
            self.tr("Pause Capture")
        };
        let autostart_label = if self.autostart_enabled {
            self.tr("Disable Background Capture at Boot")
        } else {
            self.tr("Enable Background Capture at Boot")
        };

        let file_items = vec![
            MenuItem::action(self.tr("New Snippet…")).with_shortcut("Alt+N"),
            MenuItem::action(self.tr("Add Collection…")).with_shortcut("Alt+L"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Open Quick Paste")).with_shortcut("Alt+Shift+V"),
            MenuItem::action(self.tr("Install Global Shortcut (Alt+Shift+V)")),
            MenuItem::Separator,
            MenuItem::action(self.tr("Quit")).with_shortcut("Alt+Q"),
        ];
        let file_cmds = vec![
            Some(AppCmd::NewSnippet),
            Some(AppCmd::AddCollection),
            None,
            Some(AppCmd::ToggleQuickPasteMode),
            Some(AppCmd::InstallGlobalShortcut),
            None,
            Some(AppCmd::Quit),
        ];

        let edit_items = vec![
            MenuItem::action(self.tr("Copy"))
                .with_shortcut("Alt+C")
                .with_enabled(has_sel),
            MenuItem::action(self.tr("Copy as Plain Text"))
                .with_shortcut("Shift+Enter")
                .with_enabled(is_text),
            MenuItem::action(self.tr("Edit Text…"))
                .with_shortcut("Alt+E")
                .with_enabled(is_text),
            MenuItem::Separator,
            MenuItem::action(self.tr("Pin / Unpin"))
                .with_shortcut("Alt+P")
                .with_enabled(has_sel),
            MenuItem::action(self.tr("Save as Snippet…")).with_enabled(is_text),
            MenuItem::Separator,
            MenuItem::action(self.tr("Delete"))
                .with_shortcut("Del")
                .with_enabled(has_sel),
        ];
        let edit_cmds = vec![
            Some(AppCmd::CopySelected),
            Some(AppCmd::CopySelectedPlain),
            Some(AppCmd::EditSelected),
            None,
            Some(AppCmd::TogglePinSelected),
            Some(AppCmd::SaveSelectedAsSnippet),
            None,
            Some(AppCmd::DeleteSelected),
        ];

        let history_items = vec![
            MenuItem::action(self.tr("All Clips")).with_shortcut("Alt+1"),
            MenuItem::action(self.tr("Pinned")).with_shortcut("Alt+2"),
            MenuItem::action(self.tr("Text")),
            MenuItem::action(self.tr("Images")).with_shortcut("Alt+3"),
            MenuItem::action(self.tr("Links")).with_shortcut("Alt+4"),
            MenuItem::action(self.tr("Code")).with_shortcut("Alt+5"),
            MenuItem::action(self.tr("Colors")).with_shortcut("Alt+6"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Search clipboard history…")).with_shortcut("Alt+F"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Clear Unpinned History")),
        ];
        let history_cmds = vec![
            Some(AppCmd::FilterAll),
            Some(AppCmd::FilterPinned),
            Some(AppCmd::FilterText),
            Some(AppCmd::FilterImages),
            Some(AppCmd::FilterLinks),
            Some(AppCmd::FilterCode),
            Some(AppCmd::FilterColors),
            None,
            Some(AppCmd::FocusSearch),
            None,
            Some(AppCmd::ClearUnpinned),
        ];

        let snippets_items = vec![
            MenuItem::action(self.tr("New Snippet…")).with_shortcut("Alt+N"),
            MenuItem::action(self.tr("Add Collection…")).with_shortcut("Alt+L"),
        ];
        let snippets_cmds = vec![Some(AppCmd::NewSnippet), Some(AppCmd::AddCollection)];

        let privacy_items = vec![
            MenuItem::action(pause_label),
            MenuItem::action(autostart_label),
            MenuItem::action(self.tr("Privacy & Retention")),
            MenuItem::Separator,
            MenuItem::action(self.tr("Clear Unpinned History")),
            MenuItem::action(self.tr("Clear All History…")),
        ];
        let privacy_cmds = vec![
            Some(AppCmd::TogglePause),
            Some(AppCmd::ToggleBackgroundAutostart),
            Some(AppCmd::OpenPrivacyModal),
            None,
            Some(AppCmd::ClearUnpinned),
            Some(AppCmd::ClearAll),
        ];

        let help_items = vec![
            MenuItem::action(self.tr("Keyboard Shortcuts")),
            MenuItem::Separator,
            MenuItem::action(self.tr("About Clipboard")),
        ];
        let help_cmds = vec![
            Some(AppCmd::OpenShortcutsModal),
            None,
            Some(AppCmd::OpenAboutModal),
        ];

        let open_menu = self.menu_state.open_menu;
        self.menu_state = MenuBarState::new(vec![
            TopMenu::new(self.tr("File"), file_items),
            TopMenu::new(self.tr("Edit"), edit_items),
            TopMenu::new(self.tr("History"), history_items),
            TopMenu::new(self.tr("Snippets"), snippets_items),
            TopMenu::new(self.tr("Privacy"), privacy_items),
            TopMenu::new(self.tr("Help"), help_items),
        ]);
        self.menu_state.open_menu = open_menu;
        self.menu_cmds = vec![
            file_cmds,
            edit_cmds,
            history_cmds,
            snippets_cmds,
            privacy_cmds,
            help_cmds,
        ];
    }

    fn close_modal(&mut self) {
        self.modal = ModalKind::None;
        self.set_focus_field(FocusField::None);
    }

    fn dispatch_cmd(
        &mut self,
        cmd: AppCmd,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.menu_state.close();
        self.context_menu = None;
        // Disallow modals in QuickPaste mode so keyboard focus can never get trapped
        if self.mode == WindowMode::QuickPaste
            && matches!(
                cmd,
                AppCmd::NewSnippet
                    | AppCmd::AddCollection
                    | AppCmd::EditSelected
                    | AppCmd::SaveSelectedAsSnippet
                    | AppCmd::OpenPrivacyModal
                    | AppCmd::OpenShortcutsModal
                    | AppCmd::OpenAboutModal
                    | AppCmd::DeleteSelected
                    | AppCmd::ClearUnpinned
                    | AppCmd::ClearAll
            )
        {
            return;
        }
        self.reload_if_changed_on_disk();

        match cmd {
            AppCmd::NewSnippet => {
                let col_id = self
                    .ws
                    .collections
                    .first()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string());
                self.modal = ModalKind::NewSnippet {
                    title: String::new(),
                    body: String::new(),
                    collection_id: col_id,
                    editing_clip_id: None,
                    error: None,
                };
                self.set_focus_field(FocusField::SnippetTitle);
            }
            AppCmd::AddCollection => {
                self.modal = ModalKind::AddCollection {
                    name: String::new(),
                    error: None,
                };
                self.set_focus_field(FocusField::CollectionName);
            }
            AppCmd::ToggleQuickPasteMode => {
                self.close_modal();
                self.mode = match self.mode {
                    WindowMode::Main => WindowMode::QuickPaste,
                    WindowMode::QuickPaste => WindowMode::Main,
                };
                self.feed_scroll_offset = 0;
                self.set_focus_field(if self.mode == WindowMode::QuickPaste {
                    FocusField::Search
                } else {
                    FocusField::None
                });
                if let Some(w) = window {
                    self.resize_window_for_mode(w, cx);
                }
                if self.mode == WindowMode::Main {
                    self.ensure_poller_started(cx);
                }
                self.ensure_valid_selection();
            }
            AppCmd::InstallGlobalShortcut => match install_clipboard_shortcuts() {
                Ok(msgs) => {
                    if let Some(m) = msgs.into_iter().next() {
                        let localized = self.tr(&m).to_string();
                        self.set_status_toast(localized, cx);
                    }
                }
                Err(_) => {
                    let localized = self.tr("Could not install global shortcut").to_string();
                    self.set_status_toast(localized, cx);
                }
            },
            AppCmd::Quit => cx.quit(),
            AppCmd::CopySelected => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, false, cx);
                    if self.mode == WindowMode::QuickPaste {
                        cx.quit();
                        return;
                    }
                }
            }
            AppCmd::CopySelectedPlain => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, true, cx);
                    if self.mode == WindowMode::QuickPaste {
                        cx.quit();
                        return;
                    }
                }
            }
            AppCmd::EditSelected => {
                if let Some(clip) = self.selected_clip().cloned()
                    && clip.kind != ClipKind::Image
                {
                    self.modal = ModalKind::EditText {
                        clip_id: clip.id,
                        text: clip.text,
                        error: None,
                    };
                    self.set_focus_field(FocusField::EditClipText);
                }
            }
            AppCmd::TogglePinSelected => {
                if let Some(id) = self.selected_clip_id.clone()
                    && let Some(c) = self.ws.clips.iter_mut().find(|c| c.id == id)
                {
                    c.pinned = !c.pinned;
                    self.persist_ws();
                }
            }
            AppCmd::SaveSelectedAsSnippet => {
                if let Some(clip) = self.selected_clip().cloned()
                    && clip.kind != ClipKind::Image
                {
                    let col_id = clip.snippet_collection.clone().unwrap_or_else(|| {
                        self.ws
                            .collections
                            .first()
                            .map(|c| c.id.clone())
                            .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string())
                    });
                    let title = clip
                        .snippet_title
                        .clone()
                        .unwrap_or_else(|| clip.preview_title());
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body: clip.text,
                        collection_id: col_id,
                        editing_clip_id: Some(clip.id),
                        error: None,
                    };
                    self.set_focus_field(FocusField::SnippetTitle);
                }
            }
            AppCmd::DeleteSelected => {
                if let Some(clip) = self.selected_clip().cloned() {
                    let title = clip.preview_title();
                    self.clear_status_toast();
                    self.modal = ModalKind::ConfirmAction {
                        action: ConfirmAction::DeleteClip {
                            clip_id: clip.id,
                            title,
                        },
                    };
                    self.set_focus_field(FocusField::None);
                }
            }
            AppCmd::TogglePause => {
                self.ws.privacy.paused = !self.ws.privacy.paused;
                self.persist_ws();
            }
            AppCmd::ClearUnpinned => {
                let count = self
                    .ws
                    .clips
                    .iter()
                    .filter(|c| !c.pinned && !c.is_snippet())
                    .count();
                self.clear_status_toast();
                self.modal = ModalKind::ConfirmAction {
                    action: ConfirmAction::ClearUnpinned { count },
                };
                self.set_focus_field(FocusField::None);
            }
            AppCmd::ClearAll => {
                let count = self.ws.clips.len();
                self.clear_status_toast();
                self.modal = ModalKind::ConfirmAction {
                    action: ConfirmAction::ClearAll { count },
                };
                self.set_focus_field(FocusField::None);
            }
            AppCmd::ToggleBackgroundAutostart => {
                self.toggle_background_autostart(cx);
                return;
            }
            AppCmd::OpenPrivacyModal => {
                if !self.demo_mode {
                    self.autostart_enabled = is_autostart_enabled_in(&self.launch_dir);
                }
                self.modal = ModalKind::Privacy;
                self.set_focus_field(FocusField::None);
            }
            AppCmd::OpenShortcutsModal => {
                self.modal = ModalKind::Shortcuts;
                self.set_focus_field(FocusField::None);
            }
            AppCmd::OpenAboutModal => {
                self.modal = ModalKind::About;
                self.set_focus_field(FocusField::None);
            }
            AppCmd::FocusSearch => {
                self.set_focus_field(FocusField::Search);
            }
            AppCmd::FilterAll => {
                self.filter = SidebarFilter::All;
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterPinned => {
                self.filter = SidebarFilter::Pinned;
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterText => {
                self.filter = SidebarFilter::Kind(ClipKind::Text);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterImages => {
                self.filter = SidebarFilter::Kind(ClipKind::Image);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterLinks => {
                self.filter = SidebarFilter::Kind(ClipKind::Link);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterCode => {
                self.filter = SidebarFilter::Kind(ClipKind::Code);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterColors => {
                self.filter = SidebarFilter::Kind(ClipKind::Color);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
        }
        self.rebuild_menus();
        cx.notify();
    }

    fn execute_confirmed_action(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::DeleteClip { clip_id, .. } => {
                self.ws.clips.retain(|c| c.id != clip_id);
                self.persist_ws();
                self.ensure_valid_selection();
            }
            ConfirmAction::ClearUnpinned { .. } => {
                let _ = if self.demo_mode {
                    self.ws.clips.retain(|c| c.pinned || c.is_snippet());
                    Ok(0)
                } else {
                    self.store.clear_history(&mut self.ws, false)
                };
                self.last_history_stamp = self.store.history_stamp();
                self.prune_image_cache();
                self.ensure_valid_selection();
            }
            ConfirmAction::ClearAll { .. } => {
                let _ = if self.demo_mode {
                    self.ws.clips.clear();
                    Ok(0)
                } else {
                    self.store.clear_history(&mut self.ws, true)
                };
                self.last_history_stamp = self.store.history_stamp();
                self.prune_image_cache();
                self.ensure_valid_selection();
            }
        }
        self.close_modal();
        self.rebuild_menus();
    }

    fn start_e2e_actions(
        &mut self,
        path: &Path,
        win_handle: AnyWindowHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(raw) = read_file_capped(path, 64 * 1024) else {
            return;
        };
        let Ok(text) = String::from_utf8(raw) else {
            return;
        };
        let steps = parse_e2e_actions(&text);
        if steps.is_empty() {
            return;
        }
        let needs_async = steps.iter().any(|s| {
            matches!(s, E2eAction::SleepMs(_) | E2eAction::Marker(_))
                || matches!(s, E2eAction::Cmd(c) if c == "quit")
        });
        if !needs_async {
            for step in steps {
                self.run_e2e_action(step, Some(window), cx);
            }
            return;
        }
        cx.spawn(async move |this, cx| {
            for step in steps {
                match step {
                    E2eAction::SleepMs(ms) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(ms))
                            .await;
                    }
                    other => {
                        let entity_weak = this.clone();
                        let res = cx.update_window(win_handle, |_, window, cx| {
                            if let Some(entity) = entity_weak.upgrade() {
                                entity.update(cx, |v, cx| {
                                    v.run_e2e_action(other, Some(window), cx);
                                });
                                true
                            } else {
                                false
                            }
                        });
                        if !matches!(res, Ok(true)) {
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    fn format_e2e_marker(&self) -> String {
        let mode_str = match self.mode {
            WindowMode::Main => "main",
            WindowMode::QuickPaste => "quick_paste",
        };
        let modal_str = match &self.modal {
            ModalKind::None => "none",
            ModalKind::NewSnippet {
                editing_clip_id: Some(_),
                ..
            } => "save_as_snippet",
            ModalKind::NewSnippet {
                editing_clip_id: None,
                ..
            } => "new_snippet",
            ModalKind::EditText { .. } => "edit_text",
            ModalKind::AddCollection { .. } => "add_collection",
            ModalKind::ConfirmAction {
                action: ConfirmAction::DeleteClip { .. },
            } => "confirm_delete",
            ModalKind::ConfirmAction {
                action: ConfirmAction::ClearUnpinned { .. },
            } => "confirm_clear_unpinned",
            ModalKind::ConfirmAction {
                action: ConfirmAction::ClearAll { .. },
            } => "confirm_clear_all",
            ModalKind::Privacy => "privacy",
            ModalKind::Shortcuts => "shortcuts",
            ModalKind::About => "about",
        };
        let visible = self.visible_clip_ids().len();
        let snippets = self.ws.clips.iter().filter(|c| c.is_snippet()).count();
        let selected = self.selected_clip_id.as_deref().unwrap_or("");
        format!(
            "mode={mode_str}\nmodal={modal_str}\nclips={}\nvisible={visible}\npinned={}\nsnippets={snippets}\ncollections={}\nselected={selected}\nsearch={}\nexclude_passwords={}\nretention_days={}\npaused={}\npoller={}\nautostart={}\n",
            self.ws.clips.len(),
            self.ws.count_pinned(),
            self.ws.collections.len(),
            sanitize_display_text(&self.search_query, false),
            self.ws.privacy.exclude_passwords,
            self.ws.privacy.retention_days,
            self.ws.privacy.paused,
            self.poller_started,
            self.autostart_enabled,
        )
    }

    fn run_e2e_action(
        &mut self,
        action: E2eAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match action {
            E2eAction::SleepMs(_) => {}
            E2eAction::ClearField => {
                self.clear_focused_field();
                cx.notify();
            }
            E2eAction::TypeText(t) => {
                self.insert_text_into_focused_field(&t);
                cx.notify();
            }
            E2eAction::Key(k) => {
                let mut mods = gpui::Modifiers::default();
                let mut key_name = k.as_str();
                if let Some(rest) = key_name.strip_prefix("shift+") {
                    mods.shift = true;
                    key_name = rest;
                }
                if let Some(rest) = key_name.strip_prefix("alt+") {
                    #[cfg(target_os = "haiku")]
                    {
                        mods.platform = true;
                    }
                    #[cfg(not(target_os = "haiku"))]
                    {
                        mods.alt = true;
                    }
                    key_name = rest;
                }
                if let Some(rest) = key_name.strip_prefix("ctrl+") {
                    mods.control = true;
                    key_name = rest;
                }
                let key_char = if key_name.len() == 1 {
                    Some(key_name.to_string())
                } else {
                    None
                };
                let ev = KeyDownEvent {
                    keystroke: gpui::Keystroke {
                        modifiers: mods,
                        key: key_name.to_string(),
                        key_char,
                    },
                    is_held: false,
                    prefer_character_input: false,
                };
                self.handle_key_down_inner(&ev, window, cx);
            }
            E2eAction::Marker(path) => {
                let content = self.format_e2e_marker();
                let _ = write_e2e_marker(Path::new(&path), &content);
            }
            E2eAction::Cmd(raw_cmd) => {
                let cmd = raw_cmd.trim();
                match cmd {
                    "open-new-snippet" => {
                        let col_id = self
                            .ws
                            .collections
                            .first()
                            .map(|c| c.id.clone())
                            .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string());
                        self.modal = ModalKind::NewSnippet {
                            title: "Build & Verify".to_string(),
                            body: "cargo test --locked --workspace".to_string(),
                            collection_id: col_id,
                            editing_clip_id: None,
                            error: None,
                        };
                        self.set_focus_field(FocusField::SnippetTitle);
                        self.rebuild_menus();
                        cx.notify();
                    }
                    "new-snippet" => self.dispatch_cmd(AppCmd::NewSnippet, window, cx),
                    "save-as-snippet" => {
                        self.dispatch_cmd(AppCmd::SaveSelectedAsSnippet, window, cx);
                    }
                    "add-collection" => self.dispatch_cmd(AppCmd::AddCollection, window, cx),
                    "edit" => self.dispatch_cmd(AppCmd::EditSelected, window, cx),
                    "delete" => self.dispatch_cmd(AppCmd::DeleteSelected, window, cx),
                    "clear-unpinned" => self.dispatch_cmd(AppCmd::ClearUnpinned, window, cx),
                    "clear-all" => self.dispatch_cmd(AppCmd::ClearAll, window, cx),
                    "confirm" => {
                        self.submit_modal();
                        self.rebuild_menus();
                        cx.notify();
                    }
                    "cancel" | "close-modal" => {
                        self.close_modal();
                        self.rebuild_menus();
                        cx.notify();
                    }
                    "pin" => self.dispatch_cmd(AppCmd::TogglePinSelected, window, cx),
                    "copy" => self.dispatch_cmd(AppCmd::CopySelected, window, cx),
                    "copy-plain" => self.dispatch_cmd(AppCmd::CopySelectedPlain, window, cx),
                    "pause" => self.dispatch_cmd(AppCmd::TogglePause, window, cx),
                    "privacy" | "open-privacy" => {
                        self.dispatch_cmd(AppCmd::OpenPrivacyModal, window, cx);
                    }
                    "toggle-exclude-passwords" => {
                        self.ws.privacy.exclude_passwords = !self.ws.privacy.exclude_passwords;
                        self.persist_ws();
                        cx.notify();
                    }
                    "toggle-autostart" => {
                        self.toggle_background_autostart(cx);
                    }
                    "focus-search" => self.dispatch_cmd(AppCmd::FocusSearch, window, cx),
                    "clear-search" => {
                        self.search_query.clear();
                        self.feed_scroll_offset = 0;
                        self.ensure_valid_selection();
                        self.rebuild_menus();
                        cx.notify();
                    }
                    "switch-quick-paste" | "quick-paste" | "open-full-window" => {
                        self.dispatch_cmd(AppCmd::ToggleQuickPasteMode, window, cx);
                    }
                    "quit" => self.dispatch_cmd(AppCmd::Quit, window, cx),
                    other => {
                        if let Some(kind) = other
                            .strip_prefix("filter:")
                            .or_else(|| other.strip_prefix("filter "))
                        {
                            self.filter = match kind.trim() {
                                "pinned" => SidebarFilter::Pinned,
                                "images" => SidebarFilter::Kind(ClipKind::Image),
                                "links" => SidebarFilter::Kind(ClipKind::Link),
                                "code" => SidebarFilter::Kind(ClipKind::Code),
                                "colors" => SidebarFilter::Kind(ClipKind::Color),
                                "snippets" => SidebarFilter::SnippetsAll,
                                _ => SidebarFilter::All,
                            };
                            self.feed_scroll_offset = 0;
                            self.ensure_valid_selection();
                            self.rebuild_menus();
                            cx.notify();
                        } else if let Some(idx_s) = other
                            .strip_prefix("select-index:")
                            .or_else(|| other.strip_prefix("select "))
                            && let Ok(idx) = idx_s.trim().parse::<usize>()
                        {
                            let ids = self.visible_clip_ids();
                            if let Some(id) = ids.get(idx) {
                                self.selected_clip_id = Some(id.clone());
                                self.ensure_pos_visible(idx, ids.len());
                                self.rebuild_menus();
                                cx.notify();
                            }
                        } else if let Some(q) = other.strip_prefix("search ") {
                            self.set_focus_field(FocusField::Search);
                            self.search_query =
                                sanitize_display_text(prefix_utf8_bytes(q, MAX_SEARCH_BYTES), false);
                            self.feed_scroll_offset = 0;
                            self.ensure_valid_selection();
                            self.rebuild_menus();
                            cx.notify();
                        } else if let Some(op_name) = other.strip_prefix("transform ")
                            && let Some(op) = QuickTransform::from_cli_name(op_name.trim())
                        {
                            self.apply_quick_transform(op, cx);
                            cx.notify();
                        } else if let Some(days_s) = other.strip_prefix("retention ")
                            && let Ok(days) = days_s.trim().parse::<u32>()
                            && matches!(days, 7 | 30 | 90)
                        {
                            self.ws.privacy.retention_days = days;
                            self.persist_ws();
                            cx.notify();
                        } else if let Some(col_arg) = other.strip_prefix("select-collection ") {
                            let target_id = if let Ok(idx) = col_arg.trim().parse::<usize>() {
                                self.ws.collections.get(idx).map(|c| c.id.clone())
                            } else {
                                self.ws
                                    .collections
                                    .iter()
                                    .find(|c| {
                                        c.id == col_arg.trim()
                                            || c.name.eq_ignore_ascii_case(col_arg.trim())
                                    })
                                    .map(|c| c.id.clone())
                            };
                            if let Some(cid) = target_id
                                && let ModalKind::NewSnippet { collection_id, .. } = &mut self.modal
                            {
                                *collection_id = cid;
                                cx.notify();
                            }
                        }
                    }
                }
            }
        }
    }

    fn read_clipboard_text(&self, cx: &Context<Self>) -> Option<String> {
        #[cfg(target_os = "haiku")]
        {
            if let Some(NativeClipboardData::Text { text, .. }) = clipboard_read() {
                return Some(text);
            }
        }
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    fn append_sanitized_bounded(target: &mut String, raw: &str, max_bytes: usize, multiline: bool) {
        let remaining = max_bytes.saturating_sub(target.len());
        if remaining == 0 {
            return;
        }
        let clean = sanitize_display_text(prefix_utf8_bytes(raw, remaining), multiline);
        let bounded = prefix_utf8_bytes(&clean, remaining);
        target.push_str(bounded);
    }

    fn insert_text_into_focused_field(&mut self, raw: &str) -> bool {
        if self.modal != ModalKind::None {
            match (&mut self.modal, self.focus_field) {
                (ModalKind::NewSnippet { title, .. }, FocusField::SnippetTitle) => {
                    Self::append_sanitized_bounded(title, raw, MAX_SNIPPET_TITLE_BYTES, false);
                    return true;
                }
                (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                    Self::append_sanitized_bounded(body, raw, MAX_TEXT_CLIP_BYTES, true);
                    return true;
                }
                (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                    Self::append_sanitized_bounded(text, raw, MAX_TEXT_CLIP_BYTES, true);
                    return true;
                }
                (ModalKind::AddCollection { name, .. }, FocusField::CollectionName) => {
                    Self::append_sanitized_bounded(name, raw, MAX_COLLECTION_NAME_BYTES, false);
                    return true;
                }
                _ => return false,
            }
        }
        if self.focus_field == FocusField::Search || self.mode == WindowMode::QuickPaste {
            Self::append_sanitized_bounded(&mut self.search_query, raw, MAX_SEARCH_BYTES, false);
            self.feed_scroll_offset = 0;
            self.ensure_valid_selection();
            return true;
        }
        false
    }

    fn paste_into_focused_field(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(raw) = self.read_clipboard_text(cx) else {
            return false;
        };
        self.insert_text_into_focused_field(&raw)
    }

    fn clear_focused_field(&mut self) {
        if self.modal != ModalKind::None {
            match (&mut self.modal, self.focus_field) {
                (ModalKind::NewSnippet { title, .. }, FocusField::SnippetTitle) => title.clear(),
                (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => body.clear(),
                (ModalKind::EditText { text, .. }, FocusField::EditClipText) => text.clear(),
                (ModalKind::AddCollection { name, .. }, FocusField::CollectionName) => name.clear(),
                _ => {}
            }
        } else if self.focus_field == FocusField::Search || self.mode == WindowMode::QuickPaste {
            self.search_query.clear();
            self.feed_scroll_offset = 0;
            self.ensure_valid_selection();
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let ids = self.visible_clip_ids();
        if ids.is_empty() {
            self.selected_clip_id = None;
            return;
        }
        let cur = self
            .selected_clip_id
            .as_deref()
            .and_then(|id| ids.iter().position(|x| x == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, (ids.len() - 1) as isize) as usize;
        self.selected_clip_id = Some(ids[next].clone());
        self.ensure_pos_visible(next, ids.len());
    }

    fn submit_modal(&mut self) {
        self.reload_if_changed_on_disk();
        match self.modal.clone() {
            ModalKind::NewSnippet {
                title,
                body,
                collection_id,
                editing_clip_id,
                ..
            } => {
                let clean_title = sanitize_display_text(title.trim(), false);
                if clean_title.is_empty() || body.trim().is_empty() {
                    let msg = self.tr("Title and content are required.").to_string();
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some(msg),
                    };
                    return;
                }
                if body.len() > MAX_TEXT_CLIP_BYTES {
                    let msg = self
                        .tr("Snippet exceeds maximum allowed size.")
                        .to_string();
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some(msg),
                    };
                    return;
                }
                if let Some(edit_id) = editing_clip_id.clone()
                    && let Some(existing) = self.ws.clips.iter_mut().find(|c| c.id == edit_id)
                {
                    existing.snippet_title = Some(clean_title);
                    existing.snippet_collection = Some(collection_id.clone());
                    existing.pinned = true;
                    if let Err(e) = existing.update_text(body.clone()) {
                        let msg = self.localize_error(&e);
                        self.modal = ModalKind::NewSnippet {
                            title,
                            body,
                            collection_id,
                            editing_clip_id,
                            error: Some(msg),
                        };
                        return;
                    }
                    self.persist_ws();
                    self.close_modal();
                    return;
                }
                let res = if self.demo_mode {
                    ClipEntry::new_snippet(
                        clean_title,
                        body.clone(),
                        collection_id.clone(),
                        now_unix_secs(),
                    )
                    .map(|snip| {
                        let id = snip.id.clone();
                        self.ws.clips.retain(|c| c.id != id);
                        self.ws.clips.insert(0, snip);
                        id
                    })
                } else {
                    self.store
                        .add_snippet(
                            &mut self.ws,
                            clean_title,
                            body.clone(),
                            collection_id.clone(),
                            now_unix_secs(),
                        )
                        .map(|s| {
                            self.last_history_stamp = self.store.history_stamp();
                            s.id
                        })
                };
                match res {
                    Ok(id) => {
                        self.selected_clip_id = Some(id);
                        self.close_modal();
                    }
                    Err(e) => {
                        let msg = self.localize_error(&e);
                        self.modal = ModalKind::NewSnippet {
                            title,
                            body,
                            collection_id,
                            editing_clip_id,
                            error: Some(msg),
                        };
                    }
                }
            }
            ModalKind::EditText { clip_id, text, .. } => {
                if text.trim().is_empty() {
                    let msg = self.tr("Text cannot be empty.").to_string();
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some(msg),
                    };
                    return;
                }
                if text.len() > MAX_TEXT_CLIP_BYTES {
                    let msg = self.tr("Text exceeds maximum allowed size.").to_string();
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some(msg),
                    };
                    return;
                }
                if let Some(c) = self.ws.clips.iter_mut().find(|c| c.id == clip_id)
                    && let Err(e) = c.update_text(text.clone())
                {
                    let msg = self.localize_error(&e);
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some(msg),
                    };
                    return;
                }
                self.persist_ws();
                self.close_modal();
            }
            ModalKind::AddCollection { name, .. } => {
                let res = if self.demo_mode {
                    let clean = sanitize_display_text(name.trim(), false);
                    if clean.is_empty() {
                        Err("collection name cannot be empty".to_string())
                    } else {
                        self.ws
                            .collections
                            .push(renku_clipboard_core::model::SnippetCollection {
                                id: format!("col-demo-{}", self.ws.collections.len()),
                                name: clean,
                                color_hex: "#22A055".to_string(),
                            });
                        Ok(())
                    }
                } else {
                    self.store.add_collection(&mut self.ws, &name).map(|_| {
                        self.last_history_stamp = self.store.history_stamp();
                    })
                };
                match res {
                    Ok(()) => self.close_modal(),
                    Err(e) => {
                        let msg = self.localize_error(&e);
                        self.modal = ModalKind::AddCollection {
                            name,
                            error: Some(msg),
                        };
                    }
                }
            }
            ModalKind::ConfirmAction { action } => {
                self.execute_confirmed_action(action);
            }
            ModalKind::Privacy | ModalKind::Shortcuts | ModalKind::About | ModalKind::None => {
                self.close_modal();
            }
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        self.handle_key_down_inner(event, Some(w), cx);
    }

    fn handle_key_down_inner(
        &mut self,
        event: &KeyDownEvent,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        #[cfg(target_os = "haiku")]
        let accel = mods.platform || mods.control;
        #[cfg(not(target_os = "haiku"))]
        let accel = mods.alt || mods.control || mods.platform;

        if key == "escape" {
            if self.menu_state.open_menu.is_some() {
                self.menu_state.close();
                cx.notify();
                return;
            }
            if self.context_menu.is_some() {
                self.context_menu = None;
                cx.notify();
                return;
            }
            if self.modal != ModalKind::None {
                self.close_modal();
                cx.notify();
                return;
            }
            if self.mode == WindowMode::QuickPaste {
                cx.quit();
                return;
            }
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
                cx.notify();
                return;
            }
            if self.focus_field == FocusField::Search {
                self.set_focus_field(FocusField::None);
                cx.notify();
                return;
            }
        }

        // Active modal text input (all global shortcuts are guarded while a modal is open)
        if self.modal != ModalKind::None {
            if accel && !mods.shift && key.eq_ignore_ascii_case("v") {
                if self.paste_into_focused_field(cx) {
                    self.caret_blink.reset();
                    cx.notify();
                }
                return;
            }
            if key == "enter" && mods.shift {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.push('\n');
                        self.caret_blink.reset();
                        cx.notify();
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.push('\n');
                        self.caret_blink.reset();
                        cx.notify();
                    }
                    _ => {}
                }
                return;
            }
            if key == "enter" {
                self.submit_modal();
                self.rebuild_menus();
                cx.notify();
                return;
            }
            if key == "tab" {
                if matches!(self.modal, ModalKind::NewSnippet { .. }) {
                    let next = match self.focus_field {
                        FocusField::SnippetTitle => FocusField::SnippetBody,
                        _ => FocusField::SnippetTitle,
                    };
                    self.set_focus_field(next);
                    cx.notify();
                }
                return;
            }
            if key == "backspace" {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { title, .. }, FocusField::SnippetTitle) => {
                        title.pop();
                    }
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.pop();
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.pop();
                    }
                    (ModalKind::AddCollection { name, .. }, FocusField::CollectionName) => {
                        name.pop();
                    }
                    _ => {}
                }
                self.caret_blink.reset();
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
                && self.insert_text_into_focused_field(ch)
            {
                self.caret_blink.reset();
                cx.notify();
            }
            return;
        }

        let in_search = self.focus_field == FocusField::Search || self.mode == WindowMode::QuickPaste;

        // App shortcuts: inspect physical `key` first so Alt+C/N/P work on option-char keymaps.
        // Guard Alt+C/N/L/E/P/1..6 while typing in Search or QuickPaste.
        if accel {
            let k = key.to_ascii_lowercase();
            if k == "v" && mods.shift {
                self.dispatch_cmd(AppCmd::ToggleQuickPasteMode, window, cx);
                return;
            }
            if k == "v" && !mods.shift {
                if in_search && self.paste_into_focused_field(cx) {
                    self.caret_blink.reset();
                    cx.notify();
                }
                return;
            }
            match k.as_str() {
                "q" => return self.dispatch_cmd(AppCmd::Quit, window, cx),
                "f" => return self.dispatch_cmd(AppCmd::FocusSearch, window, cx),
                "n" if !in_search => return self.dispatch_cmd(AppCmd::NewSnippet, window, cx),
                "l" if !in_search => return self.dispatch_cmd(AppCmd::AddCollection, window, cx),
                "c" if !in_search => return self.dispatch_cmd(AppCmd::CopySelected, window, cx),
                "e" if !in_search => return self.dispatch_cmd(AppCmd::EditSelected, window, cx),
                "p" if !in_search => {
                    return self.dispatch_cmd(AppCmd::TogglePinSelected, window, cx);
                }
                "1" if !in_search => return self.dispatch_cmd(AppCmd::FilterAll, window, cx),
                "2" if !in_search => return self.dispatch_cmd(AppCmd::FilterPinned, window, cx),
                "3" if !in_search => return self.dispatch_cmd(AppCmd::FilterImages, window, cx),
                "4" if !in_search => return self.dispatch_cmd(AppCmd::FilterLinks, window, cx),
                "5" if !in_search => return self.dispatch_cmd(AppCmd::FilterCode, window, cx),
                "6" if !in_search => return self.dispatch_cmd(AppCmd::FilterColors, window, cx),
                _ => return,
            }
        }

        match key {
            "up" => {
                self.move_selection(-1);
                cx.notify();
                return;
            }
            "down" => {
                self.move_selection(1);
                cx.notify();
                return;
            }
            "enter" => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, mods.shift, cx);
                    if self.mode == WindowMode::QuickPaste {
                        cx.quit();
                        return;
                    }
                    cx.notify();
                }
                return;
            }
            "delete" if !in_search => {
                self.dispatch_cmd(AppCmd::DeleteSelected, window, cx);
                return;
            }
            _ => {}
        }

        // 1..9 instant pick when search is empty and search field is not actively typed into
        // (in QuickPaste, digits quick-pick whenever search is empty; in Main, whenever Search is unfocused)
        let allow_digit_pick = if self.mode == WindowMode::QuickPaste {
            self.search_query.is_empty()
        } else {
            self.focus_field == FocusField::None && self.search_query.is_empty()
        };
        if allow_digit_pick
            && !accel
            && let Some(digit) = event
                .keystroke
                .key_char
                .as_deref()
                .and_then(|c| c.chars().next())
                .filter(|c| ('1'..='9').contains(c))
        {
            let idx = (digit as u8 - b'1') as usize;
            let ids = self.visible_clip_ids();
            if let Some(id) = ids.get(self.feed_scroll_offset + idx).cloned() {
                self.selected_clip_id = Some(id.clone());
                self.copy_clip_by_id(&id, mods.shift, cx);
                if self.mode == WindowMode::QuickPaste {
                    cx.quit();
                    return;
                }
                cx.notify();
                return;
            }
        }

        // Search input typing
        if in_search {
            if key == "backspace" {
                self.search_query.pop();
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
                self.caret_blink.reset();
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
                && self.insert_text_into_focused_field(ch)
            {
                self.caret_blink.reset();
                cx.notify();
            }
        }
    }

    fn clip_kind_meta(&self, kind: ClipKind) -> (ClipIcon, &'static str) {
        match kind {
            ClipKind::Text => (ClipIcon::Text, "Plain Text"),
            ClipKind::Image => (ClipIcon::Image, "PNG Image"),
            ClipKind::Link => (ClipIcon::Link, "Web Link"),
            ClipKind::Code => (ClipIcon::Code, "Source Code"),
            ClipKind::Color => (ClipIcon::Color, "Color Swatch"),
        }
    }

    fn render_caret_bar(&self, font_size: f32, color: u32, visible: bool) -> Div {
        let mut bar = div()
            .flex_shrink_0()
            .w(px(1.5))
            .h(px(font_size + 2.0));
        if visible {
            bar = bar.bg(rgb(color));
        }
        bar
    }

    #[allow(clippy::too_many_arguments)]
    fn render_single_line_input(
        &self,
        text: &str,
        placeholder: Option<&str>,
        focused: bool,
        font_size: f32,
        fg: u32,
        muted: u32,
    ) -> Div {
        let caret_visible = focused && self.caret_blink.is_visible();
        let mut row = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden();

        if text.is_empty() {
            if focused {
                row = row.child(self.render_caret_bar(font_size, fg, caret_visible).mr(px(2.0)));
            }
            if let Some(ph) = placeholder {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(font_size))
                        .text_color(rgb(muted))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(SharedString::from(ph.to_string())),
                );
            } else if !focused {
                row = row.child(
                    div()
                        .text_size(px(font_size))
                        .text_color(rgb(fg))
                        .child(" "),
                );
            }
        } else {
            row = row.child(
                div()
                    .text_size(px(font_size))
                    .text_color(rgb(fg))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(SharedString::from(text.to_string())),
            );
            if focused {
                row = row.child(self.render_caret_bar(font_size, fg, caret_visible).ml(px(1.0)));
            }
        }
        row
    }

    fn render_multiline_input(
        &self,
        text: &str,
        focused: bool,
        font_size: f32,
        fg: u32,
    ) -> Div {
        let caret_visible = focused && self.caret_blink.is_visible();
        if text.is_empty() {
            let mut row = div().w_full().flex().flex_row().items_center();
            if focused {
                row = row.child(self.render_caret_bar(font_size, fg, caret_visible));
            } else {
                row = row.child(
                    div()
                        .text_size(px(font_size))
                        .text_color(rgb(fg))
                        .child(" "),
                );
            }
            return row;
        }

        let lines: Vec<&str> = text.split('\n').collect();
        let last_idx = lines.len().saturating_sub(1);
        let mut col = div().w_full().flex().flex_col().gap(px(2.0));
        for (i, line) in lines.into_iter().enumerate() {
            if i == last_idx {
                let mut row = div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden();
                if !line.is_empty() {
                    row = row.child(
                        div()
                            .text_size(px(font_size))
                            .text_color(rgb(fg))
                            .child(SharedString::from(line.to_string())),
                    );
                }
                if focused {
                    let caret = if line.is_empty() {
                        self.render_caret_bar(font_size, fg, caret_visible)
                    } else {
                        self.render_caret_bar(font_size, fg, caret_visible).ml(px(1.0))
                    };
                    row = row.child(caret);
                } else if line.is_empty() {
                    row = row.child(
                        div()
                            .text_size(px(font_size))
                            .text_color(rgb(fg))
                            .child(" "),
                    );
                }
                col = col.child(row);
            } else {
                col = col.child(
                    div()
                        .w_full()
                        .text_size(px(font_size))
                        .text_color(rgb(fg))
                        .child(SharedString::from(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line.to_string()
                        })),
                );
            }
        }
        col
    }

    fn clip_row_title(&self, clip: &ClipEntry, is_quick_paste: bool, has_scrollbar: bool) -> String {
        let (_icon, kind_key) = self.clip_kind_meta(clip.kind);
        let raw_title = if let Some(ref title) = clip.snippet_title {
            sanitize_display_text(title, false)
        } else if clip.kind == ClipKind::Image {
            format!(
                "{} ({}×{})",
                self.tr("Image"),
                clip.image_width.unwrap_or(0),
                clip.image_height.unwrap_or(0)
            )
        } else {
            sanitize_display_text(prefix_utf8_bytes(&clip.text, 256), false)
        };
        let max_chars = if is_quick_paste {
            if has_scrollbar { 28 } else { 30 }
        } else if has_scrollbar {
            32
        } else {
            36
        };
        let title_str = truncate_chars(raw_title.trim(), max_chars);
        if title_str.is_empty() {
            self.tr(kind_key).to_string()
        } else {
            title_str
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_clip_row(
        &mut self,
        abs_idx: usize,
        clip: &ClipEntry,
        is_sel: bool,
        quick_idx: usize,
        is_quick_paste: bool,
        has_scrollbar: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let dark = self.is_dark();
        let fg = self.theme.panel_text;
        let bg = if dark { 0x1D1F24 } else { 0xFFFFFF };
        let muted = lerp_rgb(fg, bg, 0.48);
        let accent = self.accent_color();
        let (sel_bg, sel_fg) = self.sel_tint_colors();
        let hover_bg = if dark { 0x252932 } else { 0xF3F5F8 };
        let keycap_bg = if is_sel {
            accent
        } else if dark {
            0x292D36
        } else {
            0xFFFFFF
        };
        let keycap_border = if is_sel {
            accent
        } else if dark {
            0x3B404D
        } else {
            0xD6DAE2
        };
        let keycap_fg = if is_sel { 0xFFFFFF } else { muted };

        let (icon, kind_key) = self.clip_kind_meta(clip.kind);
        let title_display = self.clip_row_title(clip, is_quick_paste, has_scrollbar);

        let age = self.format_age(clip.created_at);
        let subtitle = format!("{}  ·  {}", self.tr(kind_key), age);

        let id_click = clip.id.clone();
        let id_ctx = clip.id.clone();

        let keycap = div()
            .w(px(self.s(22.0)))
            .h(px(self.s(22.0)))
            .flex_shrink_0()
            .rounded(px(6.0))
            .bg(rgb(keycap_bg))
            .border_1()
            .border_color(rgb(keycap_border))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(self.s(11.0)))
            .text_color(rgb(keycap_fg))
            .child(SharedString::from(format!("{}", quick_idx + 1)));

        let leading_badge: AnyElement = if clip.kind == ClipKind::Color
            && let Some(parsed) = parse_color(&clip.text)
        {
            let swatch =
                ((parsed.r as u32) << 16) | ((parsed.g as u32) << 8) | (parsed.b as u32);
            div()
                .w(px(self.s(12.0)))
                .h(px(self.s(12.0)))
                .flex_shrink_0()
                .rounded(px(3.0))
                .bg(rgb(swatch))
                .border_1()
                .border_color(rgb(if dark { 0x4A505E } else { 0xC6CBD4 }))
                .into_any_element()
        } else {
            img(clip_icon_image(icon, 13, if is_sel { sel_fg } else { muted }))
                .w(px(self.s(13.0)))
                .h(px(self.s(13.0)))
                .flex_shrink_0()
                .into_any_element()
        };

        let mut row = div()
            .id(("clip-row", abs_idx))
            .relative()
            .w_full()
            .flex()
            .items_center()
            .gap(px(self.s(10.0)))
            .pl(px(self.s(10.0)))
            .pr(px(self.s(10.0)))
            .py(px(self.s(7.0)))
            .rounded(px(8.0))
            .bg(rgb(if is_sel { sel_bg } else { bg }))
            .hover(move |s| {
                if is_sel {
                    s
                } else {
                    s.bg(rgb(hover_bg))
                }
            })
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, ev: &MouseDownEvent, _w, cx| {
                    v.selected_clip_id = Some(id_click.clone());
                    v.context_menu = None;
                    if ev.click_count >= 2 {
                        v.copy_clip_by_id(&id_click, ev.modifiers.shift, cx);
                        if is_quick_paste {
                            cx.quit();
                            return;
                        }
                    }
                    cx.notify();
                }),
            );

        if !is_quick_paste {
            row = row.on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, ev: &MouseDownEvent, _w, cx| {
                    v.selected_clip_id = Some(id_ctx.clone());
                    v.menu_state.close();
                    v.context_menu = Some(ContextMenuState {
                        x: f32::from(ev.position.x),
                        y: f32::from(ev.position.y),
                        clip_id: id_ctx.clone(),
                    });
                    cx.notify();
                }),
            );
        }

        if is_sel {
            row = row.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(self.s(6.0)))
                    .bottom(px(self.s(6.0)))
                    .w(px(3.0))
                    .rounded(px(2.0))
                    .bg(rgb(accent)),
            );
        }

        let mut meta_row = div()
            .flex()
            .items_center()
            .gap(px(self.s(6.0)))
            .text_size(px(self.s(11.0)))
            .text_color(rgb(muted))
            .whitespace_nowrap()
            .overflow_hidden()
            .child(SharedString::from(subtitle));

        if clip.pinned {
            meta_row = meta_row.child(
                img(clip_icon_image(ClipIcon::Pin, 10, accent))
                    .w(px(self.s(10.0)))
                    .h(px(self.s(10.0)))
                    .flex_shrink_0(),
            );
        }

        row.child(keycap).child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(self.s(2.0)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(self.s(6.0)))
                        .min_w_0()
                        .child(leading_badge)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(self.s(12.5)))
                                .text_color(rgb(if is_sel { sel_fg } else { fg }))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(SharedString::from(title_display)),
                        ),
                )
                .child(meta_row),
        )
    }

    fn render_preview_pane(&mut self, is_quick_paste: bool, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1D1F24 } else { 0xFFFFFF };
        let card_bg = if dark { 0x242832 } else { 0xF6F7F9 };
        let pill_bg = if dark { 0x2B303B } else { 0xFFFFFF };
        let border = if dark { 0x343946 } else { 0xE2E5EC };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.48);
        let accent = self.accent_color();
        let danger = if dark { 0xF87171 } else { 0xC62828 };

        let Some(clip) = self.selected_clip().cloned() else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(self.s(24.0)))
                .bg(rgb(bg))
                .child(
                    div()
                        .text_size(px(self.s(13.0)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(
                            self.tr("Select a clip to preview details and quick transforms.")
                                .to_string(),
                        )),
                );
        };

        let (kind_icon, kind_key) = self.clip_kind_meta(clip.kind);
        let heading = if let Some(ref title) = clip.snippet_title {
            sanitize_display_text(title, false)
        } else {
            self.tr(kind_key).to_string()
        };
        let age = self.format_age(clip.created_at);
        let detail_meta = if clip.kind == ClipKind::Image {
            format!(
                "{}×{}  ·  {}",
                clip.image_width.unwrap_or(0),
                clip.image_height.unwrap_or(0),
                age
            )
        } else {
            let chars = clip.text.chars().count();
            let lines = clip.text.lines().count().max(1);
            let line_lbl = if lines == 1 {
                self.tr("line")
            } else {
                self.tr("lines")
            };
            format!("{chars} {}  ·  {lines} {line_lbl}  ·  {age}", self.tr("characters"))
        };

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(10.0)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(7.0)))
                    .min_w_0()
                    .child(
                        img(clip_icon_image(kind_icon, 14, accent))
                            .w(px(self.s(14.0)))
                            .h(px(self.s(14.0)))
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(self.s(13.0)))
                            .text_color(rgb(fg))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(SharedString::from(truncate_chars(&heading, 48))),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .whitespace_nowrap()
                    .child(SharedString::from(detail_meta)),
            );

        // Spacious expanding preview card matching Mock-up #2
        let preview_content: AnyElement = if clip.kind == ClipKind::Image {
            if let Some(img_handle) = self.decode_clip_image(&clip) {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(self.s(8.0)))
                    .child(
                        img(ImageSource::Render(img_handle))
                            .max_w(px(self.s(380.0)))
                            .max_h(px(self.s(210.0))),
                    )
                    .into_any_element()
            } else {
                div()
                    .text_size(px(self.s(12.5)))
                    .text_color(rgb(muted))
                    .child(SharedString::from(self.tr("PNG Image").to_string()))
                    .into_any_element()
            }
        } else if clip.kind == ClipKind::Color
            && let Some(parsed) = parse_color(&clip.text)
        {
            let swatch = parsed.rgb_u32;
            let hex_val = parsed.hex;
            let rgb_val = parsed.rgb_label;
            let hsl_val = parsed.hsl_label;
            let hex_c = hex_val.clone();
            let rgb_c = rgb_val.clone();
            let hsl_c = hsl_val.clone();

            let mut swatch_col = div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(self.s(12.0)))
                .child(
                    div()
                        .w_full()
                        .h(px(self.s(110.0)))
                        .rounded(px(8.0))
                        .bg(rgb(swatch))
                        .border_1()
                        .border_color(rgb(border)),
                );

            let chips = [
                ("color-hex", self.tr("Copy HEX"), hex_val, hex_c),
                ("color-rgb", self.tr("Copy RGB"), rgb_val, rgb_c),
                ("color-hsl", self.tr("Copy HSL"), hsl_val, hsl_c),
            ];
            let mut chip_row = div().flex().flex_wrap().gap(px(self.s(8.0)));
            for (id, label, value, copy_val) in chips {
                chip_row = chip_row.child(
                    div()
                        .id(id)
                        .flex()
                        .items_center()
                        .gap(px(self.s(6.0)))
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(pill_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(11.5)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, _ev, _w, cx| {
                                v.copy_text_to_system(&copy_val, false, cx);
                                if is_quick_paste {
                                    cx.quit();
                                    return;
                                }
                                cx.notify();
                            }),
                        )
                        .child(SharedString::from(format!("{label}: {value}"))),
                );
            }
            swatch_col = swatch_col.child(chip_row);
            swatch_col.into_any_element()
        } else if clip.kind == ClipKind::Code {
            let safe = sanitize_display_text(
                prefix_utf8_bytes(&clip.text, MAX_DISPLAY_SANITIZE_BYTES),
                true,
            );
            let max_lines = if is_quick_paste { 12 } else { 14 };
            let mut code_lines = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(self.s(3.0)));
            for (ln_idx, line) in safe.lines().take(max_lines).enumerate() {
                let line_clean = truncate_chars(line, 92);
                code_lines = code_lines.child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(self.s(10.0)))
                        .child(
                            div()
                                .w(px(self.s(22.0)))
                                .flex_shrink_0()
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(muted))
                                .child(SharedString::from(format!("{:>2}", ln_idx + 1))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(SharedString::from(line_clean)),
                        ),
                );
            }
            code_lines.into_any_element()
        } else {
            let safe = sanitize_display_text(
                prefix_utf8_bytes(&clip.text, MAX_DISPLAY_SANITIZE_BYTES),
                true,
            );
            let shown = truncate_chars(&safe, if is_quick_paste { 700 } else { 900 });
            div()
                .w_full()
                .text_size(px(self.s(13.0)))
                .text_color(rgb(if clip.kind == ClipKind::Link {
                    accent
                } else {
                    fg
                }))
                .child(SharedString::from(shown))
                .into_any_element()
        };

        let preview_card = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .p(px(self.s(14.0)))
            .rounded(px(10.0))
            .bg(rgb(card_bg))
            .border_1()
            .border_color(rgb(border))
            .overflow_hidden()
            .child(preview_content);

        let mut pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(self.s(10.0)))
            .p(px(self.s(14.0)))
            .bg(rgb(bg))
            .child(header)
            .child(preview_card);

        // Compact Quick Transforms pills in Main mode (for non-image clips)
        if !is_quick_paste && clip.kind != ClipKind::Image {
            let ops = [
                (QuickTransform::TrimWhitespace, "Trim Whitespace"),
                (QuickTransform::Uppercase, "UPPERCASE"),
                (QuickTransform::Lowercase, "lowercase"),
                (QuickTransform::FormatJson, "Format JSON"),
                (QuickTransform::UrlDecode, "URL Decode"),
                (QuickTransform::OneLine, "One Line"),
            ];
            let mut tx_bar = div().flex().flex_wrap().items_center().gap(px(self.s(6.0)));
            for (i, (op, lbl)) in ops.into_iter().enumerate() {
                tx_bar = tx_bar.child(
                    div()
                        .id(("tx-pill", i))
                        .px(px(self.s(8.0)))
                        .py(px(self.s(3.0)))
                        .rounded(px(5.0))
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(11.0)))
                        .text_color(rgb(muted))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, _ev, _w, cx| {
                                v.apply_quick_transform(op, cx);
                                cx.notify();
                            }),
                        )
                        .child(SharedString::from(self.tr(lbl).to_string())),
                );
            }
            pane = pane.child(tx_bar);
        }

        // Bottom primary action bar matching Mock-up #2
        let pin_label = if clip.pinned {
            self.tr("Unpin")
        } else {
            self.tr("Pin")
        };

        let mut left_actions = div().flex().items_center().gap(px(self.s(8.0))).child(
            div()
                .id("btn-copy")
                .flex()
                .items_center()
                .gap(px(self.s(5.0)))
                .px(px(self.s(14.0)))
                .py(px(self.s(6.0)))
                .rounded(px(6.0))
                .bg(rgb(accent))
                .text_size(px(self.s(12.0)))
                .text_color(rgb(0xFFFFFF))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _ev, w, cx| {
                        v.dispatch_cmd(AppCmd::CopySelected, Some(w), cx);
                    }),
                )
                .child(SharedString::from(self.tr("Copy").to_string())),
        );

        if clip.kind != ClipKind::Image {
            left_actions = left_actions.child(
                div()
                    .id("btn-copy-plain")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, w, cx| {
                            v.dispatch_cmd(AppCmd::CopySelectedPlain, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Copy Plain").to_string())),
            );
        }

        left_actions = left_actions.child(
            div()
                .id("btn-pin")
                .flex()
                .items_center()
                .gap(px(self.s(4.0)))
                .px(px(self.s(10.0)))
                .py(px(self.s(6.0)))
                .rounded(px(6.0))
                .bg(rgb(pill_bg))
                .border_1()
                .border_color(rgb(border))
                .text_size(px(self.s(12.0)))
                .text_color(rgb(fg))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _ev, w, cx| {
                        v.dispatch_cmd(AppCmd::TogglePinSelected, Some(w), cx);
                    }),
                )
                .child(
                    img(clip_icon_image(
                        ClipIcon::Pin,
                        11,
                        if clip.pinned { accent } else { muted },
                    ))
                    .w(px(self.s(11.0)))
                    .h(px(self.s(11.0))),
                )
                .child(SharedString::from(pin_label.to_string())),
        );

        let mut right_actions = div().flex().items_center().gap(px(self.s(6.0)));
        if is_quick_paste {
            right_actions = right_actions.child(
                div()
                    .id("btn-open-full")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(muted))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, w, cx| {
                            v.dispatch_cmd(AppCmd::ToggleQuickPasteMode, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Open Full Window").to_string())),
            );
        } else {
            if clip.kind != ClipKind::Image {
                right_actions = right_actions.child(
                    div()
                        .id("btn-edit")
                        .px(px(self.s(9.0)))
                        .py(px(self.s(6.0)))
                        .rounded(px(6.0))
                        .bg(rgb(pill_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(11.5)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, w, cx| {
                                v.dispatch_cmd(AppCmd::EditSelected, Some(w), cx);
                            }),
                        )
                        .child(SharedString::from(self.tr("Edit Text").to_string())),
                );
                if clip.snippet_title.is_none() {
                    right_actions = right_actions.child(
                        div()
                            .id("btn-snippet")
                            .px(px(self.s(9.0)))
                            .py(px(self.s(6.0)))
                            .rounded(px(6.0))
                            .bg(rgb(pill_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, w, cx| {
                                    v.dispatch_cmd(AppCmd::SaveSelectedAsSnippet, Some(w), cx);
                                }),
                            )
                            .child(SharedString::from(self.tr("Snippet").to_string())),
                    );
                }
            }
            right_actions = right_actions.child(
                div()
                    .id("btn-delete")
                    .px(px(self.s(9.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(danger))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, w, cx| {
                            v.dispatch_cmd(AppCmd::DeleteSelected, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Delete").to_string())),
            );
        }

        let action_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(8.0)))
            .child(left_actions)
            .child(right_actions);

        pane.child(action_bar)
    }

    fn render_two_pane(
        &mut self,
        is_quick_paste: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1D1F24 } else { 0xFFFFFF };
        let chrome_bg = if dark { 0x22252C } else { 0xF5F7FA };
        let pill_bg = if dark { 0x2B303B } else { 0xFFFFFF };
        let border = if dark { 0x333742 } else { 0xE2E5EC };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.48);
        let accent = self.accent_color();
        let (sel_bg, tab_sel_fg) = self.sel_tint_colors();

        // 1. Frameless Spotlight Search Header (Mock-up #2)
        let search_focused = is_quick_paste || self.focus_field == FocusField::Search;
        let clean_query = sanitize_display_text(&self.search_query, false);
        let search_content = self.render_single_line_input(
            &clean_query,
            Some(self.tr("Search clipboard & snippets…")),
            search_focused,
            self.s(14.5),
            fg,
            muted,
        );

        let mut search_box = div()
            .id("tb-search")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(self.s(10.0)))
            .py(px(self.s(2.0)))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, _ev, _w, cx| {
                    v.set_focus_field(FocusField::Search);
                    cx.notify();
                }),
            )
            .child(
                img(clip_icon_image(
                    ClipIcon::Search,
                    16,
                    if search_focused { accent } else { muted },
                ))
                .w(px(self.s(16.0)))
                .h(px(self.s(16.0)))
                .flex_shrink_0(),
            )
            .child(search_content);

        if !self.search_query.is_empty() {
            search_box = search_box.child(
                div()
                    .id("tb-search-clear")
                    .px(px(self.s(6.0)))
                    .py(px(self.s(2.0)))
                    .rounded(px(4.0))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(muted))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.search_query.clear();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.caret_blink.reset();
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child("×"),
            );
        }

        let mut search_header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(12.0)))
            .px(px(self.s(16.0)))
            .py(px(self.s(10.0)))
            .bg(rgb(chrome_bg))
            .border_b_1()
            .border_color(rgb(border))
            .child(search_box);

        if !is_quick_paste {
            let pause_lbl = if self.ws.privacy.paused {
                self.tr("Resume")
            } else {
                self.tr("Pause")
            };
            let pause_icon = if self.ws.privacy.paused {
                ClipIcon::Play
            } else {
                ClipIcon::Pause
            };
            search_header = search_header.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(8.0)))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("tb-pause")
                            .flex()
                            .items_center()
                            .gap(px(self.s(5.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(pill_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, w, cx| {
                                    v.dispatch_cmd(AppCmd::TogglePause, Some(w), cx);
                                }),
                            )
                            .child(
                                img(clip_icon_image(pause_icon, 12, fg))
                                    .w(px(self.s(12.0)))
                                    .h(px(self.s(12.0))),
                            )
                            .child(SharedString::from(pause_lbl.to_string())),
                    )
                    .child(
                        div()
                            .id("tb-new-snippet")
                            .px(px(self.s(12.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(accent))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(0xFFFFFF))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, w, cx| {
                                    v.dispatch_cmd(AppCmd::NewSnippet, Some(w), cx);
                                }),
                            )
                            .child(SharedString::from(self.tr("+ New Snippet").to_string())),
                    ),
            );
        }

        // 2. Clean Horizontal Underline Tab Bar (Mock-up #2)
        let tabs: Vec<(SidebarFilter, &str)> = if is_quick_paste {
            vec![
                (SidebarFilter::All, self.tr("All")),
                (SidebarFilter::Pinned, self.tr("Pinned")),
                (SidebarFilter::Kind(ClipKind::Image), self.tr("Images")),
                (SidebarFilter::Kind(ClipKind::Code), self.tr("Code")),
                (SidebarFilter::Kind(ClipKind::Color), self.tr("Colors")),
                (SidebarFilter::SnippetsAll, self.tr("Snippets")),
            ]
        } else {
            vec![
                (SidebarFilter::All, self.tr("All")),
                (SidebarFilter::Pinned, self.tr("Pinned")),
                (SidebarFilter::Kind(ClipKind::Text), self.tr("Text")),
                (SidebarFilter::Kind(ClipKind::Image), self.tr("Images")),
                (SidebarFilter::Kind(ClipKind::Link), self.tr("Links")),
                (SidebarFilter::Kind(ClipKind::Code), self.tr("Code")),
                (SidebarFilter::Kind(ClipKind::Color), self.tr("Colors")),
                (SidebarFilter::SnippetsAll, self.tr("Snippets")),
            ]
        };

        let in_snippets_tab = matches!(
            self.filter,
            SidebarFilter::SnippetsAll | SidebarFilter::Collection(_)
        );

        let mut tab_bar = div()
            .flex()
            .items_center()
            .gap(px(self.s(4.0)))
            .px(px(self.s(12.0)))
            .bg(rgb(bg))
            .border_b_1()
            .border_color(rgb(border));

        for (i, (filt, lbl)) in tabs.into_iter().enumerate() {
            let active = if filt == SidebarFilter::SnippetsAll {
                in_snippets_tab
            } else {
                self.filter == filt
            };
            tab_bar = tab_bar.child(
                div()
                    .id(("filter-tab", i))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(self.s(6.0)))
                    .px(px(self.s(6.0)))
                    .pt(px(self.s(8.0)))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .px(px(self.s(2.0)))
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(if active { tab_sel_fg } else { muted }))
                            .whitespace_nowrap()
                            .child(SharedString::from(lbl.to_string())),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(2.5))
                            .rounded(px(1.5))
                            .bg(rgb(if active { accent } else { bg })),
                    ),
            );
        }

        // Optional inline collection pill sub-bar when on Snippets tab in Main mode
        let collection_bar: Option<Div> = if !is_quick_paste && in_snippets_tab {
            let mut bar = div()
                .flex()
                .items_center()
                .gap(px(self.s(6.0)))
                .px(px(self.s(16.0)))
                .py(px(self.s(6.0)))
                .bg(rgb(chrome_bg))
                .border_b_1()
                .border_color(rgb(border));

            let all_snip_active = self.filter == SidebarFilter::SnippetsAll;
            bar = bar.child(
                div()
                    .id("col-pill-all")
                    .px(px(self.s(9.0)))
                    .py(px(self.s(3.0)))
                    .rounded(px(12.0))
                    .bg(rgb(if all_snip_active { sel_bg } else { pill_bg }))
                    .border_1()
                    .border_color(rgb(if all_snip_active { accent } else { border }))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(if all_snip_active { tab_sel_fg } else { fg }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.filter = SidebarFilter::SnippetsAll;
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            cx.notify();
                        }),
                    )
                    .child(SharedString::from(self.tr("All Snippets").to_string())),
            );

            let cols = self.ws.collections.clone();
            for (ci, col) in cols.into_iter().enumerate() {
                let col_filt = SidebarFilter::Collection(col.id.clone());
                let active = self.filter == col_filt;
                let col_name = sanitize_display_text(&col.name, false);
                let col_label = self.tr(&col_name).to_string();
                bar = bar.child(
                    div()
                        .id(("col-pill", ci))
                        .px(px(self.s(9.0)))
                        .py(px(self.s(3.0)))
                        .rounded(px(12.0))
                        .bg(rgb(if active { sel_bg } else { pill_bg }))
                        .border_1()
                        .border_color(rgb(if active { accent } else { border }))
                        .text_size(px(self.s(11.5)))
                        .text_color(rgb(if active { tab_sel_fg } else { fg }))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, _ev, _w, cx| {
                                v.filter = col_filt.clone();
                                v.feed_scroll_offset = 0;
                                v.ensure_valid_selection();
                                cx.notify();
                            }),
                        )
                        .child(SharedString::from(col_label)),
                );
            }

            bar = bar.child(
                div()
                    .id("col-pill-add")
                    .px(px(self.s(8.0)))
                    .py(px(self.s(3.0)))
                    .rounded(px(12.0))
                    .bg(rgb(pill_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(accent))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, w, cx| {
                            v.dispatch_cmd(AppCmd::AddCollection, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("+ Add Collection").to_string())),
            );
            Some(bar)
        } else {
            None
        };

        // 3. Padded Inset Left List + Native Haiku Scrollbar when overflowed
        let visible_cap = self.visible_window_size();
        let all_clips: Vec<ClipEntry> = self
            .ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .cloned()
            .collect();
        let total = all_clips.len();
        let has_scrollbar = total > visible_cap;
        let max_off = total.saturating_sub(visible_cap);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
        self.feed_scrollbar.update_bounds(total, visible_cap);
        self.feed_scrollbar.offset = self.feed_scroll_offset;
        self.feed_scrollbar.clamp();

        let start = self.feed_scroll_offset;
        let end = (start + visible_cap).min(total);
        let sel_id = self.selected_clip_id.clone();

        let list_w = if is_quick_paste { 330.0 } else { 360.0 };
        let mut left_rows = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(self.s(3.0)))
            .p(px(self.s(10.0)))
            .overflow_hidden();

        if total == 0 {
            let filtered = self.has_active_filter();
            let headline = if filtered {
                self.tr("No clips match your filter.")
            } else {
                self.tr("No clips yet.")
            };
            let mut empty_col = div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(self.s(8.0)))
                .p(px(self.s(16.0)))
                .child(
                    div()
                        .text_size(px(self.s(13.0)))
                        .text_color(rgb(fg))
                        .child(SharedString::from(headline.to_string())),
                );

            if filtered {
                let clear_lbl = if !self.search_query.is_empty() && self.filter == SidebarFilter::All
                {
                    self.tr("Clear Search")
                } else {
                    self.tr("Show All Clips")
                };
                empty_col = empty_col.child(
                    div()
                        .id("empty-clear-filter")
                        .mt(px(self.s(4.0)))
                        .px(px(self.s(12.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(accent))
                        .text_size(px(self.s(12.0)))
                        .text_color(rgb(0xFFFFFF))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.reset_search_and_filter();
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(SharedString::from(clear_lbl.to_string())),
                );
            } else {
                empty_col = empty_col.child(
                    div()
                        .text_size(px(self.s(11.5)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(
                            self.tr(
                                "Copy text, links, code, colors, or images to build your clipboard history.",
                            )
                            .to_string(),
                        )),
                );
            }
            left_rows = left_rows.child(empty_col);
        } else {
            for (idx, clip) in all_clips[start..end].iter().enumerate() {
                let abs_idx = start + idx;
                let is_sel = sel_id.as_deref() == Some(clip.id.as_str());
                let row = self.render_clip_row(
                    abs_idx,
                    clip,
                    is_sel,
                    idx,
                    is_quick_paste,
                    has_scrollbar,
                    cx,
                );
                left_rows = left_rows.child(row);
            }
        }

        let mut left_list = div()
            .id("clip-list-scroll")
            .w(px(self.s(list_w)))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .flex()
            .flex_row()
            .bg(rgb(bg))
            .border_r_1()
            .border_color(rgb(border))
            .overflow_hidden()
            .on_scroll(cx.listener(move |v, ev: &ScrollEvent, _w, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(pt) => -pt.y,
                    ScrollDelta::Pixels(pt) => -f32::from(pt.y) / 36.0,
                };
                if dy.is_finite() && dy.abs() > 0.05 {
                    let step = if dy > 0.0 { 1isize } else { -1isize };
                    let cap = v.visible_window_size();
                    let count = v.visible_clip_ids().len();
                    v.feed_scrollbar.update_bounds(count, cap);
                    v.feed_scrollbar.offset = v.feed_scroll_offset;
                    v.feed_scrollbar.scroll_by(step);
                    v.feed_scroll_offset = v.feed_scrollbar.offset;
                    cx.notify();
                }
            }))
            .child(left_rows);

        if has_scrollbar {
            let overhead = if is_quick_paste {
                self.s(114.0)
            } else if collection_bar.is_some() {
                self.s(174.0)
            } else {
                self.s(140.0)
            };
            let list_h = (f32::from(window.bounds().size.height) - overhead).max(self.s(180.0));
            let m = self.theme.metrics();
            let arrow_count = if self.theme.double_arrows { 4.0 } else { 2.0 };
            let track_h = (list_h - arrow_count * m.scrollbar_breadth).max(m.min_knob_size);
            let (_, _, travel) = self.feed_scrollbar.thumb_geometry(
                track_h,
                self.theme.proportional_scrollbar,
                m.min_knob_size,
            );
            self.feed_scrollbar_travel_px = travel;

            let ent_step = cx.entity().clone();
            let ent_page = cx.entity().clone();
            let ent_thumb = cx.entity().clone();
            let scrollbar = renku_vertical_scrollbar(
                &self.theme,
                &self.feed_scrollbar,
                list_h,
                move |delta, _w, cx| {
                    ent_step.update(cx, |v, cx| {
                        v.feed_scrollbar.scroll_by(delta);
                        v.feed_scroll_offset = v.feed_scrollbar.offset;
                        cx.notify();
                    });
                },
                move |delta, _w, cx| {
                    ent_page.update(cx, |v, cx| {
                        v.feed_scrollbar.scroll_by(delta);
                        v.feed_scroll_offset = v.feed_scrollbar.offset;
                        cx.notify();
                    });
                },
                move |ev, _w, cx| {
                    ent_thumb.update(cx, |v, cx| {
                        v.feed_scrollbar.begin_drag(f32::from(ev.position.y));
                        cx.stop_propagation();
                        cx.notify();
                    });
                },
            );
            left_list = left_list.child(scrollbar);
        }

        // 4. Right Preview Pane
        let right_preview = self.render_preview_pane(is_quick_paste, cx);

        // 5. Clean Bottom Footer Bar (keyboard + Alt+V paste hint + truthful Privacy status)
        let hint_key = if is_quick_paste {
            "Up/Down Select  ·  1-6 / Enter Copy  ·  Alt+V Paste  ·  Esc Close"
        } else {
            "Up/Down Select  ·  1-7 / Enter Copy  ·  Alt+V Paste  ·  Alt+Shift+V Quick Paste"
        };
        let (priv_icon, priv_color, priv_key) = self.footer_privacy_status();
        let priv_label = self.tr(priv_key);

        let mut priv_pill = div()
            .id("footer-privacy")
            .flex()
            .items_center()
            .gap(px(self.s(5.0)))
            .flex_shrink_0()
            .text_size(px(self.s(11.0)))
            .text_color(rgb(muted))
            .child(
                img(clip_icon_image(priv_icon, 12, priv_color))
                    .w(px(self.s(12.0)))
                    .h(px(self.s(12.0)))
                    .flex_shrink_0(),
            )
            .child(SharedString::from(priv_label.to_string()));

        if !is_quick_paste {
            priv_pill = priv_pill.cursor_pointer().on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, _ev, w, cx| {
                    v.dispatch_cmd(AppCmd::OpenPrivacyModal, Some(w), cx);
                }),
            );
        }

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(12.0)))
            .px(px(self.s(16.0)))
            .py(px(self.s(7.0)))
            .bg(rgb(chrome_bg))
            .border_t_1()
            .border_color(rgb(border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(SharedString::from(self.tr(hint_key).to_string())),
            )
            .child(priv_pill);

        let mut shell = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .child(search_header)
            .child(tab_bar);

        if let Some(col_bar) = collection_bar {
            shell = shell.child(col_bar);
        }

        shell
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(left_list)
                    .child(right_preview),
            )
            .child(footer)
    }

    fn render_modal(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.modal == ModalKind::None {
            return None;
        }
        let dark = self.is_dark();
        let card_bg = if dark { 0x24272E } else { 0xFFFFFF };
        let input_bg = if dark { 0x1A1C21 } else { 0xF8F9FB };
        let border = if dark { 0x3D424D } else { 0xD2D6DC };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, card_bg, 0.45);
        let accent = self.accent_color();

        let card: Div = match self.modal.clone() {
            ModalKind::NewSnippet {
                title,
                body,
                collection_id,
                editing_clip_id,
                error,
            } => {
                let disp_title = sanitize_display_text(prefix_utf8_bytes(&title, 256), false);
                let disp_body = truncate_chars(
                    &sanitize_display_text(prefix_utf8_bytes(&body, 4096), true),
                    600,
                );
                let title_focused = self.focus_field == FocusField::SnippetTitle;
                let body_focused = self.focus_field == FocusField::SnippetBody;
                let modal_title = if editing_clip_id.is_some() {
                    self.tr("Save as Snippet")
                } else {
                    self.tr("New Snippet")
                };

                let mut col_chips = div().flex().flex_wrap().gap(px(self.s(6.0)));
                let sel_bg = if dark { 0x273954 } else { 0xE6F0FF };
                let sel_fg = if dark { 0x9BC3FF } else { 0x1B63D8 };
                for (idx, col) in self.ws.collections.clone().into_iter().enumerate() {
                    let active = col.id == collection_id;
                    let col_id_click = col.id.clone();
                    let dot_col = col.color_u32();
                    let display_name = self.tr(&col.name).to_string();
                    col_chips = col_chips.child(
                        div()
                            .id(("mod-snip-col", idx))
                            .flex()
                            .items_center()
                            .gap(px(self.s(6.0)))
                            .px(px(self.s(9.0)))
                            .py(px(self.s(4.0)))
                            .rounded(px(6.0))
                            .bg(rgb(if active { sel_bg } else { input_bg }))
                            .border_1()
                            .border_color(rgb(if active { accent } else { border }))
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(if active { sel_fg } else { fg }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |v, _ev, _w, cx| {
                                    if let ModalKind::NewSnippet {
                                        collection_id: ref mut cid,
                                        ..
                                    } = v.modal
                                    {
                                        *cid = col_id_click.clone();
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(self.s(7.0)))
                                    .h(px(self.s(7.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(dot_col)),
                            )
                            .child(SharedString::from(display_name)),
                    );
                }

                let mut inner = div()
                    .w(px(self.s(440.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(modal_title.to_string())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Snippet Title").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .id("mod-snip-title")
                                    .flex()
                                    .items_center()
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(7.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(if title_focused { accent } else { border }))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.set_focus_field(FocusField::SnippetTitle);
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(self.render_single_line_input(
                                        &disp_title,
                                        Some(self.tr("Snippet Title")),
                                        title_focused,
                                        self.s(12.5),
                                        fg,
                                        muted,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(self.tr("Collection").to_string())),
                            )
                            .child(col_chips),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Snippet Content").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .id("mod-snip-body")
                                    .min_h(px(self.s(76.0)))
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(7.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(if body_focused { accent } else { border }))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.set_focus_field(FocusField::SnippetBody);
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(self.render_multiline_input(
                                        &disp_body,
                                        body_focused,
                                        self.s(12.5),
                                        fg,
                                    )),
                            ),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-save")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        v.rebuild_menus();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Save").to_string())),
                        ),
                )
            }
            ModalKind::EditText { text, error, .. } => {
                let disp_text = truncate_chars(
                    &sanitize_display_text(prefix_utf8_bytes(&text, 4096), true),
                    800,
                );
                let focused = self.focus_field == FocusField::EditClipText;
                let mut inner = div()
                    .w(px(self.s(440.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr("Edit Clip Text").to_string())),
                    )
                    .child(
                        div()
                            .id("mod-edit-text")
                            .min_h(px(self.s(96.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(8.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(if focused { accent } else { border }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.set_focus_field(FocusField::EditClipText);
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(self.render_multiline_input(
                                &disp_text,
                                focused,
                                self.s(12.5),
                                fg,
                            )),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-edit-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-edit-save")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Apply").to_string())),
                        ),
                )
            }
            ModalKind::AddCollection { name, error } => {
                let disp_name = sanitize_display_text(prefix_utf8_bytes(&name, 128), false);
                let focused = self.focus_field == FocusField::CollectionName;
                let mut inner = div()
                    .w(px(self.s(380.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr("Add Collection").to_string())),
                    )
                    .child(
                        div()
                            .id("mod-col-name")
                            .flex()
                            .items_center()
                            .px(px(self.s(10.0)))
                            .py(px(self.s(7.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(if focused { accent } else { border }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.set_focus_field(FocusField::CollectionName);
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(self.render_single_line_input(
                                &disp_name,
                                Some(self.tr("Collection Name")),
                                focused,
                                self.s(12.5),
                                fg,
                                muted,
                            )),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-col-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-col-create")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Create").to_string())),
                        ),
                )
            }
            ModalKind::ConfirmAction { action } => {
                let (title_key, body_key, confirm_key, subject) = match &action {
                    ConfirmAction::DeleteClip { title, .. } => (
                        "Delete Clip?",
                        "This clip will be permanently removed.",
                        "Delete",
                        Some(sanitize_display_text(title, false)),
                    ),
                    ConfirmAction::ClearUnpinned { count } => (
                        "Clear Unpinned History?",
                        "All unpinned clips will be permanently removed. Pinned items and snippets will be kept.",
                        "Clear",
                        Some(format!(
                            "{count} {}",
                            if *count == 1 {
                                self.tr("item")
                            } else {
                                self.tr("items")
                            }
                        )),
                    ),
                    ConfirmAction::ClearAll { count } => (
                        "Clear All History?",
                        "All clips, including pinned items and snippets, will be permanently removed.",
                        "Clear",
                        Some(format!(
                            "{count} {}",
                            if *count == 1 {
                                self.tr("item")
                            } else {
                                self.tr("items")
                            }
                        )),
                    ),
                };
                let mut inner = div()
                    .w(px(self.s(410.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(10.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr(title_key).to_string())),
                    );
                if let Some(subj) = subject {
                    inner = inner.child(
                        div()
                            .px(px(self.s(10.0)))
                            .py(px(self.s(6.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(truncate_chars(&subj, 72))),
                    );
                }
                inner
                    .child(
                        div()
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr(body_key).to_string())),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(self.s(8.0)))
                            .pt(px(self.s(4.0)))
                            .child(
                                div()
                                    .id("mod-confirm-cancel")
                                    .px(px(self.s(12.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.close_modal();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr("Cancel").to_string())),
                            )
                            .child(
                                div()
                                    .id("mod-confirm-ok")
                                    .px(px(self.s(14.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(0xD9383A))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.submit_modal();
                                            v.rebuild_menus();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr(confirm_key).to_string())),
                            ),
                    )
            }
            ModalKind::Privacy => {
                let excl = self.ws.privacy.exclude_passwords;
                let autostart = self.autostart_enabled;
                let days = self.ws.privacy.retention_days;
                let seg_track_bg = if dark { 0x1A1C21 } else { 0xF3F4F6 };
                let mut ret_row = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .p(px(2.0))
                    .rounded(px(7.0))
                    .bg(rgb(seg_track_bg))
                    .border_1()
                    .border_color(rgb(border));
                for (d, lbl_key) in [(7u32, "7 days"), (30, "30 days"), (90, "90 days")] {
                    let active = days == d;
                    ret_row = ret_row.child(
                        div()
                            .id(("ret-days", d as usize))
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .py(px(self.s(6.0)))
                            .rounded(px(5.0))
                            .bg(rgb(if active { accent } else { seg_track_bg }))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |v, _ev, _w, cx| {
                                    v.ws.privacy.retention_days = d;
                                    v.persist_ws();
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(SharedString::from(self.tr(lbl_key).to_string())),
                    );
                }

                let render_checkbox = |checked: bool| {
                    let mut box_el = div()
                        .flex_shrink_0()
                        .mt(px(self.s(2.0)))
                        .w(px(self.s(16.0)))
                        .h(px(self.s(16.0)))
                        .rounded(px(4.0))
                        .bg(rgb(if checked { accent } else { card_bg }))
                        .border_1()
                        .border_color(rgb(if checked { accent } else { border }))
                        .flex()
                        .items_center()
                        .justify_center();
                    if checked {
                        box_el = box_el.child(
                            img(clip_icon_image(ClipIcon::Check, 12, 0xFFFFFF))
                                .w(px(self.s(11.0)))
                                .h(px(self.s(11.0))),
                        );
                    }
                    box_el
                };

                div()
                    .w(px(self.s(480.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(20.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(3.0)))
                            .child(
                                div()
                                    .text_size(px(self.s(15.5)))
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(
                                        self.tr("Privacy & Retention").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Control how Clipboard captures and stores history.")
                                            .to_string(),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("priv-toggle-pw")
                            .flex()
                            .items_start()
                            .gap(px(self.s(10.0)))
                            .p(px(self.s(11.0)))
                            .rounded(px(7.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.ws.privacy.exclude_passwords =
                                        !v.ws.privacy.exclude_passwords;
                                    v.persist_ws();
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(render_checkbox(excl))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(self.s(2.0)))
                                    .child(
                                        div()
                                            .text_size(px(self.s(12.5)))
                                            .text_color(rgb(fg))
                                            .child(SharedString::from(
                                                self.tr("Exclude passwords and secrets automatically")
                                                    .to_string(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(self.s(11.0)))
                                            .text_color(rgb(muted))
                                            .child(SharedString::from(
                                                self.tr(
                                                    "Skips entries from password managers and sensitive fields.",
                                                )
                                                .to_string(),
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("priv-toggle-autostart")
                            .flex()
                            .items_start()
                            .gap(px(self.s(10.0)))
                            .p(px(self.s(11.0)))
                            .rounded(px(7.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.toggle_background_autostart(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child(render_checkbox(autostart))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(self.s(2.0)))
                                    .child(
                                        div()
                                            .text_size(px(self.s(12.5)))
                                            .text_color(rgb(fg))
                                            .child(SharedString::from(
                                                self.tr("Capture clipboard in background at boot")
                                                    .to_string(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(self.s(11.0)))
                                            .text_color(rgb(muted))
                                            .child(SharedString::from(
                                                self.tr(
                                                    "Records every copy automatically at boot, even when Clipboard is closed.",
                                                )
                                                .to_string(),
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(6.0)))
                            .child(
                                div()
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("KEEP HISTORY FOR").to_string(),
                                    )),
                            )
                            .child(ret_row),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt(px(self.s(10.0)))
                            .border_t_1()
                            .border_color(rgb(border))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Stored locally on this device.").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .id("priv-close")
                                    .px(px(self.s(16.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.close_modal();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr("Close").to_string())),
                            ),
                    )
            }
            ModalKind::Shortcuts => {
                let shortcuts = [
                    ("Alt+Shift+V", "Open Quick Paste"),
                    ("Alt+F", "Focus search"),
                    ("Up / Down", "Navigate clips"),
                    ("1–7", "Quick pick visible item"),
                    ("Enter / Alt+C", "Copy"),
                    ("Shift+Enter", "Copy as Plain Text"),
                    ("Alt+P", "Pin / Unpin"),
                    ("Alt+E", "Edit Text…"),
                    ("Alt+N", "New Snippet…"),
                    ("Alt+L", "Add Collection…"),
                    ("Alt+1..6", "Filter by category"),
                    ("Del", "Delete"),
                ];
                let mut rows = div().flex().flex_col().gap(px(self.s(5.0)));
                for (keys, desc_key) in shortcuts {
                    rows = rows.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(self.s(12.0)))
                            .px(px(self.s(8.0)))
                            .py(px(self.s(4.0)))
                            .rounded(px(5.0))
                            .bg(rgb(input_bg))
                            .child(
                                div()
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(self.tr(desc_key).to_string())),
                            )
                            .child(
                                div()
                                    .px(px(self.s(7.0)))
                                    .py(px(self.s(2.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(card_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px(self.s(11.0)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(keys)),
                            ),
                    );
                }
                div()
                    .w(px(self.s(420.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(
                                self.tr("Keyboard Shortcuts").to_string(),
                            )),
                    )
                    .child(rows)
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("shortcuts-close")
                                    .px(px(self.s(16.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.close_modal();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr("Close").to_string())),
                            ),
                    )
            }
            ModalKind::About => {
                let version_label = self
                    .catalog
                    .tr_fmt("Version {v}", &[("{v}", env!("CARGO_PKG_VERSION"))]);
                div()
                    .w(px(self.s(380.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(20.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(12.0)))
                            .child(
                                img(clip_icon_image(ClipIcon::AllClips, 28, accent))
                                    .w(px(self.s(28.0)))
                                    .h(px(self.s(28.0)))
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(self.s(15.5)))
                                            .text_color(rgb(fg))
                                            .child(SharedString::from(
                                                self.tr("Clipboard").to_string(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(self.s(11.5)))
                                            .text_color(rgb(muted))
                                            .child(SharedString::from(version_label)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(
                                self.tr(
                                    "Clipboard history is stored privately on this computer.",
                                )
                                .to_string(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child("© 2026 RenkuOS Contributors"),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("about-close")
                                    .px(px(self.s(16.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.close_modal();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr("Close").to_string())),
                            ),
                    )
            }
            ModalKind::None => unreachable!(),
        };

        let guarded_card = div()
            .id("modal-card")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .child(card);

        Some(
            div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(rgba(0x00000055))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _ev, _w, cx| {
                        v.close_modal();
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|v, _ev, _w, cx| {
                        v.close_modal();
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|v, _ev, _w, cx| {
                        v.close_modal();
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(guarded_card),
        )
    }

    fn render_status_toast(&self) -> Option<Stateful<Div>> {
        let msg = self.status_toast.as_deref().filter(|m| !m.is_empty())?;
        let dark = self.is_dark();
        let pill_bg = if dark { 0x1F3A2A } else { 0xE8F7EE };
        let pill_border = if dark { 0x357A50 } else { 0x8CD4A9 };
        let pill_fg = if dark { 0x8EE4A8 } else { 0x176939 };
        Some(
            div()
                .id("status-toast-overlay")
                .absolute()
                .bottom(px(self.s(46.0)))
                .right(px(self.s(18.0)))
                .px(px(self.s(12.0)))
                .py(px(self.s(6.0)))
                .rounded(px(6.0))
                .bg(rgb(pill_bg))
                .border_1()
                .border_color(rgb(pill_border))
                .text_size(px(self.s(11.5)))
                .text_color(rgb(pill_fg))
                .child(SharedString::from(sanitize_display_text(msg, false))),
        )
    }
}

impl Focusable for ClipboardView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ClipboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.caret_blink.ensure(self.is_text_input_focused(), cx);

        for evicted in drain_evicted_aa_images() {
            let _ = window.drop_image(evicted);
        }
        for evicted in self.evicted_images.drain(..) {
            let _ = window.drop_image(evicted);
        }

        if self.mode == WindowMode::QuickPaste {
            let qp = self.render_two_pane(true, window, cx);
            let mut root_qp = div()
                .id("clipboard-root-qp")
                .track_focus(&self.focus_handle)
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(cx.listener(Self::handle_key_down))
                .on_mouse_move(cx.listener(|v, ev: &MouseMoveEvent, _w, cx| {
                    if v.feed_scrollbar.is_dragging() {
                        if ev.pressed_button != Some(MouseButton::Left) {
                            v.feed_scrollbar.end_drag();
                            cx.notify();
                        } else if v
                            .feed_scrollbar
                            .drag_to(f32::from(ev.position.y), v.feed_scrollbar_travel_px)
                        {
                            v.feed_scroll_offset = v.feed_scrollbar.offset;
                            cx.notify();
                        }
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|v, _ev: &MouseUpEvent, _w, cx| {
                        if v.feed_scrollbar.is_dragging() {
                            v.feed_scrollbar.end_drag();
                            cx.notify();
                        }
                    }),
                )
                .child(qp);
            if let Some(toast) = self.render_status_toast() {
                root_qp = root_qp.child(toast);
            }
            return root_qp;
        }

        // 1. Native Haiku Menu Bar
        let entity = cx.entity().clone();
        let entity_h = entity.clone();
        let entity_s = entity.clone();
        let menu_bar = renku_menu_bar_interactive(
            &self.theme,
            &self.menu_state,
            move |idx, _ev, _w, cx| {
                entity.update(cx, |v, cx| {
                    v.menu_state.toggle(idx);
                    cx.notify();
                });
            },
            move |idx, _w, cx| {
                entity_h.update(cx, |v, cx| {
                    if v.menu_state.open_menu.is_some() {
                        v.menu_state.open_menu = Some(idx);
                        cx.notify();
                    }
                });
            },
            move |menu_idx, item_idx, _ev, w, cx| {
                entity_s.update(cx, |v, cx| {
                    if let Some(Some(cmd)) = v
                        .menu_cmds
                        .get(menu_idx)
                        .and_then(|m| m.get(item_idx))
                        .copied()
                    {
                        v.dispatch_cmd(cmd, Some(w), cx);
                    }
                });
            },
        );

        // 2. Unified Apple x RenkuOS 2-Pane Workspace (Mock-up #2)
        let body = self.render_two_pane(false, window, cx);

        let mut root = div()
            .id("clipboard-root")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.theme.panel_bg))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_move(cx.listener(|v, ev: &MouseMoveEvent, _w, cx| {
                if v.feed_scrollbar.is_dragging() {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        v.feed_scrollbar.end_drag();
                        cx.notify();
                    } else if v
                        .feed_scrollbar
                        .drag_to(f32::from(ev.position.y), v.feed_scrollbar_travel_px)
                    {
                        v.feed_scroll_offset = v.feed_scrollbar.offset;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|v, _ev: &MouseUpEvent, _w, cx| {
                    if v.feed_scrollbar.is_dragging() {
                        v.feed_scrollbar.end_drag();
                        cx.notify();
                    }
                }),
            )
            .child(menu_bar)
            .child(body);

        // Native right-click contextual menu
        if let Some(ctx_menu) = self.context_menu.clone() {
            let is_text = self
                .ws
                .clips
                .iter()
                .find(|c| c.id == ctx_menu.clip_id)
                .is_some_and(|c| c.kind != ClipKind::Image);
            let items = vec![
                MenuItem::action(self.tr("Copy")).with_shortcut("Alt+C"),
                MenuItem::action(self.tr("Copy as Plain Text"))
                    .with_shortcut("Shift+Enter")
                    .with_enabled(is_text),
                MenuItem::Separator,
                MenuItem::action(self.tr("Pin / Unpin")).with_shortcut("Alt+P"),
                MenuItem::action(self.tr("Save as Snippet…")).with_enabled(is_text),
                MenuItem::action(self.tr("Edit Text…"))
                    .with_shortcut("Alt+E")
                    .with_enabled(is_text),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete")).with_shortcut("Del"),
            ];
            let entity_ctx = cx.entity().clone();
            let clip_id = ctx_menu.clip_id.clone();
            root = root
                .child(
                    div()
                        .id("ctx-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(ctx_menu.x))
                        .top(px(ctx_menu.y))
                        .child(renku_popup_menu_items(
                            &self.theme,
                            &items,
                            None,
                            self.s(210.0),
                            move |idx, _ev, w, cx| {
                                entity_ctx.update(cx, |v, cx| {
                                    v.selected_clip_id = Some(clip_id.clone());
                                    let cmd = match idx {
                                        0 => Some(AppCmd::CopySelected),
                                        1 => Some(AppCmd::CopySelectedPlain),
                                        3 => Some(AppCmd::TogglePinSelected),
                                        4 => Some(AppCmd::SaveSelectedAsSnippet),
                                        5 => Some(AppCmd::EditSelected),
                                        7 => Some(AppCmd::DeleteSelected),
                                        _ => None,
                                    };
                                    if let Some(c) = cmd {
                                        v.dispatch_cmd(c, Some(w), cx);
                                    }
                                });
                            },
                        )),
                );
        }

        // Menu bar dismiss backdrop
        let entity_b = cx.entity().clone();
        if let Some(backdrop) = renku_menu_bar_backdrop(
            &self.theme,
            self.menu_state.open_menu.is_some(),
            move |_ev, _w, cx| {
                entity_b.update(cx, |v, cx| {
                    v.menu_state.close();
                    cx.notify();
                });
            },
        ) {
            root = root.child(backdrop);
        }

        // Floating status toast rendered beneath modal dialogs so confirmation modals stay uncluttered
        if let Some(toast) = self.render_status_toast() {
            root = root.child(toast);
        }

        // Modal dialog overlay
        if let Some(modal) = self.render_modal(cx) {
            root = root.child(modal);
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext, Application, Bounds, Keystroke, Modifiers, MouseDownEvent, PlatformInput, Point,
        WindowBounds, WindowHandle, WindowOptions, size,
    };
    use gpui_renku::RenkuPlatform;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "renku_clip_ui_{tag}_{}_{seq}",
            std::process::id()
        ))
    }

    fn mouse_down(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        })
    }

    fn mouse_double_click(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        })
    }

    fn key_down(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> PlatformInput {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.to_string(),
                key_char: key_char.map(str::to_string),
            },
            is_held: false,
            prefer_character_input: false,
        })
    }

    fn accel_mods() -> Modifiers {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    }

    fn draw_win(cx: &mut gpui::AsyncApp, win: AnyWindowHandle) {
        let _ = cx.update_window(win, |_, window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn dispatch_win(cx: &mut gpui::AsyncApp, win: AnyWindowHandle, ev: PlatformInput) {
        let _ = cx.update_window(win, |_, window, cx| {
            window.dispatch_event(ev, cx);
        });
    }

    fn run_headless_ui<F>(mode: WindowMode, data_dir: PathBuf, body: F)
    where
        F: FnOnce(WindowHandle<ClipboardView>, AnyWindowHandle, &mut gpui::AsyncApp) + 'static,
    {
        let platform = RenkuPlatform::new_headless_software(2);
        let passed = Rc::new(Cell::new(false));
        let passed_app = passed.clone();
        let (w, h) = match mode {
            WindowMode::Main => (900.0, 590.0),
            WindowMode::QuickPaste => (780.0, 500.0),
        };

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
            let cfg = ClipboardLaunchConfig {
                mode,
                data_dir: Some(data_dir),
                demo_mode: false,
                e2e_actions_path: None,
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| ClipboardView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: AnyWindowHandle = handle.into();
                draw_win(cx, any_win);
                body(handle, any_win, cx);
                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "headless GPUI test closure must complete");
    }

    fn seed_workspace(tmp: &Path, count: usize) -> ClipboardStore {
        let _ = std::fs::remove_dir_all(tmp);
        std::fs::create_dir_all(tmp).unwrap();
        let store = ClipboardStore::new(tmp.to_path_buf());
        let mut ws = ClipboardWorkspace::default();
        let now = 1_770_000_000u64;
        for i in 0..count {
            let text = match i {
                0 => "\x1b[31mfirst\x1b[0m \u{202E}clip alpha".to_string(),
                1 => "second clip beta\nline two".to_string(),
                2 => "#FFCB00".to_string(),
                3 => "https://renkuos.org/docs".to_string(),
                4 => "cargo test --locked".to_string(),
                _ => format!("extra history item #{i:02}"),
            };
            store
                .record_text(&mut ws, &text, Some("Terminal"), true, now + i as u64 * 10)
                .unwrap();
        }
        store
    }

    #[test]
    fn modal_backdrop_occludes_clicks_and_dismisses_outside_only() {
        let tmp = unique_tmp_dir("modal_occ");
        let _store = seed_workspace(&tmp, 5);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            let initial_sel = handle
                .update(cx, |view, _, cx| {
                    let sel = view.selected_clip_id.clone().unwrap();
                    view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
                    sel
                })
                .unwrap();
            draw_win(cx, win);

            // Clicking inside centered modal card (450, 295) must NOT dismiss it
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 450.0, 295.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(
                    view.modal,
                    ModalKind::Privacy,
                    "clicking inside modal card must keep modal open"
                );
            });

            // Left-click at (80, 210): over clip row in left list AND outside centered modal card
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 210.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(
                    view.selected_clip_id.as_deref(),
                    Some(initial_sel.as_str()),
                    "backdrop must occlude left-clicks from hitting underlying clip row"
                );
                // Re-open and verify Right-click & Middle-click dismiss and occlude too
                view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
            });
            draw_win(cx, win);

            dispatch_win(cx, win, mouse_down(MouseButton::Right, 80.0, 210.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.modal, ModalKind::None);
                assert!(
                    view.context_menu.is_none(),
                    "right-click on modal backdrop must not open underlying row context menu"
                );
                view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
            });
            draw_win(cx, win);

            dispatch_win(cx, win, mouse_down(MouseButton::Middle, 80.0, 210.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
            });
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn modals_new_snippet_collection_edit_text_add_collection_and_privacy_persist() {
        let tmp = unique_tmp_dir("modals_persist");
        let store = seed_workspace(&tmp, 5);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            // 1. NewSnippet: empty validation -> collection selection -> paste -> save
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::NewSnippet, None, cx);
                assert!(matches!(
                    view.modal,
                    ModalKind::NewSnippet {
                        editing_clip_id: None,
                        ..
                    }
                ));
            });
            draw_win(cx, win);

            // Submitting empty NewSnippet shows inline validation error
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert!(matches!(
                    view.modal,
                    ModalKind::NewSnippet { error: Some(_), .. }
                ));
            });

            // Paste title (multiline/BiDi sanitized to single line)
            cx.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                    "Deploy\n\u{202E}Script".to_string(),
                ));
            });
            dispatch_win(cx, win, key_down("v", Some("v"), accel_mods()));

            // Select second collection ("col-work-replies") and Tab to body
            let _ = handle.update(cx, |view, _, _| {
                if let ModalKind::NewSnippet {
                    ref mut collection_id,
                    ref title,
                    ..
                } = view.modal
                {
                    assert_eq!(title, "Deploy Script");
                    *collection_id = "col-work-replies".to_string();
                } else {
                    panic!("expected NewSnippet modal");
                }
            });
            dispatch_win(cx, win, key_down("tab", None, Modifiers::default()));
            cx.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                    "line1\n\u{202E}line2".to_string(),
                ));
            });
            dispatch_win(cx, win, key_down("v", Some("v"), accel_mods()));
            // Enter saves snippet
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                let snip = view
                    .ws
                    .clips
                    .iter()
                    .find(|c| c.snippet_title.as_deref() == Some("Deploy Script"))
                    .expect("new snippet must exist");
                assert_eq!(snip.snippet_collection.as_deref(), Some("col-work-replies"));
                assert_eq!(snip.text, "line1\nline2");
                assert!(snip.pinned);
            });

            // 2. SaveSelectedAsSnippet sets editing_clip_id = Some(...)
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::SaveSelectedAsSnippet, None, cx);
                assert!(matches!(
                    view.modal,
                    ModalKind::NewSnippet {
                        editing_clip_id: Some(_),
                        ..
                    }
                ));
            });
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));

            // 3. EditText modal: clear/paste/apply & persist
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::EditSelected, None, cx);
                assert!(matches!(view.modal, ModalKind::EditText { .. }));
                assert_eq!(view.focus_field, FocusField::EditClipText);
                view.clear_focused_field();
            });
            draw_win(cx, win);
            cx.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                    "edited\n\u{202E}payload".to_string(),
                ));
            });
            dispatch_win(cx, win, key_down("v", Some("v"), accel_mods()));
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(view.selected_clip().unwrap().text, "edited\npayload");
            });

            // 4. AddCollection modal: paste sanitized name + create & persist
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::AddCollection, None, cx);
                assert!(matches!(view.modal, ModalKind::AddCollection { .. }));
                assert_eq!(view.focus_field, FocusField::CollectionName);
            });
            draw_win(cx, win);
            cx.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                    "Release\nOps".to_string(),
                ));
            });
            dispatch_win(cx, win, key_down("v", Some("v"), accel_mods()));
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                assert!(
                    view.ws.collections.iter().any(|c| c.name == "Release Ops"),
                    "newly created collection must exist"
                );
            });

            // 5. Privacy modal: toggle exclude_passwords & retention 7/30/90 & persist
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
            });
            draw_win(cx, win);
            // Drive exact privacy mutations via E2E actions and close
            let _ = handle.update(cx, |view, _, cx| {
                assert!(view.ws.privacy.exclude_passwords);
                assert_eq!(view.ws.privacy.retention_days, 30);
                view.run_e2e_action(E2eAction::Cmd("toggle-exclude-passwords".into()), None, cx);
                view.run_e2e_action(E2eAction::Cmd("retention 7".into()), None, cx);
                assert_eq!(view.ws.privacy.retention_days, 7);
                view.run_e2e_action(E2eAction::Cmd("retention 90".into()), None, cx);
                assert_eq!(view.ws.privacy.retention_days, 90);
                assert!(!view.ws.privacy.exclude_passwords);
                view.close_modal();
            });
        });

        // Verify everything persisted cleanly to history.json on disk
        let reloaded = store.load().unwrap();
        assert!(
            reloaded
                .clips
                .iter()
                .any(|c| c.snippet_title.as_deref() == Some("Deploy Script")
                    && c.snippet_collection.as_deref() == Some("col-work-replies")
                    && c.text == "edited\npayload")
        );
        assert!(reloaded.collections.iter().any(|c| c.name == "Release Ops"));
        assert!(!reloaded.privacy.exclude_passwords);
        assert_eq!(reloaded.privacy.retention_days, 90);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn search_shortcut_guards_filters_transforms_pin_delete_confirm_and_context_menu() {
        let tmp = unique_tmp_dir("main_interactions");
        let store = seed_workspace(&tmp, 5);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            // 1. Focus search via Accel+F, paste, verify shortcut guards, Escape clears
            dispatch_win(cx, win, key_down("f", Some("f"), accel_mods()));
            cx.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                    "cargo\n\u{202E}test".to_string(),
                ));
            });
            dispatch_win(cx, win, key_down("v", Some("v"), accel_mods()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::Search);
                assert_eq!(view.search_query, "cargo test");
                assert_eq!(view.visible_clip_ids().len(), 1);
            });

            // Guard Alt+C/N/L/E/P/1..6 while typing in Search
            for k in ["c", "n", "l", "e", "p", "2", "3", "4", "5", "6"] {
                dispatch_win(cx, win, key_down(k, Some(k), accel_mods()));
            }
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(view.filter, SidebarFilter::All);
                assert!(!view.selected_clip().unwrap().pinned);
            });

            // First Escape clears search query; second Escape unfocuses search
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert!(view.search_query.is_empty());
                assert_eq!(view.visible_clip_ids().len(), 5);
            });
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::None);
            });

            // 2. Filter shortcuts & sidebar filters work once search is unfocused
            dispatch_win(cx, win, key_down("6", Some("6"), accel_mods()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Color));
                assert_eq!(view.visible_clip_ids().len(), 1);
                assert_eq!(view.selected_clip().unwrap().text, "#FFCB00");
            });
            dispatch_win(cx, win, key_down("4", Some("4"), accel_mods()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Link));
                assert_eq!(view.visible_clip_ids().len(), 1);
            });
            dispatch_win(cx, win, key_down("1", Some("1"), accel_mods()));
            draw_win(cx, win);

            // 3. Pin via Alt+P, Quick Transform (Uppercase), and verify toast
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::All);
                assert!(!view.selected_clip().unwrap().pinned);
            });
            dispatch_win(cx, win, key_down("p", Some("p"), accel_mods()));
            let _ = handle.update(cx, |view, _, cx| {
                assert!(view.selected_clip().unwrap().pinned);
                view.apply_quick_transform(QuickTransform::Uppercase, cx);
                assert_eq!(view.selected_clip().unwrap().text, "HTTPS://RENKUOS.ORG/DOCS");
                assert!(view.status_toast.is_some());
            });
            draw_win(cx, win);

            // 4. Right-click on clip row opens context menu; backdrop click dismisses it
            dispatch_win(cx, win, mouse_down(MouseButton::Right, 340.0, 145.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(
                    view.context_menu.is_some(),
                    "right-clicking a feed clip row must open context menu"
                );
            });
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 40.0, 40.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(view.context_menu.is_none());
            });

            // 5. Delete confirmation: Cancel preserves, Confirm removes
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.ws.clips.len(), 5);
            });
            dispatch_win(cx, win, key_down("delete", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert!(matches!(
                    view.modal,
                    ModalKind::ConfirmAction {
                        action: ConfirmAction::DeleteClip { .. }
                    }
                ));
                assert_eq!(view.ws.clips.len(), 5);
            });
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(view.ws.clips.len(), 5);
            });

            // Select an unpinned clip, press Delete + Enter -> confirmed removal
            dispatch_win(cx, win, key_down("down", None, Modifiers::default()));
            dispatch_win(cx, win, key_down("delete", None, Modifiers::default()));
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(view.ws.clips.len(), 4);

                // 6. ClearUnpinned confirmation: Cancel preserves, Confirm keeps pinned clip only
                view.dispatch_cmd(AppCmd::ClearUnpinned, None, cx);
                assert!(matches!(
                    view.modal,
                    ModalKind::ConfirmAction {
                        action: ConfirmAction::ClearUnpinned { .. }
                    }
                ));
                assert_eq!(view.ws.clips.len(), 4);
            });
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.ws.clips.len(), 4);
                view.dispatch_cmd(AppCmd::ClearUnpinned, None, cx);
            });
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.modal, ModalKind::None);
                assert_eq!(
                    view.ws.clips.len(),
                    1,
                    "ClearUnpinned must keep only pinned items and snippets"
                );
                assert!(view.ws.clips[0].pinned);

                // 7. ClearAll confirmation: Cancel preserves, Confirm empties workspace
                view.dispatch_cmd(AppCmd::ClearAll, None, cx);
                assert!(matches!(
                    view.modal,
                    ModalKind::ConfirmAction {
                        action: ConfirmAction::ClearAll { .. }
                    }
                ));
                assert_eq!(view.ws.clips.len(), 1);
            });
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.ws.clips.len(), 1);
                view.dispatch_cmd(AppCmd::ClearAll, None, cx);
            });
            dispatch_win(cx, win, key_down("enter", None, Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::None);
                assert!(view.ws.clips.is_empty());
            });
        });

        assert!(store.load().unwrap().clips.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn quick_paste_navigation_scroll_tabs_search_and_open_full_window() {
        let tmp = unique_tmp_dir("qp_nav_full");
        let _store = seed_workspace(&tmp, 14);

        run_headless_ui(WindowMode::QuickPaste, tmp.clone(), |handle, win, cx| {
            // Starts in QuickPaste with poller NOT started
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.mode, WindowMode::QuickPaste);
                assert!(!view.poller_started);
                assert_eq!(view.visible_clip_ids().len(), 14);
                assert_eq!(view.feed_scroll_offset, 0);
            });

            // Press Down 11 times -> must scroll viewport so selection is NEVER invisible!
            for _ in 0..11 {
                dispatch_win(cx, win, key_down("down", None, Modifiers::default()));
            }
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                let ids = view.visible_clip_ids();
                let pos = ids
                    .iter()
                    .position(|id| Some(id) == view.selected_clip_id.as_ref())
                    .unwrap();
                assert_eq!(pos, 11);
                assert!(
                    pos >= view.feed_scroll_offset
                        && pos < view.feed_scroll_offset + QUICK_PASTE_VISIBLE_WINDOW,
                    "selected QuickPaste row {pos} must stay within visible window {}..{}",
                    view.feed_scroll_offset,
                    view.feed_scroll_offset + QUICK_PASTE_VISIBLE_WINDOW
                );
            });

            // Search filtering in QuickPaste resets scroll & narrows matches
            dispatch_win(cx, win, key_down("c", Some("c"), Modifiers::default()));
            dispatch_win(cx, win, key_down("a", Some("a"), Modifiers::default()));
            dispatch_win(cx, win, key_down("r", Some("r"), Modifiers::default()));
            dispatch_win(cx, win, key_down("g", Some("g"), Modifiers::default()));
            dispatch_win(cx, win, key_down("o", Some("o"), Modifiers::default()));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.search_query, "cargo");
                assert_eq!(view.visible_clip_ids().len(), 1);
                assert_eq!(view.feed_scroll_offset, 0);
            });

            // Clear search via backspaces and switch filter tab
            for _ in 0..5 {
                dispatch_win(cx, win, key_down("backspace", None, Modifiers::default()));
            }
            let _ = handle.update(cx, |view, _, cx| {
                view.run_e2e_action(E2eAction::Cmd("filter colors".into()), None, cx);
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Color));
                assert_eq!(view.visible_clip_ids().len(), 1);
                view.run_e2e_action(E2eAction::Cmd("filter all".into()), None, cx);
            });
            draw_win(cx, win);

            // Switch to Main via Alt+Shift+V (same path as qp-full):
            // switches mode, resizes window to Main dims, and starts background poller!
            let mut shift_accel = accel_mods();
            shift_accel.shift = true;
            dispatch_win(cx, win, key_down("v", Some("V"), shift_accel));
            draw_win(cx, win);

            let _ = cx.update_window(win, |_, window, _| {
                let sz = window.bounds().size;
                assert!(
                    f32::from(sz.width) >= 880.0 && f32::from(sz.height) >= 570.0,
                    "Open Full Window must resize to Main dimensions, got {:?}",
                    sz
                );
            });
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.mode, WindowMode::Main);
                assert!(
                    view.poller_started,
                    "switching from QuickPaste to Main must start background clipboard poller"
                );
                assert_eq!(view.focus_field, FocusField::None);
            });
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn quick_paste_copy_plain_digit_and_enter_copy_to_clipboard() {
        // 1. qp-copy (AppCmd::CopySelected in QuickPaste) copies & quits
        let tmp1 = unique_tmp_dir("qp_copy");
        let _store = seed_workspace(&tmp1, 3);
        run_headless_ui(WindowMode::QuickPaste, tmp1.clone(), |handle, _win, cx| {
            let expected = handle
                .update(cx, |view, _, cx| {
                    let txt = view.selected_clip().unwrap().text.clone();
                    view.dispatch_cmd(AppCmd::CopySelected, None, cx);
                    txt
                })
                .unwrap();
            let got = cx
                .update(|cx| cx.read_from_clipboard().and_then(|i| i.text()))
                .expect("clipboard must contain copied clip");
            assert_eq!(got, expected);
        });
        let _ = std::fs::remove_dir_all(&tmp1);

        // 2. qp-plain (AppCmd::CopySelectedPlain in QuickPaste) strips formatting & quits
        let tmp2 = unique_tmp_dir("qp_plain");
        let _store = seed_workspace(&tmp2, 2);
        run_headless_ui(WindowMode::QuickPaste, tmp2.clone(), |handle, _win, cx| {
            let _ = handle.update(cx, |view, _, cx| {
                // Select clip 0 ("  first clip alpha  ")
                view.move_selection(1);
                view.dispatch_cmd(AppCmd::CopySelectedPlain, None, cx);
            });
            let got = cx
                .update(|cx| cx.read_from_clipboard().and_then(|i| i.text()))
                .expect("clipboard must contain plain clip");
            assert_eq!(got, "first clip alpha");
        });
        let _ = std::fs::remove_dir_all(&tmp2);

        // 3. Digit '2' instant pick copies 2nd visible clip & quits
        let tmp3 = unique_tmp_dir("qp_digit");
        let _store = seed_workspace(&tmp3, 4);
        run_headless_ui(WindowMode::QuickPaste, tmp3.clone(), |handle, win, cx| {
            let expected = handle
                .update(cx, |view, _, _| {
                    let ids = view.visible_clip_ids();
                    view.ws
                        .clips
                        .iter()
                        .find(|c| c.id == ids[1])
                        .unwrap()
                        .text
                        .clone()
                })
                .unwrap();
            dispatch_win(cx, win, key_down("2", Some("2"), Modifiers::default()));
            let got = cx
                .update(|cx| cx.read_from_clipboard().and_then(|i| i.text()))
                .expect("clipboard must contain digit-picked clip");
            assert_eq!(got, expected);
        });
        let _ = std::fs::remove_dir_all(&tmp3);

        // 4. Shift+Enter copies plain text & quits
        let tmp4 = unique_tmp_dir("qp_shift_enter");
        let _store = seed_workspace(&tmp4, 2);
        run_headless_ui(WindowMode::QuickPaste, tmp4.clone(), |handle, win, cx| {
            let _ = handle.update(cx, |view, _, _| {
                view.move_selection(1); // "\x1b[31mfirst\x1b[0m \u{202E}clip alpha"
            });
            let shift = Modifiers {
                shift: true,
                ..Modifiers::default()
            };
            dispatch_win(cx, win, key_down("enter", None, shift));
            let got = cx
                .update(|cx| cx.read_from_clipboard().and_then(|i| i.text()))
                .expect("clipboard must contain shift+enter plain text");
            assert_eq!(got, "first clip alpha");
        });
        let _ = std::fs::remove_dir_all(&tmp4);
    }

    #[test]
    fn real_mouse_clicks_drive_toolbar_sidebar_inspector_and_modals() {
        let tmp = unique_tmp_dir("mouse_clicks");
        let store = seed_workspace(&tmp, 5);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            // Click frameless search header (x=150, y=45) -> focuses Search
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 150.0, 45.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::Search);
                view.focus_field = FocusField::None;
            });
            draw_win(cx, win);

            // Font-metric-independent real-mouse click helper along a horizontal bar
            let click_until = |cx: &mut gpui::AsyncApp,
                               xs: &[f32],
                               y: f32,
                               pred: &dyn Fn(&ClipboardView) -> bool| {
                for &x in xs {
                    dispatch_win(cx, win, mouse_down(MouseButton::Left, x, y));
                    draw_win(cx, win);
                    if handle.update(cx, |v, _, _| pred(v)).unwrap() {
                        return true;
                    }
                }
                false
            };

            // Click underline tab "Text"
            assert!(click_until(
                cx,
                &[105.0, 120.0, 135.0, 150.0],
                82.0,
                &|v| v.filter == SidebarFilter::Kind(ClipKind::Text),
            ));

            // Click underline tab "Links"
            assert!(click_until(
                cx,
                &[210.0, 228.0, 246.0, 264.0],
                82.0,
                &|v| v.filter == SidebarFilter::Kind(ClipKind::Link),
            ));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.visible_clip_ids().len(), 1);
            });

            // Click underline tab "Snippets" -> opens inline collection pill bar
            assert!(click_until(
                cx,
                &[380.0, 405.0, 430.0, 455.0],
                82.0,
                &|v| v.filter == SidebarFilter::SnippetsAll,
            ));

            // Click first collection pill in sub-bar
            assert!(click_until(
                cx,
                &[120.0, 145.0, 170.0, 195.0],
                124.0,
                &|v| v.filter == SidebarFilter::Collection(DEFAULT_COLLECTION_ID.to_string()),
            ));

            // Click underline tab "All"
            assert!(click_until(
                cx,
                &[24.0, 34.0],
                82.0,
                &|v| v.filter == SidebarFilter::All,
            ));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.visible_clip_ids().len(), 5);
            });

            // Click underline tab "Colors"
            assert!(click_until(
                cx,
                &[315.0, 335.0, 355.0, 375.0],
                82.0,
                &|v| v.filter == SidebarFilter::Kind(ClipKind::Color),
            ));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.visible_clip_ids().len(), 1);
            });

            // Click bottom-right footer Privacy pill -> opens Privacy modal
            assert!(click_until(
                cx,
                &[820.0, 790.0, 845.0],
                576.0,
                &|v| v.modal == ModalKind::Privacy,
            ));
            let _ = handle.update(cx, |view, _, _| {
                view.close_modal();
            });
            draw_win(cx, win);

            // Back to All tab
            assert!(click_until(
                cx,
                &[24.0, 34.0],
                82.0,
                &|v| v.filter == SidebarFilter::All,
            ));

            // Double-click first clip row (x=150, y=132) -> copies clip & shows Alt+V paste toast!
            dispatch_win(cx, win, mouse_double_click(MouseButton::Left, 150.0, 132.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(
                    view.status_toast.as_deref(),
                    Some("Copied — press Alt+V to paste"),
                    "double-clicking a clip row must copy and show clear Alt+V paste toast"
                );
            });

            // Click Preview "Pin" button
            let before_pin = handle
                .update(cx, |view, _, _| view.selected_clip().unwrap().pinned)
                .unwrap();
            assert!(click_until(
                cx,
                &[545.0, 565.0, 585.0, 605.0],
                534.0,
                &|v| v.selected_clip().unwrap().pinned != before_pin,
            ));

            // Click Preview "Delete" button -> opens ConfirmAction
            assert!(click_until(
                cx,
                &[855.0, 840.0, 870.0],
                534.0,
                &|v| matches!(
                    v.modal,
                    ModalKind::ConfirmAction {
                        action: ConfirmAction::DeleteClip { .. }
                    }
                ),
            ));
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.ws.clips.len(), 5);
            });

            // Escape closes confirmation without deleting
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            draw_win(cx, win);

            // Click Preview "Edit Text" button -> opens EditText modal
            assert!(click_until(
                cx,
                &[705.0, 725.0, 685.0, 745.0],
                534.0,
                &|v| matches!(v.modal, ModalKind::EditText { .. }),
            ));
            let _ = handle.update(cx, |view, _, _| {
                view.focus_field = FocusField::None;
            });
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 450.0, 275.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::EditClipText);
                view.close_modal();
            });
            draw_win(cx, win);

            // Click header "+ New Snippet" button (x=835, y=45) -> opens NewSnippet
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 835.0, 45.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(matches!(
                    view.modal,
                    ModalKind::NewSnippet {
                        editing_clip_id: None,
                        ..
                    }
                ));
                view.close_modal();
            });
            draw_win(cx, win);

            // Open AddCollection modal, unfocus, click input box (x=450, y=290) -> re-focuses!
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::AddCollection, None, cx);
                view.focus_field = FocusField::None;
            });
            draw_win(cx, win);
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 450.0, 290.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::CollectionName);
                view.close_modal();
            });
            draw_win(cx, win);

            // Pressing digit '2' in Main mode when Search is unfocused quick-copies 2nd visible clip
            let second_id = handle
                .update(cx, |view, _, _| view.visible_clip_ids()[1].clone())
                .unwrap();
            dispatch_win(cx, win, key_down("2", Some("2"), Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.selected_clip_id.as_deref(), Some(second_id.as_str()));
                assert_eq!(
                    view.status_toast.as_deref(),
                    Some("Copied — press Alt+V to paste")
                );
            });
        });

        assert_eq!(store.load().unwrap().clips.len(), 5);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn privacy_modal_and_menu_toggle_background_autostart_at_boot() {
        let tmp = std::env::temp_dir().join(format!(
            "renku_clip_ui_autostart_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        let launch_dir = tmp.join("boot_launch");
        std::fs::create_dir_all(&data_dir).unwrap();
        let launch_dir_c = launch_dir.clone();

        run_headless_ui(WindowMode::Main, data_dir, move |handle, win, cx| {
            let _ = handle.update(cx, |view, _, cx| {
                view.launch_dir = launch_dir_c.clone();
                view.autostart_enabled = is_autostart_enabled_in(&view.launch_dir);
                view.rebuild_menus();

                assert!(!view.autostart_enabled);
                assert!(view.format_e2e_marker().contains("autostart=false"));

                // Open Privacy modal and toggle ON via AppCmd
                view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
                assert_eq!(view.modal, ModalKind::Privacy);
                view.dispatch_cmd(AppCmd::ToggleBackgroundAutostart, None, cx);
                assert!(view.autostart_enabled);
                assert!(is_autostart_enabled_in(&view.launch_dir));
                assert!(view.format_e2e_marker().contains("autostart=true"));
            });
            draw_win(cx, win);

            // Toggle OFF via scripted E2E command and re-render Privacy modal
            let _ = handle.update(cx, |view, _, cx| {
                view.run_e2e_action(E2eAction::Cmd("toggle-autostart".to_string()), None, cx);
                assert!(!view.autostart_enabled);
                assert!(!is_autostart_enabled_in(&view.launch_dir));
                assert!(view.format_e2e_marker().contains("autostart=false"));
            });
            // Verify relative timestamps localize across French and German catalogs
            let _ = handle.update(cx, |view, _, _| {
                let now = view.now_secs;
                view.catalog = Catalog::load_for_locale(Some("fr"));
                assert_eq!(view.format_age(now - 120), "il y a 2 min");
                assert_eq!(view.format_age(now - 7200), "il y a 2 h");
                assert_eq!(view.format_age(now - 172_800), "il y a 2 j");
                view.catalog = Catalog::load_for_locale(Some("de"));
                assert_eq!(view.format_age(now - 180), "vor 3 Min.");
                view.catalog = Catalog::load_for_locale(Some("en"));
            });
            draw_win(cx, win);
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn e2e_action_parser_supports_scripted_and_legacy_actions() {
        let script = "\
# comment
sleep 300
cmd search cargo
type hello
key enter
marker /tmp/clip_marker.txt
open-new-snippet
filter:pinned
select-index:1
quit
";
        let steps = parse_e2e_actions(script);
        assert_eq!(
            steps,
            vec![
                E2eAction::SleepMs(300),
                E2eAction::Cmd("search cargo".to_string()),
                E2eAction::TypeText("hello".to_string()),
                E2eAction::Key("enter".to_string()),
                E2eAction::Marker("/tmp/clip_marker.txt".to_string()),
                E2eAction::Cmd("open-new-snippet".to_string()),
                E2eAction::Cmd("filter:pinned".to_string()),
                E2eAction::Cmd("select-index:1".to_string()),
                E2eAction::Cmd("quit".to_string()),
            ]
        );
    }

    #[test]
    fn privacy_footer_is_truthful_for_exclude_passwords_paused_and_autostart() {
        let tmp = unique_tmp_dir("privacy_truth");
        let _store = seed_workspace(&tmp, 3);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            let _ = handle.update(cx, |view, _, _| {
                view.ws.privacy.paused = false;
                view.ws.privacy.exclude_passwords = true;
                view.autostart_enabled = false;
                let (icon, _, label) = view.footer_privacy_status();
                assert_eq!(icon, ClipIcon::Check);
                assert_eq!(label, "Passwords excluded");

                // Disabling exclude_passwords MUST NOT claim "Passwords excluded"
                view.ws.privacy.exclude_passwords = false;
                let (icon, _, label) = view.footer_privacy_status();
                assert_eq!(icon, ClipIcon::Lock);
                assert_eq!(label, "Passwords included");

                // Even with autostart enabled, exclude_passwords == false must warn truthfully
                view.autostart_enabled = true;
                let (icon, _, label) = view.footer_privacy_status();
                assert_eq!(icon, ClipIcon::Lock);
                assert_eq!(label, "Passwords included");

                // With exclude_passwords == true and autostart enabled -> Background at boot
                view.ws.privacy.exclude_passwords = true;
                let (icon, _, label) = view.footer_privacy_status();
                assert_eq!(icon, ClipIcon::Check);
                assert_eq!(label, "Background at boot");

                // Paused takes highest precedence
                view.ws.privacy.paused = true;
                let (icon, _, label) = view.footer_privacy_status();
                assert_eq!(icon, ClipIcon::Pause);
                assert_eq!(label, "Paused");
            });
            draw_win(cx, win);
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blinking_caret_arms_on_all_five_inputs_and_disarms_when_unfocused() {
        let tmp = unique_tmp_dir("caret_blink");
        let _store = seed_workspace(&tmp, 3);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            // Initially unfocused in Main mode -> 0 Hz idle disarm
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.is_text_input_focused());
                assert!(!view.caret_blink.is_timer_armed());
            });

            // 1. Search input focused -> arms timer
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::FocusSearch, None, cx);
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(view.is_text_input_focused());
                assert!(view.caret_blink.is_timer_armed());
            });

            // Escape unfocuses search -> disarms immediately
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.is_text_input_focused());
                assert!(!view.caret_blink.is_timer_armed());
            });

            // 2 & 3. NewSnippet modal -> SnippetTitle & SnippetBody arm timer
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::NewSnippet, None, cx);
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::SnippetTitle);
                assert!(view.caret_blink.is_timer_armed());
            });
            dispatch_win(cx, win, key_down("tab", None, Modifiers::default()));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::SnippetBody);
                assert!(view.caret_blink.is_timer_armed());
                view.close_modal();
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.caret_blink.is_timer_armed());
            });

            // 4. EditClipText modal -> arms timer
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::EditSelected, None, cx);
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::EditClipText);
                assert!(view.caret_blink.is_timer_armed());
                view.close_modal();
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.caret_blink.is_timer_armed());
            });

            // 5. AddCollection modal -> arms timer, Privacy modal -> disarms timer
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::AddCollection, None, cx);
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, cx| {
                assert_eq!(view.focus_field, FocusField::CollectionName);
                assert!(view.caret_blink.is_timer_armed());
                view.dispatch_cmd(AppCmd::OpenPrivacyModal, None, cx);
            });
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.is_text_input_focused());
                assert!(!view.caret_blink.is_timer_armed());
            });
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_scrollbar_supports_page_jump_thumb_drag_and_title_ellipsis() {
        let tmp = unique_tmp_dir("scrollbar_ellipsis");
        let store = seed_workspace(&tmp, 18);
        let mut ws = store.load().unwrap();
        let long_text =
            "https://renkuos.org/documentation/architecture/very-long-clipboard-entry-title-that-must-truncate";
        store
            .record_text(&mut ws, long_text, Some("WebPositive"), true, 1_770_000_999)
            .unwrap();

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            draw_win(cx, win);
            let (travel_px, title_main, title_qp) = handle
                .update(cx, |view, _, _| {
                    assert!(view.feed_scrollbar.is_scrollable());
                    assert_eq!(view.feed_scrollbar.total_items, 19);
                    assert_eq!(view.feed_scrollbar.visible_items, FEED_VISIBLE_WINDOW);
                    assert!(view.feed_scrollbar_travel_px > 40.0);
                    let first = view.selected_clip().unwrap().clone();
                    (
                        view.feed_scrollbar_travel_px,
                        view.clip_row_title(&first, false, true),
                        view.clip_row_title(&first, true, true),
                    )
                })
                .unwrap();

            // Long clip preview titles truncate cleanly with Unicode ellipsis
            assert!(title_main.ends_with('…'), "expected ellipsis in '{title_main}'");
            assert!(title_qp.ends_with('…'), "expected ellipsis in '{title_qp}'");
            assert!(title_main.chars().count() <= 32);
            assert!(title_qp.chars().count() <= 28);

            // Simulate thumb drag via root MouseMove / MouseUp events
            let _ = handle.update(cx, |view, _, _| {
                view.feed_scrollbar.begin_drag(160.0);
                assert!(view.feed_scrollbar.is_dragging());
            });
            dispatch_win(
                cx,
                win,
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: Point::new(px(352.0), px(160.0 + travel_px * 0.5)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }),
            );
            draw_win(cx, win);
            let dragged_offset = handle
                .update(cx, |view, _, _| {
                    assert!(view.feed_scroll_offset > 0);
                    view.feed_scroll_offset
                })
                .unwrap();

            dispatch_win(
                cx,
                win,
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: Point::new(px(352.0), px(160.0 + travel_px * 0.5)),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }),
            );
            let _ = handle.update(cx, |view, _, _| {
                assert!(!view.feed_scrollbar.is_dragging());
                assert_eq!(view.feed_scroll_offset, dragged_offset);
            });

            // Clickable lower track page-jump advances offset further
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 353.0, 500.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(
                    view.feed_scroll_offset >= dragged_offset,
                    "clicking lower track must page down cleanly"
                );
            });
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn status_toast_auto_clears_and_newer_toast_supersedes_previous_timer() {
        let tmp = unique_tmp_dir("toast_autoclear");
        let _store = seed_workspace(&tmp, 2);

        let platform = RenkuPlatform::new_headless_software(120);
        let passed = Rc::new(Cell::new(false));
        let passed_app = passed.clone();
        let tmp_run = tmp.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(900.0), px(590.0)), cx);
            let cfg = ClipboardLaunchConfig {
                mode: WindowMode::Main,
                data_dir: Some(tmp_run),
                demo_mode: false,
                e2e_actions_path: None,
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| ClipboardView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: AnyWindowHandle = handle.into();
                draw_win(cx, any_win);

                // First toast with 35ms expiry, quickly superseded by second toast with 140ms expiry
                let _ = handle.update(cx, |view, _, cx| {
                    view.set_status_toast_with_duration("First", Duration::from_millis(35), cx);
                    view.set_status_toast_with_duration("Second", Duration::from_millis(140), cx);
                    assert_eq!(view.status_toast.as_deref(), Some("Second"));
                });

                // After 70ms, first timer has passed but second toast MUST still be visible
                cx.background_executor()
                    .timer(Duration::from_millis(70))
                    .await;
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.status_toast.as_deref(),
                        Some("Second"),
                        "superseded toast timer must not clear newer toast"
                    );
                });

                // After another 140ms, second toast MUST have auto-dismissed
                cx.background_executor()
                    .timer(Duration::from_millis(140))
                    .await;
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.status_toast, None,
                        "status toast must auto-clear once its one-shot timer elapses"
                    );
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "async toast auto-clear test must complete");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn empty_filtered_state_clear_search_and_show_all_clips_recovery() {
        let tmp = unique_tmp_dir("empty_recovery");
        let _store = seed_workspace(&tmp, 4);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            // 1. Search yielding 0 matches -> clicking Clear Search button restores clips
            let _ = handle.update(cx, |view, _, cx| {
                view.run_e2e_action(
                    E2eAction::Cmd("search zzzz_never_matches".to_string()),
                    None,
                    cx,
                );
                assert!(view.has_active_filter());
                assert_eq!(view.visible_clip_ids().len(), 0);
            });
            draw_win(cx, win);

            // Scan vertically through centered left empty-state area to click #empty-clear-filter
            let mut recovered = false;
            for y in [335.0, 345.0, 355.0, 365.0, 375.0, 385.0, 395.0, 405.0] {
                dispatch_win(cx, win, mouse_down(MouseButton::Left, 180.0, y));
                draw_win(cx, win);
                if handle.update(cx, |v, _, _| !v.has_active_filter()).unwrap() {
                    recovered = true;
                    break;
                }
            }
            assert!(recovered, "clicking Clear Search button must recover empty filtered state");
            let _ = handle.update(cx, |view, _, _| {
                assert!(view.search_query.is_empty());
                assert_eq!(view.filter, SidebarFilter::All);
                assert_eq!(view.visible_clip_ids().len(), 4);
            });

            // 2. Non-matching category filter (Images) -> Show All Clips restores All
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::FilterImages, None, cx);
                assert!(view.has_active_filter());
                assert_eq!(view.visible_clip_ids().len(), 0);
                view.reset_search_and_filter();
                assert!(!view.has_active_filter());
                assert_eq!(view.visible_clip_ids().len(), 4);
            });
            draw_win(cx, win);
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn help_menu_has_no_duplicates_and_localized_errors_and_modals_work() {
        let tmp = unique_tmp_dir("help_i18n");
        let _store = seed_workspace(&tmp, 3);

        run_headless_ui(WindowMode::Main, tmp.clone(), |handle, win, cx| {
            let _ = handle.update(cx, |view, _, cx| {
                // Help menu must not duplicate File or Privacy menu items
                let file_labels: HashSet<&str> = view.menu_state.menus[0]
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        MenuItem::Action { label, .. } => Some(label.as_str()),
                        _ => None,
                    })
                    .collect();
                let privacy_labels: HashSet<&str> = view.menu_state.menus[4]
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        MenuItem::Action { label, .. } => Some(label.as_str()),
                        _ => None,
                    })
                    .collect();
                let help_labels: Vec<&str> = view.menu_state.menus[5]
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        MenuItem::Action { label, .. } => Some(label.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(help_labels, vec!["Keyboard Shortcuts", "About Clipboard"]);
                for lbl in &help_labels {
                    assert!(!file_labels.contains(lbl));
                    assert!(!privacy_labels.contains(lbl));
                }

                // Open Shortcuts and About modals
                view.dispatch_cmd(AppCmd::OpenShortcutsModal, None, cx);
                assert_eq!(view.modal, ModalKind::Shortcuts);
                assert!(view.format_e2e_marker().contains("modal=shortcuts"));
            });
            draw_win(cx, win);

            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::OpenAboutModal, None, cx);
                assert_eq!(view.modal, ModalKind::About);
                assert!(view.format_e2e_marker().contains("modal=about"));
            });
            draw_win(cx, win);

            // Switch to French catalog and verify localized transform/modal errors & shortcut toast
            let _ = handle.update(cx, |view, _, cx| {
                view.close_modal();
                view.catalog = Catalog::load_for_locale(Some("fr"));
                view.rebuild_menus();

                // Invalid JSON transform produces localized French toast
                view.apply_quick_transform(QuickTransform::FormatJson, cx);
                assert_eq!(view.status_toast.as_deref(), Some("JSON invalide"));

                // Empty NewSnippet produces localized French validation error
                view.dispatch_cmd(AppCmd::NewSnippet, None, cx);
                view.submit_modal();
                match &view.modal {
                    ModalKind::NewSnippet { error, .. } => {
                        assert_eq!(
                            error.as_deref(),
                            Some("Le titre et le contenu sont requis.")
                        );
                    }
                    other => panic!("expected NewSnippet error, got {other:?}"),
                }

                // Empty EditText produces localized French validation error
                view.close_modal();
                view.dispatch_cmd(AppCmd::EditSelected, None, cx);
                view.clear_focused_field();
                view.submit_modal();
                match &view.modal {
                    ModalKind::EditText { error, .. } => {
                        assert_eq!(
                            error.as_deref(),
                            Some("Le texte ne peut pas être vide.")
                        );
                    }
                    other => panic!("expected EditText error, got {other:?}"),
                }

                // Empty AddCollection produces localized French validation error
                view.close_modal();
                view.dispatch_cmd(AppCmd::AddCollection, None, cx);
                view.submit_modal();
                match &view.modal {
                    ModalKind::AddCollection { error, .. } => {
                        assert_eq!(
                            error.as_deref(),
                            Some("Le nom de la collection ne peut pas être vide.")
                        );
                    }
                    other => panic!("expected AddCollection error, got {other:?}"),
                }

                // InstallGlobalShortcut produces clean localized toast with zero raw paths/flags
                view.close_modal();
                view.dispatch_cmd(AppCmd::InstallGlobalShortcut, None, cx);
                let toast = view.status_toast.as_deref().unwrap();
                assert!(toast.contains("Alt+Shift+V"));
                assert!(!toast.contains("--quick-paste"));
                assert!(!toast.contains("/boot/"));
                assert!(toast.contains("RenkuOS"));
            });
            draw_win(cx, win);
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

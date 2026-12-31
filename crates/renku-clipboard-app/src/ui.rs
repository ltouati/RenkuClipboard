// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **RenkuClipboard**:
//! - `WindowMode::Main`: 3-pane Clipboard History & Snippets Manager
//! - `WindowMode::QuickPaste`: Compact `Alt+Shift+V` floating picker

use crate::daemon::{
    default_boot_launch_dir, is_autostart_enabled_in, resolve_daemon_binary,
    set_background_capture_in,
};
use crate::icons::{ClipIcon, clip_icon_image};
use crate::shortcuts::install_clipboard_shortcuts;
use gpui::{
    AnyElement, AnyWindowHandle, AppContext, Context, Div, FocusHandle, Focusable, ImageSource,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, img, px, rgb, rgba, size,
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
    HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images, renku_menu_bar_backdrop,
    renku_menu_bar_interactive, renku_popup_menu_items,
};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const MAX_FEED_RENDER_ROWS: usize = 200;
const FEED_VISIBLE_WINDOW: usize = 12;
const QUICK_PASTE_VISIBLE_WINDOW: usize = 9;
const MAX_DISPLAY_SANITIZE_BYTES: usize = 16 * 1024;
const MAX_SEARCH_BYTES: usize = 512;
const MAX_SNIPPET_TITLE_BYTES: usize = 256;
const MAX_COLLECTION_NAME_BYTES: usize = 128;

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
    focus_field: FocusField,
    menu_state: MenuBarState,
    menu_cmds: Vec<Vec<Option<AppCmd>>>,
    context_menu: Option<ContextMenuState>,
    modal: ModalKind,
    status_toast: Option<String>,
    last_sys_count: Option<u32>,
    last_written_hash: Option<String>,
    image_cache: HashMap<String, CachedPng>,
    image_lru_tick: u64,
    evicted_images: Vec<Arc<RenderImage>>,
    now_secs: u64,
    poller_started: bool,
    launch_dir: PathBuf,
    autostart_enabled: bool,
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
            focus_field: if cfg.mode == WindowMode::QuickPaste {
                FocusField::Search
            } else {
                FocusField::None
            },
            menu_state: MenuBarState::new(Vec::new()),
            menu_cmds: Vec::new(),
            context_menu: None,
            modal: ModalKind::None,
            status_toast: None,
            last_sys_count: clipboard_system_count(),
            last_written_hash: None,
            image_cache: HashMap::new(),
            image_lru_tick: 0,
            evicted_images: Vec::new(),
            now_secs,
            poller_started: false,
            launch_dir,
            autostart_enabled,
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
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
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
        })
        .detach();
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
            WindowMode::Main => (1080.0, 660.0),
            WindowMode::QuickPaste => (780.0, 476.0),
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
            self.tr("{n}m ago").replace("{n}", &(diff / 60).to_string())
        } else if diff < 86_400 {
            self.tr("{n}h ago")
                .replace("{n}", &(diff / 3600).to_string())
        } else {
            self.tr("{n}d ago")
                .replace("{n}", &(diff / 86_400).to_string())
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
                    self.status_toast = Some(msg);
                }
                Err(e) => {
                    self.status_toast = Some(e);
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
                    Ok(m) => v.status_toast = Some(m),
                    Err(e) => v.status_toast = Some(e),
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
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(final_text));
        }
        self.last_sys_count = clipboard_system_count();
        self.status_toast = Some(
            if plain {
                self.tr("Copied plain text")
            } else {
                self.tr("Copied to clipboard")
            }
            .to_string(),
        );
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
            self.status_toast = Some(self.tr("Copied to clipboard").to_string());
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
                    self.status_toast = Some("Transformed text exceeds limit".to_string());
                    return;
                }
                if let Some(target) = self.ws.clips.iter_mut().find(|c| c.id == id)
                    && let Err(e) = target.update_text(transformed.clone())
                {
                    self.status_toast = Some(e);
                    return;
                }
                self.persist_ws();
                self.copy_text_to_system(&transformed, false, cx);
                self.status_toast = Some(self.tr("Transformed and copied").to_string());
            }
            Err(e) => {
                self.status_toast = Some(e);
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
            MenuItem::action(self.tr("Privacy & Retention")),
            MenuItem::action(self.tr("Install Global Shortcut (Alt+Shift+V)")),
        ];
        let help_cmds = vec![
            Some(AppCmd::OpenPrivacyModal),
            Some(AppCmd::InstallGlobalShortcut),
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
        self.focus_field = FocusField::None;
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
                self.focus_field = FocusField::SnippetTitle;
            }
            AppCmd::AddCollection => {
                self.modal = ModalKind::AddCollection {
                    name: String::new(),
                    error: None,
                };
                self.focus_field = FocusField::CollectionName;
            }
            AppCmd::ToggleQuickPasteMode => {
                self.close_modal();
                self.mode = match self.mode {
                    WindowMode::Main => WindowMode::QuickPaste,
                    WindowMode::QuickPaste => WindowMode::Main,
                };
                self.feed_scroll_offset = 0;
                self.focus_field = if self.mode == WindowMode::QuickPaste {
                    FocusField::Search
                } else {
                    FocusField::None
                };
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
                    self.status_toast = msgs.into_iter().next();
                }
                Err(e) => {
                    self.status_toast = Some(e);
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
                    self.focus_field = FocusField::EditClipText;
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
                    self.focus_field = FocusField::SnippetTitle;
                }
            }
            AppCmd::DeleteSelected => {
                if let Some(clip) = self.selected_clip().cloned() {
                    let title = clip.preview_title();
                    self.status_toast = None;
                    self.modal = ModalKind::ConfirmAction {
                        action: ConfirmAction::DeleteClip {
                            clip_id: clip.id,
                            title,
                        },
                    };
                    self.focus_field = FocusField::None;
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
                self.status_toast = None;
                self.modal = ModalKind::ConfirmAction {
                    action: ConfirmAction::ClearUnpinned { count },
                };
                self.focus_field = FocusField::None;
            }
            AppCmd::ClearAll => {
                let count = self.ws.clips.len();
                self.status_toast = None;
                self.modal = ModalKind::ConfirmAction {
                    action: ConfirmAction::ClearAll { count },
                };
                self.focus_field = FocusField::None;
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
                self.focus_field = FocusField::None;
            }
            AppCmd::FocusSearch => {
                self.focus_field = FocusField::Search;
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
                        self.focus_field = FocusField::SnippetTitle;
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
                            self.focus_field = FocusField::Search;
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
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some("Title and content are required.".to_string()),
                    };
                    return;
                }
                if body.len() > MAX_TEXT_CLIP_BYTES {
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some("Snippet exceeds maximum allowed size.".to_string()),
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
                        self.modal = ModalKind::NewSnippet {
                            title,
                            body,
                            collection_id,
                            editing_clip_id,
                            error: Some(e),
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
                        self.modal = ModalKind::NewSnippet {
                            title,
                            body,
                            collection_id,
                            editing_clip_id,
                            error: Some(e),
                        };
                    }
                }
            }
            ModalKind::EditText { clip_id, text, .. } => {
                if text.trim().is_empty() {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some("Text cannot be empty.".to_string()),
                    };
                    return;
                }
                if text.len() > MAX_TEXT_CLIP_BYTES {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some("Text exceeds maximum allowed size.".to_string()),
                    };
                    return;
                }
                if let Some(c) = self.ws.clips.iter_mut().find(|c| c.id == clip_id)
                    && let Err(e) = c.update_text(text.clone())
                {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some(e),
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
                        Err("Collection name cannot be empty.".to_string())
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
                        self.modal = ModalKind::AddCollection {
                            name,
                            error: Some(e),
                        };
                    }
                }
            }
            ModalKind::ConfirmAction { action } => {
                self.execute_confirmed_action(action);
            }
            ModalKind::Privacy | ModalKind::None => self.close_modal(),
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
                self.focus_field = FocusField::None;
                cx.notify();
                return;
            }
        }

        // Active modal text input (all global shortcuts are guarded while a modal is open)
        if self.modal != ModalKind::None {
            if accel && !mods.shift && key.eq_ignore_ascii_case("v") {
                if self.paste_into_focused_field(cx) {
                    cx.notify();
                }
                return;
            }
            if key == "enter" && mods.shift {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.push('\n');
                        cx.notify();
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.push('\n');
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
                    self.focus_field = match self.focus_field {
                        FocusField::SnippetTitle => FocusField::SnippetBody,
                        _ => FocusField::SnippetTitle,
                    };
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
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
                && self.insert_text_into_focused_field(ch)
            {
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

        // Quick-Paste 1..9 instant pick when search is empty (aligned to visible scrolled window)
        if self.mode == WindowMode::QuickPaste
            && self.search_query.is_empty()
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
                cx.quit();
                return;
            }
        }

        // Search input typing
        if in_search {
            if key == "backspace" {
                self.search_query.pop();
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
                && self.insert_text_into_focused_field(ch)
            {
                cx.notify();
            }
        }
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1F2227 } else { 0xF3F4F6 };
        let card_bg = if dark { 0x262A31 } else { 0xFFFFFF };
        let border = if dark { 0x34383F } else { 0xDCDFE4 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = self.accent_color();
        let (sel_bg, sel_fg) = self.sel_tint_colors();

        let rows: Vec<(SidebarFilter, ClipIcon, &str, usize)> = vec![
            (
                SidebarFilter::All,
                ClipIcon::AllClips,
                self.tr("All Clips"),
                self.ws.count_all(),
            ),
            (
                SidebarFilter::Pinned,
                ClipIcon::Pin,
                self.tr("Pinned"),
                self.ws.count_pinned(),
            ),
            (
                SidebarFilter::Kind(ClipKind::Text),
                ClipIcon::Text,
                self.tr("Text"),
                self.ws.count_kind(ClipKind::Text),
            ),
            (
                SidebarFilter::Kind(ClipKind::Image),
                ClipIcon::Image,
                self.tr("Images"),
                self.ws.count_kind(ClipKind::Image),
            ),
            (
                SidebarFilter::Kind(ClipKind::Link),
                ClipIcon::Link,
                self.tr("Links"),
                self.ws.count_kind(ClipKind::Link),
            ),
            (
                SidebarFilter::Kind(ClipKind::Code),
                ClipIcon::Code,
                self.tr("Code"),
                self.ws.count_kind(ClipKind::Code),
            ),
            (
                SidebarFilter::Kind(ClipKind::Color),
                ClipIcon::Color,
                self.tr("Colors"),
                self.ws.count_kind(ClipKind::Color),
            ),
        ];

        let mut history_list = div().flex().flex_col().gap(px(2.0));
        for (idx, (filt, icon, label, count)) in rows.into_iter().enumerate() {
            let active = self.filter == filt;
            let row_fg = if active { sel_fg } else { fg };
            let icon_col = if active { accent } else { muted };
            let row_bg = if active { sel_bg } else { bg };
            let filt_click = filt.clone();

            history_list = history_list.child(
                div()
                    .id(("sb-hist", idx))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(row_bg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt_click.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .child(
                                img(clip_icon_image(icon, 16, icon_col))
                                    .w(px(self.s(14.0)))
                                    .h(px(self.s(14.0))),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(row_fg))
                                    .child(SharedString::from(label.to_string())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(if active { sel_fg } else { muted }))
                            .child(SharedString::from(count.to_string())),
                    ),
            );
        }

        let mut col_list = div().flex().flex_col().gap(px(2.0));
        for (idx, col) in self.ws.collections.clone().into_iter().enumerate() {
            let filt = SidebarFilter::Collection(col.id.clone());
            let active = self.filter == filt;
            let cnt = self.ws.count_collection(&col.id);
            let dot_col = col.color_u32();
            let display_name = self.tr(&col.name).to_string();

            col_list = col_list.child(
                div()
                    .id(("sb-col", idx))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(if active { sel_bg } else { bg }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .child(
                                div()
                                    .w(px(self.s(8.0)))
                                    .h(px(self.s(8.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(dot_col)),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(if active { sel_fg } else { fg }))
                                    .child(SharedString::from(display_name)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(if cnt > 0 {
                                cnt.to_string()
                            } else {
                                String::new()
                            })),
                    ),
            );
        }

        let total = self.ws.count_all();
        let unit = if total == 1 {
            self.tr("item")
        } else {
            self.tr("items")
        };
        let status_dot = if self.ws.privacy.paused {
            0x9A9FA8
        } else {
            0x22A055
        };
        let status_line = if self.ws.privacy.paused {
            format!("{} · {total} {unit}", self.tr("Paused"))
        } else {
            format!("{} · {total} {unit}", self.tr("Capturing"))
        };

        div()
            .w(px(self.s(204.0)))
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .bg(rgb(bg))
            .border_r_1()
            .border_color(rgb(border))
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .p(px(self.s(10.0)))
                    .gap(px(self.s(14.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(4.0)))
                            .child(
                                div()
                                    .px(px(self.s(10.0)))
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(self.tr("HISTORY").to_string())),
                            )
                            .child(history_list),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(4.0)))
                            .child(
                                div()
                                    .px(px(self.s(10.0)))
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(self.tr("SNIPPETS").to_string())),
                            )
                            .child(col_list)
                            .child(
                                div()
                                    .id("btn-add-collection")
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(5.0)))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(muted))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, w, cx| {
                                            v.dispatch_cmd(AppCmd::AddCollection, Some(w), cx);
                                        }),
                                    )
                                    .child(SharedString::from(
                                        self.tr("+ Add Collection").to_string(),
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .p(px(self.s(10.0)))
                    .border_t_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .id("sb-status-privacy")
                            .flex()
                            .flex_col()
                            .gap(px(self.s(3.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(8.0)))
                            .rounded(px(7.0))
                            .bg(rgb(card_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, w, cx| {
                                    v.dispatch_cmd(AppCmd::OpenPrivacyModal, Some(w), cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(self.s(6.0)))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(self.s(7.0)))
                                            .h(px(self.s(7.0)))
                                            .rounded(px(4.0))
                                            .bg(rgb(status_dot)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(self.s(11.5)))
                                            .text_color(rgb(fg))
                                            .child(SharedString::from(status_line)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(match (
                                        self.autostart_enabled,
                                        self.ws.privacy.exclude_passwords,
                                    ) {
                                        (true, true) => format!(
                                            "{} · {}",
                                            self.tr("Background at boot"),
                                            self.tr("Passwords excluded")
                                        ),
                                        (true, false) => {
                                            self.tr("Background at boot").to_string()
                                        }
                                        (false, true) => {
                                            self.tr("Passwords excluded").to_string()
                                        }
                                        (false, false) => {
                                            self.tr("Privacy & Retention").to_string()
                                        }
                                    })),
                            ),
                    ),
            )
    }

    fn render_clip_row(
        &mut self,
        idx: usize,
        clip: &ClipEntry,
        selected: bool,
        quick_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let dark = self.is_dark();
        let bg = if selected {
            self.sel_tint_colors().0
        } else if dark {
            0x1A1C20
        } else {
            0xFFFFFF
        };
        let border = if dark { 0x2C3038 } else { 0xECEEF2 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = self.accent_color();

        let id_left = clip.id.clone();
        let id_right = clip.id.clone();

        let leading: Option<AnyElement> = if let Some(qidx) = quick_index {
            let badge_bg = if dark { 0x2A2E36 } else { 0xF3F4F6 };
            let badge_bd = if dark { 0x454B57 } else { 0xD2D6DC };
            Some(
                div()
                    .w(px(self.s(22.0)))
                    .h(px(self.s(22.0)))
                    .rounded(px(4.0))
                    .bg(rgb(badge_bg))
                    .border_1()
                    .border_color(rgb(badge_bd))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from((qidx + 1).to_string()))
                    .into_any_element(),
            )
        } else if let Some(swatch) = clip.color_rgb() {
            Some(
                div()
                    .w(px(self.s(26.0)))
                    .h(px(self.s(26.0)))
                    .rounded(px(5.0))
                    .bg(rgb(swatch))
                    .border_1()
                    .border_color(rgb(border))
                    .into_any_element(),
            )
        } else if clip.kind == ClipKind::Image {
            if let Some(render_img) = self.decode_clip_image(clip) {
                Some(
                    div()
                        .w(px(self.s(28.0)))
                        .h(px(self.s(24.0)))
                        .rounded(px(4.0))
                        .overflow_hidden()
                        .border_1()
                        .border_color(rgb(border))
                        .child(
                            img(ImageSource::Render(render_img))
                                .w(px(self.s(28.0)))
                                .h(px(self.s(24.0))),
                        )
                        .into_any_element(),
                )
            } else {
                Some(
                    img(clip_icon_image(ClipIcon::DemoThumb, 28, muted))
                        .w(px(self.s(28.0)))
                        .h(px(self.s(24.0)))
                        .into_any_element(),
                )
            }
        } else if clip.pinned {
            Some(
                img(clip_icon_image(ClipIcon::Pin, 14, 0xE69B00))
                    .w(px(self.s(14.0)))
                    .h(px(self.s(14.0)))
                    .into_any_element(),
            )
        } else {
            None
        };

        let title = clip.preview_title();
        let age = self.format_age(clip.created_at);

        let mut meta_parts = Vec::new();
        if let Some(sec) = clip.secondary_summary() {
            if clip.snippet_title.is_some() {
                meta_parts.push(sec);
            } else {
                meta_parts.push(self.tr(clip.kind.label_key()).to_string());
                meta_parts.push(sec);
                meta_parts.push(age);
            }
        } else {
            meta_parts.push(self.tr(clip.kind.label_key()).to_string());
            meta_parts.push(age);
            if let Some(ref src) = clip.source_app {
                meta_parts.push(src.clone());
            }
        }
        let subtitle = meta_parts.join(" · ");

        let mut row_content = div()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(self.s(10.0)))
            .px(px(self.s(12.0)))
            .py(px(if quick_index.is_some() {
                self.s(6.5)
            } else {
                self.s(8.5)
            }))
            .overflow_hidden();

        if let Some(lead) = leading {
            row_content = row_content.child(lead);
        }

        if quick_index.is_some() {
            if let Some(swatch) = clip.color_rgb() {
                row_content = row_content.child(
                    div()
                        .w(px(self.s(20.0)))
                        .h(px(self.s(20.0)))
                        .rounded(px(4.0))
                        .bg(rgb(swatch))
                        .border_1()
                        .border_color(rgb(border)),
                );
            } else if clip.kind == ClipKind::Image {
                if let Some(render_img) = self.decode_clip_image(clip) {
                    row_content = row_content.child(
                        img(ImageSource::Render(render_img))
                            .w(px(self.s(22.0)))
                            .h(px(self.s(18.0))),
                    );
                } else {
                    row_content = row_content.child(
                        img(clip_icon_image(ClipIcon::DemoThumb, 22, muted))
                            .w(px(self.s(22.0)))
                            .h(px(self.s(18.0))),
                    );
                }
            }
        }

        row_content = row_content.child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .overflow_hidden()
                .child(
                    div()
                        .text_size(px(self.s(12.5)))
                        .text_color(rgb(fg))
                        .overflow_hidden()
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .text_size(px(self.s(11.0)))
                        .text_color(rgb(muted))
                        .overflow_hidden()
                        .child(SharedString::from(subtitle)),
                ),
        );

        let allow_ctx = self.mode == WindowMode::Main;

        div()
            .id(("clip-row", idx))
            .flex()
            .w_full()
            .bg(rgb(bg))
            .border_b_1()
            .border_color(rgb(border))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, ev: &MouseDownEvent, _w, cx| {
                    v.selected_clip_id = Some(id_left.clone());
                    v.context_menu = None;
                    v.focus_field = FocusField::None;
                    if ev.click_count >= 2 {
                        v.copy_clip_by_id(&id_left, ev.modifiers.shift, cx);
                        if v.mode == WindowMode::QuickPaste {
                            cx.quit();
                            return;
                        }
                    }
                    v.rebuild_menus();
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                    if !allow_ctx {
                        return;
                    }
                    v.selected_clip_id = Some(id_right.clone());
                    let raw_x = f32::from(ev.position.x);
                    let raw_y = f32::from(ev.position.y);
                    if raw_x.is_finite() && raw_y.is_finite() {
                        let vp = window.viewport_size();
                        let max_x = (f32::from(vp.width) - v.s(220.0)).max(8.0);
                        let max_y = (f32::from(vp.height) - v.s(230.0)).max(8.0);
                        v.context_menu = Some(ContextMenuState {
                            x: raw_x.clamp(8.0, max_x),
                            y: raw_y.clamp(8.0, max_y),
                            clip_id: id_right.clone(),
                        });
                    }
                    v.rebuild_menus();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(3.0))
                    .h_full()
                    .bg(rgb(if selected { accent } else { bg })),
            )
            .child(row_content)
    }

    fn render_feed(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1A1C20 } else { 0xFFFFFF };
        let border = if dark { 0x34383F } else { 0xDCDFE4 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.48);

        let all_clips: Vec<ClipEntry> = self
            .ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .cloned()
            .collect();
        let total = all_clips.len();
        let max_off = total.saturating_sub(FEED_VISIBLE_WINDOW);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
        let start = self.feed_scroll_offset;
        let end = (start + FEED_VISIBLE_WINDOW).min(total);
        let sel_id = self.selected_clip_id.clone();

        let mut list = div()
            .id("clip-feed-scroll")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_scroll(cx.listener(move |v, ev: &ScrollEvent, _w, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(pt) => -pt.y,
                    ScrollDelta::Pixels(pt) => -f32::from(pt.y) / 36.0,
                };
                if dy.is_finite() && dy.abs() > 0.05 {
                    let step = if dy > 0.0 { 1isize } else { -1isize };
                    let count = v.visible_clip_ids().len();
                    let max_scroll = count.saturating_sub(FEED_VISIBLE_WINDOW) as isize;
                    v.feed_scroll_offset =
                        (v.feed_scroll_offset as isize + step).clamp(0, max_scroll) as usize;
                    cx.notify();
                }
            }));

        if all_clips.is_empty() {
            list = list.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(self.s(24.0)))
                    .gap(px(self.s(6.0)))
                    .child(
                        div()
                            .text_size(px(self.s(13.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(
                                self.tr("No clips match your filter.").to_string(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                self.tr("Copy text, links, code, colors, or images to build your clipboard history.")
                                    .to_string(),
                            )),
                    ),
            );
        } else {
            let today_cutoff = self.now_secs.saturating_sub(86_400);
            let mut showed_pinned_hdr = false;
            let mut showed_today_hdr = false;
            let mut showed_earlier_hdr = false;

            for (idx, clip) in all_clips[start..end].iter().enumerate() {
                let abs_idx = start + idx;
                if clip.pinned && !showed_pinned_hdr {
                    showed_pinned_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("PINNED").to_string())),
                    );
                } else if !clip.pinned && clip.created_at >= today_cutoff && !showed_today_hdr {
                    showed_today_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("TODAY").to_string())),
                    );
                } else if !clip.pinned && clip.created_at < today_cutoff && !showed_earlier_hdr {
                    showed_earlier_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("EARLIER").to_string())),
                    );
                }
                let is_sel = sel_id.as_deref() == Some(clip.id.as_str());
                let row = self.render_clip_row(abs_idx, clip, is_sel, None, cx);
                list = list.child(row);
            }
        }

        div()
            .w(px(self.s(344.0)))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .border_r_1()
            .border_color(rgb(border))
            .child(list)
            .child(
                div()
                    .px(px(self.s(14.0)))
                    .py(px(self.s(8.0)))
                    .border_t_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from(
                        self.tr("Enter Copy  ·  Shift+Enter Plain Text").to_string(),
                    )),
            )
    }

    fn render_inspector(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1E2025 } else { 0xFFFFFF };
        let card_bg = if dark { 0x252830 } else { 0xF8F9FB };
        let border = if dark { 0x34383F } else { 0xE2E5EA };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = self.accent_color();
        let (badge_bg, badge_fg) = self.sel_tint_colors();

        let Some(clip) = self.selected_clip().cloned() else {
            return div()
                .flex_1()
                .h_full()
                .bg(rgb(bg))
                .flex()
                .items_center()
                .justify_center()
                .p(px(self.s(24.0)))
                .text_size(px(self.s(12.5)))
                .text_color(rgb(muted))
                .child(SharedString::from(
                    self.tr("Select a clip to preview details and quick transforms.")
                        .to_string(),
                ));
        };

        let pin_label = if clip.pinned {
            self.tr("Unpin")
        } else {
            self.tr("Pin")
        };
        let is_image = clip.kind == ClipKind::Image;

        let mut action_btns = div().flex().items_center().gap(px(self.s(6.0))).child(
            div()
                .id("insp-copy")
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
                        v.dispatch_cmd(AppCmd::CopySelected, Some(w), cx);
                    }),
                )
                .child(SharedString::from(self.tr("Copy").to_string())),
        );

        if !is_image {
            action_btns = action_btns.child(
                div()
                    .id("insp-plain")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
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

        action_btns = action_btns.child(
            div()
                .id("insp-pin")
                .px(px(self.s(10.0)))
                .py(px(self.s(5.0)))
                .rounded(px(6.0))
                .bg(rgb(card_bg))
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
                .child(SharedString::from(pin_label.to_string())),
        );

        if !is_image {
            action_btns = action_btns.child(
                div()
                    .id("insp-snip")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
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

        let age_label = self.format_age(clip.created_at);
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(8.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(4.0))
                    .child(
                        div()
                            .px(px(self.s(8.0)))
                            .py(px(self.s(2.0)))
                            .rounded(px(4.0))
                            .bg(rgb(badge_bg))
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(badge_fg))
                            .child(SharedString::from(
                                self.tr(clip.kind.label_key()).to_string(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(if is_image {
                                format!(
                                    "{}×{} PNG · {age_label}",
                                    clip.image_width.unwrap_or(0),
                                    clip.image_height.unwrap_or(0)
                                )
                            } else {
                                format!(
                                    "{age_label} · {} {}",
                                    clip.char_count(),
                                    self.tr("characters")
                                )
                            })),
                    ),
            )
            .child(action_btns);

        // Rich Preview Card (bounded prefix sanitize prevents 2 MiB per-frame stall)
        let preview_card: Div = if let Some(parsed) = parse_color(&clip.text) {
            let hex_val = parsed.hex.clone();
            let rgb_val = parsed.rgb_label.clone();
            let hsl_val = parsed.hsl_label.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(self.s(10.0)))
                .p(px(self.s(12.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .child(
                    div()
                        .w_full()
                        .h(px(self.s(76.0)))
                        .rounded(px(6.0))
                        .bg(rgb(parsed.rgb_u32))
                        .border_1()
                        .border_color(rgb(border)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("copy-hex")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&hex_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(format!(
                                    "{}: {}",
                                    self.tr("Copy HEX"),
                                    parsed.hex
                                ))),
                        )
                        .child(
                            div()
                                .id("copy-rgb")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&rgb_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(parsed.rgb_label)),
                        )
                        .child(
                            div()
                                .id("copy-hsl")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&hsl_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(parsed.hsl_label)),
                        ),
                )
        } else if is_image {
            let mut card = div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .p(px(self.s(14.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .min_h(px(self.s(130.0)));
            if let Some(render_img) = self.decode_clip_image(&clip) {
                card = card.child(
                    img(ImageSource::Render(render_img))
                        .w(px(self.s(260.0)))
                        .h(px(self.s(150.0))),
                );
            } else {
                card = card.child(
                    img(clip_icon_image(ClipIcon::DemoThumb, 64, muted))
                        .w(px(self.s(120.0)))
                        .h(px(self.s(84.0))),
                );
            }
            card
        } else {
            let bounded = prefix_utf8_bytes(&clip.text, MAX_DISPLAY_SANITIZE_BYTES);
            let safe = sanitize_display_text(bounded, true);
            let mut lines_box = div()
                .flex()
                .flex_col()
                .gap(px(self.s(3.0)))
                .p(px(self.s(12.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .min_h(px(self.s(86.0)));

            for (i, line) in safe.lines().take(60).enumerate() {
                if clip.kind == ClipKind::Code {
                    lines_box = lines_box.child(
                        div()
                            .flex()
                            .gap(px(self.s(10.0)))
                            .text_size(px(self.s(12.0)))
                            .child(
                                div()
                                    .w(px(self.s(18.0)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from((i + 1).to_string())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(truncate_chars(line, 100))),
                            ),
                    );
                } else {
                    lines_box = lines_box.child(
                        div()
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(truncate_chars(line, 110))),
                    );
                }
            }
            lines_box
        };

        let transforms_ops = [
            QuickTransform::TrimWhitespace,
            QuickTransform::Uppercase,
            QuickTransform::Lowercase,
            QuickTransform::FormatJson,
            QuickTransform::UrlDecode,
            QuickTransform::OneLine,
        ];
        let mut transform_row = div().flex().flex_wrap().gap(px(self.s(6.0)));
        for (idx, op) in transforms_ops.into_iter().enumerate() {
            let lbl = self.tr(op.label_key()).to_string();
            transform_row = transform_row.child(
                div()
                    .id(("qtr", idx))
                    .px(px(self.s(9.0)))
                    .py(px(self.s(4.0)))
                    .rounded(px(5.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.apply_quick_transform(op, cx);
                            cx.notify();
                        }),
                    )
                    .child(SharedString::from(lbl)),
            );
        }

        let line_unit = if clip.line_count() == 1 {
            self.tr("line")
        } else {
            self.tr("lines")
        };
        let length_str = if is_image {
            let kb = clip.image_bytes.unwrap_or(0) / 1024;
            format!(
                "{}×{} · {} KB",
                clip.image_width.unwrap_or(0),
                clip.image_height.unwrap_or(0),
                kb.max(1)
            )
        } else {
            format!(
                "{} {} · {} {}",
                clip.char_count(),
                self.tr("characters"),
                clip.line_count(),
                line_unit
            )
        };
        let collection_str = clip
            .snippet_collection
            .as_deref()
            .and_then(|id| self.ws.collection_name(id))
            .map(|n| self.tr(n).to_string())
            .unwrap_or_else(|| self.tr("History").to_string());

        let detail_rows: Vec<(&str, String)> = vec![
            (
                self.tr("Type"),
                self.tr(clip.kind.detail_type_key()).to_string(),
            ),
            (
                if is_image {
                    self.tr("Dimensions")
                } else {
                    self.tr("Length")
                },
                length_str,
            ),
            (self.tr("Captured"), age_label),
            (self.tr("Collection"), collection_str),
        ];

        let mut details_card = div()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .bg(rgb(card_bg))
            .border_1()
            .border_color(rgb(border));

        for (i, (k, val)) in detail_rows.into_iter().enumerate() {
            let mut r = div()
                .flex()
                .items_center()
                .px(px(self.s(12.0)))
                .py(px(self.s(7.0)))
                .text_size(px(self.s(12.0)));
            if i > 0 {
                r = r.border_t_1().border_color(rgb(border));
            }
            details_card = details_card.child(
                r.child(
                    div()
                        .w(px(self.s(110.0)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(k.to_string())),
                )
                .child(
                    div()
                        .flex_1()
                        .text_color(rgb(fg))
                        .child(SharedString::from(val)),
                ),
            );
        }

        let mut body = div()
            .id("inspector-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p(px(self.s(16.0)))
            .gap(px(self.s(14.0)))
            .child(header)
            .child(preview_card);

        if !is_image {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(6.0)))
                    .child(
                        div()
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("QUICK TRANSFORMS").to_string())),
                    )
                    .child(transform_row),
            );
        }

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(self.s(6.0)))
                .child(
                    div()
                        .text_size(px(self.s(10.5)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(self.tr("DETAILS").to_string())),
                )
                .child(details_card),
        );

        let mut footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(self.s(16.0)))
            .py(px(self.s(10.0)))
            .border_t_1()
            .border_color(rgb(border))
            .child(
                div()
                    .id("insp-delete")
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(0xD9383A))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, w, cx| {
                            v.dispatch_cmd(AppCmd::DeleteSelected, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Delete").to_string())),
            );

        if !is_image {
            footer = footer.child(
                div()
                    .id("insp-edit")
                    .px(px(self.s(11.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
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
        }

        div()
            .flex_1()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .bg(rgb(bg))
            .child(body)
            .child(footer)
    }

    fn render_quick_paste(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1D1F24 } else { 0xFFFFFF };
        let chrome_bg = if dark { 0x252830 } else { 0xF5F6F8 };
        let border = if dark { 0x353942 } else { 0xD2D6DC };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = self.accent_color();
        let (_tab_sel_bg, tab_sel_fg) = self.sel_tint_colors();

        let tabs = [
            (SidebarFilter::All, self.tr("All")),
            (SidebarFilter::Pinned, self.tr("Pinned")),
            (SidebarFilter::Kind(ClipKind::Image), self.tr("Images")),
            (SidebarFilter::Kind(ClipKind::Code), self.tr("Code")),
            (SidebarFilter::Kind(ClipKind::Color), self.tr("Colors")),
            (SidebarFilter::SnippetsAll, self.tr("Snippets")),
        ];

        let mut tab_bar = div().flex().items_center().gap(px(self.s(14.0)));
        for (i, (filt, lbl)) in tabs.into_iter().enumerate() {
            let active = self.filter == filt;
            tab_bar = tab_bar.child(
                div()
                    .id(("qp-tab", i))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(self.s(4.0)))
                    .pt(px(self.s(2.0)))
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
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(if active { tab_sel_fg } else { muted }))
                            .child(SharedString::from(lbl.to_string())),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(2.0))
                            .rounded(px(1.0))
                            .bg(rgb(if active { accent } else { chrome_bg })),
                    ),
            );
        }

        let all_clips: Vec<ClipEntry> = self
            .ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .cloned()
            .collect();
        let total = all_clips.len();
        let max_off = total.saturating_sub(QUICK_PASTE_VISIBLE_WINDOW);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
        let start = self.feed_scroll_offset;
        let end = (start + QUICK_PASTE_VISIBLE_WINDOW).min(total);
        let sel_id = self.selected_clip_id.clone();

        let mut left_list = div()
            .id("qp-feed-scroll")
            .w(px(self.s(360.0)))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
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
                    let count = v.visible_clip_ids().len();
                    let max_scroll = count.saturating_sub(QUICK_PASTE_VISIBLE_WINDOW) as isize;
                    v.feed_scroll_offset =
                        (v.feed_scroll_offset as isize + step).clamp(0, max_scroll) as usize;
                    cx.notify();
                }
            }));

        for (idx, clip) in all_clips[start..end].iter().enumerate() {
            let abs_idx = start + idx;
            let is_sel = sel_id.as_deref() == Some(clip.id.as_str());
            let row = self.render_clip_row(abs_idx, clip, is_sel, Some(idx), cx);
            left_list = left_list.child(row);
        }

        let sel = self.selected_clip().cloned();
        let right_preview = if let Some(clip) = sel {
            let card_bg = if dark { 0x252830 } else { 0xF8F9FB };
            let is_image = clip.kind == ClipKind::Image;
            let preview_inner: Div = if let Some(parsed) = parse_color(&clip.text) {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(8.0)))
                    .child(
                        div()
                            .w_full()
                            .h(px(self.s(64.0)))
                            .rounded(px(6.0))
                            .bg(rgb(parsed.rgb_u32))
                            .border_1()
                            .border_color(rgb(border)),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(format!(
                                "{}  ·  {}",
                                parsed.hex, parsed.rgb_label
                            ))),
                    )
            } else if is_image {
                let mut img_box = div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(self.s(10.0)))
                    .rounded(px(8.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border));
                if let Some(render_img) = self.decode_clip_image(&clip) {
                    img_box = img_box.child(
                        img(ImageSource::Render(render_img))
                            .w(px(self.s(220.0)))
                            .h(px(self.s(130.0))),
                    );
                } else {
                    img_box = img_box.child(
                        img(clip_icon_image(ClipIcon::DemoThumb, 64, muted))
                            .w(px(self.s(110.0)))
                            .h(px(self.s(76.0))),
                    );
                }
                img_box
            } else if clip.kind == ClipKind::Code {
                let bounded = prefix_utf8_bytes(&clip.text, 4096);
                let safe = sanitize_display_text(bounded, true);
                let mut code_box = div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(3.0)))
                    .p(px(self.s(12.0)))
                    .rounded(px(8.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border));
                for (ln, line) in safe.lines().take(14).enumerate() {
                    code_box = code_box.child(
                        div()
                            .flex()
                            .gap(px(self.s(10.0)))
                            .text_size(px(self.s(11.5)))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(self.s(18.0)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from((ln + 1).to_string())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(truncate_chars(line, 120))),
                            ),
                    );
                }
                code_box
            } else {
                let bounded = prefix_utf8_bytes(&clip.text, 4096);
                let safe = sanitize_display_text(bounded, true);
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .p(px(self.s(12.0)))
                    .rounded(px(8.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .child(SharedString::from(truncate_chars(&safe, 720)))
            };

            let pin_txt = if clip.pinned {
                self.tr("Unpin")
            } else {
                self.tr("Pin")
            };

            let age = self.format_age(clip.created_at);
            let meta_line = if is_image {
                format!(
                    "{} · {}×{} · {age}",
                    self.tr(clip.kind.label_key()),
                    clip.image_width.unwrap_or(0),
                    clip.image_height.unwrap_or(0),
                )
            } else {
                format!(
                    "{} · {} {} · {age}",
                    self.tr(clip.kind.label_key()),
                    clip.char_count(),
                    self.tr("characters"),
                )
            };

            let mut btns = div().flex().flex_wrap().gap(px(self.s(8.0))).child(
                div()
                    .id("qp-copy")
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
                            v.dispatch_cmd(AppCmd::CopySelected, Some(w), cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Copy").to_string())),
            );
            if !is_image {
                btns = btns.child(
                    div()
                        .id("qp-plain")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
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
            btns = btns
                .child(
                    div()
                        .id("qp-pin")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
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
                        .child(SharedString::from(pin_txt.to_string())),
                )
                .child(
                    div()
                        .id("qp-full")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(12.0)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, w, cx| {
                                v.dispatch_cmd(AppCmd::ToggleQuickPasteMode, Some(w), cx);
                            }),
                        )
                        .child(SharedString::from(
                            self.tr("Open Full Window").to_string(),
                        )),
                );

            div()
                .flex_1()
                .h_full()
                .min_h_0()
                .flex()
                .flex_col()
                .justify_between()
                .p(px(self.s(16.0)))
                .gap(px(self.s(12.0)))
                .child(preview_inner)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(self.s(10.0)))
                        .child(
                            div()
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(muted))
                                .child(SharedString::from(meta_line)),
                        )
                        .child(btns),
                )
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(self.s(12.0)))
                .text_color(rgb(muted))
                .child(SharedString::from(
                    self.tr("No clips match your filter.").to_string(),
                ))
        };

        let search_placeholder = if self.search_query.is_empty() {
            self.tr("Type to filter clipboard history…").to_string()
        } else {
            format!("{}|", sanitize_display_text(&self.search_query, false))
        };

        let mut footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(self.s(14.0)))
            .py(px(self.s(8.0)))
            .bg(rgb(chrome_bg))
            .border_t_1()
            .border_color(rgb(border))
            .child(
                div()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from(
                        self.tr("Up/Down Navigate  ·  Enter Copy  ·  Shift+Enter Plain Text  ·  1-9 Quick Pick  ·  Esc Close")
                            .to_string(),
                    )),
            );

        if self.ws.privacy.exclude_passwords {
            footer = footer.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(5.0)))
                    .child(
                        img(clip_icon_image(ClipIcon::Check, 12, 0x22A055))
                            .w(px(self.s(12.0)))
                            .h(px(self.s(12.0))),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                self.tr("Passwords excluded").to_string(),
                            )),
                    ),
            );
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(8.0)))
                    .px(px(self.s(14.0)))
                    .pt(px(self.s(12.0)))
                    .pb(px(self.s(6.0)))
                    .bg(rgb(chrome_bg))
                    .border_b_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .id("qp-search")
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .px(px(self.s(11.0)))
                            .py(px(self.s(7.0)))
                            .rounded(px(7.0))
                            .bg(rgb(bg))
                            .border_1()
                            .border_color(rgb(accent))
                            .child(
                                img(clip_icon_image(ClipIcon::Search, 14, muted))
                                    .w(px(self.s(14.0)))
                                    .h(px(self.s(14.0))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(self.s(13.0)))
                                    .text_color(rgb(if self.search_query.is_empty() {
                                        muted
                                    } else {
                                        fg
                                    }))
                                    .child(SharedString::from(search_placeholder)),
                            ),
                    )
                    .child(tab_bar),
            )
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
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(7.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(if title_focused { accent } else { border }))
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.focus_field = FocusField::SnippetTitle;
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(if title_focused {
                                        format!("{disp_title}|")
                                    } else if disp_title.is_empty() {
                                        " ".to_string()
                                    } else {
                                        disp_title
                                    })),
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
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.focus_field = FocusField::SnippetBody;
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(if body_focused {
                                        format!("{disp_body}|")
                                    } else if disp_body.is_empty() {
                                        " ".to_string()
                                    } else {
                                        disp_body
                                    })),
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
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.focus_field = FocusField::EditClipText;
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(SharedString::from(if focused {
                                format!("{disp_text}|")
                            } else if disp_text.is_empty() {
                                " ".to_string()
                            } else {
                                disp_text
                            })),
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
                            .px(px(self.s(10.0)))
                            .py(px(self.s(7.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(if focused { accent } else { border }))
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(if disp_name.is_empty() && !focused {
                                muted
                            } else {
                                fg
                            }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.focus_field = FocusField::CollectionName;
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(SharedString::from(if focused {
                                format!("{disp_name}|")
                            } else if disp_name.is_empty() {
                                self.tr("Collection Name").to_string()
                            } else {
                                disp_name
                            })),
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
        for evicted in drain_evicted_aa_images() {
            let _ = window.drop_image(evicted);
        }
        for evicted in self.evicted_images.drain(..) {
            let _ = window.drop_image(evicted);
        }

        if self.mode == WindowMode::QuickPaste {
            let qp = self.render_quick_paste(cx);
            let mut root_qp = div()
                .id("clipboard-root-qp")
                .track_focus(&self.focus_handle)
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(cx.listener(Self::handle_key_down))
                .child(qp);
            if let Some(toast) = self.render_status_toast() {
                root_qp = root_qp.child(toast);
            }
            return root_qp;
        }

        let dark = self.is_dark();
        let bg_chrome = if dark { 0x262930 } else { 0xEFEFF1 };
        let border = if dark { 0x353942 } else { 0xD2D6DC };
        let input_bg = if dark { 0x1A1C21 } else { 0xFFFFFF };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg_chrome, 0.45);
        let accent = self.accent_color();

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

        // 2. Clean Apple x RenkuOS Toolbar (spacious search + Pause + New Snippet;
        //    unified type filters live cleanly in the left sidebar)
        let search_focused = self.focus_field == FocusField::Search;
        let search_text = if self.search_query.is_empty() {
            if search_focused {
                "|".to_string()
            } else {
                self.tr("Search clipboard history…").to_string()
            }
        } else {
            let clean = sanitize_display_text(&self.search_query, false);
            if search_focused {
                format!("{clean}|")
            } else {
                clean
            }
        };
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

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(10.0)))
            .px(px(self.s(12.0)))
            .py(px(self.s(8.0)))
            .bg(rgb(bg_chrome))
            .border_b_1()
            .border_color(rgb(border))
            .child(
                div()
                    .id("tb-search")
                    .w(px(self.s(340.0)))
                    .flex()
                    .items_center()
                    .gap(px(self.s(7.0)))
                    .px(px(self.s(10.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(input_bg))
                    .border_1()
                    .border_color(rgb(if self.focus_field == FocusField::Search {
                        accent
                    } else {
                        border
                    }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.focus_field = FocusField::Search;
                            cx.notify();
                        }),
                    )
                    .child(
                        img(clip_icon_image(ClipIcon::Search, 13, muted))
                            .w(px(self.s(13.0)))
                            .h(px(self.s(13.0))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(if self.search_query.is_empty() && !search_focused {
                                muted
                            } else {
                                fg
                            }))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(SharedString::from(search_text)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(8.0)))
                    .child(
                        div()
                            .id("tb-pause")
                            .flex()
                            .items_center()
                            .gap(px(self.s(5.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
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

        // 3. 3-Pane Workspace Body
        let sidebar = self.render_sidebar(cx);
        let feed = self.render_feed(cx);
        let inspector = self.render_inspector(cx);

        let mut root = div()
            .id("clipboard-root")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.theme.panel_bg))
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(menu_bar)
            .child(toolbar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(feed)
                    .child(inspector),
            );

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
            WindowMode::Main => (1080.0, 660.0),
            WindowMode::QuickPaste => (780.0, 476.0),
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

            // Clicking inside centered modal card (540, 330) must NOT dismiss it
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 540.0, 330.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(
                    view.modal,
                    ModalKind::Privacy,
                    "clicking inside modal card must keep modal open"
                );
            });

            // Left-click at (250, 175): over clip row in feed AND outside modal card
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 250.0, 175.0));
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

            dispatch_win(cx, win, mouse_down(MouseButton::Right, 250.0, 175.0));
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

            dispatch_win(cx, win, mouse_down(MouseButton::Middle, 250.0, 175.0));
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
                    f32::from(sz.width) >= 1000.0 && f32::from(sz.height) >= 600.0,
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
            // Click toolbar search box (x=100, y=46) -> focuses Search
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 100.0, 46.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::Search);
            });

            // Click sidebar "Text" (sb-hist idx 2: x=80, y=190)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 190.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Text));
            });

            // Click sidebar "Links" (sb-hist idx 4: x=80, y=252)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 252.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Link));
                assert_eq!(view.visible_clip_ids().len(), 1);
            });

            // Click sidebar first snippet collection (sb-col idx 0: x=80, y=385)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 385.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(
                    view.filter,
                    SidebarFilter::Collection(DEFAULT_COLLECTION_ID.to_string())
                );
            });

            // Click sidebar "All Clips" (x=80, y=120)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 120.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::All);
                assert_eq!(view.visible_clip_ids().len(), 5);
            });

            // Click sidebar "Colors" (sb-hist idx 6: x=80, y=312)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 312.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.filter, SidebarFilter::Kind(ClipKind::Color));
                assert_eq!(view.visible_clip_ids().len(), 1);
            });

            // Click bottom-left Privacy status card (x=80, y=628) -> opens Privacy modal
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 628.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.modal, ModalKind::Privacy);
                view.close_modal();
            });
            draw_win(cx, win);

            // Back to All Clips (x=80, y=120)
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 80.0, 120.0));
            draw_win(cx, win);

            // Click Inspector "Pin" button (insp-pin, top-right action bar around x=965, y=102)
            let before_pin = handle
                .update(cx, |view, _, _| view.selected_clip().unwrap().pinned)
                .unwrap();
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 965.0, 102.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_ne!(
                    view.selected_clip().unwrap().pinned,
                    before_pin,
                    "clicking Inspector Pin button must toggle pin"
                );
            });

            // Click Inspector Footer "Delete" button (x=582, y=640) -> opens ConfirmAction
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 582.0, 640.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(matches!(
                    view.modal,
                    ModalKind::ConfirmAction {
                        action: ConfirmAction::DeleteClip { .. }
                    }
                ));
                assert_eq!(view.ws.clips.len(), 5);
            });

            // Escape closes confirmation without deleting
            dispatch_win(cx, win, key_down("escape", None, Modifiers::default()));
            draw_win(cx, win);

            // Click Inspector Footer "Edit Text" button (x=1030, y=640) -> opens EditText modal
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 1030.0, 640.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert!(matches!(view.modal, ModalKind::EditText { .. }));
                // Clear focus then click the EditText input box (x=540, y=310) to re-focus!
                view.focus_field = FocusField::None;
            });
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 540.0, 310.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::EditClipText);
                view.close_modal();
            });
            draw_win(cx, win);

            // Click toolbar "+ New Snippet" button (x=1015, y=46) -> opens NewSnippet
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 1015.0, 46.0));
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

            // Open AddCollection modal, unfocus, click input box (x=540, y=325) -> re-focuses!
            let _ = handle.update(cx, |view, _, cx| {
                view.dispatch_cmd(AppCmd::AddCollection, None, cx);
                view.focus_field = FocusField::None;
            });
            draw_win(cx, win);
            dispatch_win(cx, win, mouse_down(MouseButton::Left, 540.0, 325.0));
            draw_win(cx, win);
            let _ = handle.update(cx, |view, _, _| {
                assert_eq!(view.focus_field, FocusField::CollectionName);
                view.close_modal();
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
}

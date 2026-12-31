#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Deep QEMU E2E test suite for RenkuClipboard inside live RenkuOS x86_64
# (sourced by ltouati/renku-gpui/.github/workflows/qemu-e2e.yml harness).

set -euo pipefail

WORK="/boot/system/cache/tmp/clipboard_e2e"
rm -rf "$WORK" && mkdir -p "$WORK/data" "$WORK/actions" "$WORK/markers"
chmod 0700 "$WORK" "$WORK/data" "$WORK/actions" "$WORK/markers"

APP="/boot/system/apps/Clipboard"
CLI="/boot/system/bin/renku-clipboard"
CC_WIDGET="/boot/system/add-ons/RenkuShell/ControlCenter/renku-clipboard-widget"
SPOTLIGHT="/boot/system/add-ons/RenkuSpotLight/renku-clipboard-plugin"
SYS_CLIP="/boot/system/bin/clipboard"

wait_marker() {
  local m="$1" timeout="${2:-20}"
  for _ in $(seq 1 "$((timeout * 5))"); do
    [ -s "$m" ] && return 0
    sleep 0.2
  done
  echo "Timed out waiting for marker: $m" >&2
  return 1
}

wait_pid_exit() {
  local pid="$1" timeout="${2:-15}"
  for _ in $(seq 1 "$((timeout * 5))"); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      return 0
    fi
    sleep 0.2
  done
  echo "Timed out waiting for process $pid to exit cleanly" >&2
  return 1
}

case_package_and_bfs_attrs() {
  test -x "$APP"
  test -x "$CLI"
  test -x "$CC_WIDGET"
  test -x "$SPOTLIGHT"

  local attrs
  attrs="$(listattr "$APP" 2>&1)"
  echo "$attrs" | grep -q "BEOS:ICON"
  echo "$attrs" | grep -q "BEOS:APP_SIG"
  echo "$attrs" | grep -q "BEOS:TYPE"
  "$CLI" --help | grep -q -- "--quick-paste"
}

case_classify_dedup_and_privacy() {
  "$CLI" record --data-dir "$WORK/data" --text "cargo test --locked --workspace" --source "Terminal" | grep -q "Recorded"
  "$CLI" record --data-dir "$WORK/data" --text "cargo test --locked --workspace" --source "Terminal" | grep -q "Promoted"
  "$CLI" record --data-dir "$WORK/data" --text "#FFCB00" --source "Preview" | grep -q "Recorded"
  "$CLI" record --data-dir "$WORK/data" --text "https://github.com/ltouati/RenkuClipboard" --source "WebPositive" | grep -q "Recorded"
  "$CLI" record --data-dir "$WORK/data" --text '{"hello":"renku"}' --source "Terminal" | grep -q "Recorded"

  # Secret heuristics and excluded apps must be blocked
  "$CLI" record --data-dir "$WORK/data" --text 'K9#mP2!vQ8$zL4@wX1' | grep -q "SkippedSecret"
  "$CLI" record --data-dir "$WORK/data" --text "ghp_1234567890abcdef1234567890abcdef1234" | grep -q "SkippedSecret"
  "$CLI" record --data-dir "$WORK/data" --text "not captured from passwords" --source "Passwords" | grep -q "SkippedExcludedApp"

  "$CLI" list --data-dir "$WORK/data" --kind color --json | grep -q "#FFCB00"
  "$CLI" list --data-dir "$WORK/data" --kind link --json | grep -q "RenkuClipboard"
  "$CLI" list --data-dir "$WORK/data" --kind code --json | grep -q "cargo test"
}

case_transforms_snippets_and_headless_copy() {
  local json_id
  json_id="$("$CLI" list --data-dir "$WORK/data" --query "hello" | awk -F'\t' '{print $2}' | head -n 1)"
  test -n "$json_id"
  "$CLI" transform --data-dir "$WORK/data" --id "$json_id" --op json | grep -q '"hello": "renku"'

  # Headless CLI copy MUST write to Haiku system clipboard (scoped BClipboard fallback)
  "$CLI" copy --data-dir "$WORK/data" --id "$json_id" | grep -q '"copied_to_system":true'

  "$CLI" snippet-add --data-dir "$WORK/data" --title "SSH Update" --text "ssh user@renku.local 'renku-auto-update'" | grep -q "SSH Update"
  "$CLI" collection-add --data-dir "$WORK/data" --name "Release Notes" | grep -q "Release Notes"
  "$CLI" list --data-dir "$WORK/data" --snippets --json | grep -q "SSH Update"
}

case_png_image_roundtrip_and_gc() {
  local png_src="$WORK/seed_capture.png"
  screenshot -s "$png_src" >/dev/null 2>&1 || true
  test -s "$png_src"

  "$CLI" record --data-dir "$WORK/data" --image "$png_src" --label "Desktop Capture.png" --source "Capture" | grep -q "Recorded"
  local img_id
  img_id="$("$CLI" list --data-dir "$WORK/data" --kind image | awk -F'\t' '{print $2}' | head -n 1)"
  test -n "$img_id"

  "$CLI" copy --data-dir "$WORK/data" --id "$img_id" | grep -q '"copied_to_system":true'
  "$CLI" delete --data-dir "$WORK/data" --id "$img_id" | grep -q "deleted"
  # Verify orphan PNG file was garbage collected
  test -z "$(ls -A "$WORK/data/images" 2>/dev/null || true)"
}

case_cc_widget_and_spotlight() {
  "$CC_WIDGET" --data-dir "$WORK/data" --render --locale en | grep -q '"active":true'
  local paused
  paused="$("$CC_WIDGET" --data-dir "$WORK/data" --action toggle --locale fr)"
  echo "$paused" | grep -q '"active":false'
  echo "$paused" | grep -q 'En pause'
  "$CC_WIDGET" --data-dir "$WORK/data" --action toggle --locale en | grep -q '"active":true'

  "$SPOTLIGHT" --manifest | grep -q '"renku-clipboard"'
  local cargo_id
  cargo_id="$("$CLI" list --data-dir "$WORK/data" --query "cargo" | awk -F'\t' '{print $2}' | head -n 1)"
  "$SPOTLIGHT" --data-dir "$WORK/data" --query "CLIP cargo" | grep -q "$cargo_id"
  "$SPOTLIGHT" --data-dir "$WORK/data" --execute copy_clip --payload "$cargo_id" | grep -q '"copied_to_system":true'
}

case_global_shortcut_install() {
  "$CLI" --install-shortcuts | grep -q "Alt+Shift+V"
  test -f /boot/home/config/settings/shortcuts_settings
  # Idempotent second install must succeed cleanly
  "$CLI" --install-shortcuts | grep -q "Alt+Shift+V"
}

case_headless_gpui_render() {
  "$APP" --demo --light --locale en --headless-frames 2
  "$APP" --quick-paste --demo --dark --locale fr --headless-frames 2
}

case_gui_main_and_modal_screenshots() {
  # 1. Main 3-pane Light EN
  "$APP" --demo --light --locale en < /dev/null > /tmp/clip_main_light.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  sleep 2.2
  kill -0 "$pid"
  e2e_screenshot clipboard_main_light_en
  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true

  # 2. Main 3-pane Dark FR
  "$APP" --demo --dark --locale fr < /dev/null > /tmp/clip_main_dark.log 2>&1 &
  pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  sleep 2.2
  kill -0 "$pid"
  e2e_screenshot clipboard_main_dark_fr
  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true

  # 3. New Snippet modal
  printf 'open-new-snippet\n' > "$WORK/actions/modal.actions"
  "$APP" --demo --light --locale en --e2e-actions "$WORK/actions/modal.actions" < /dev/null > /tmp/clip_modal.log 2>&1 &
  pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  sleep 2.2
  kill -0 "$pid"
  e2e_screenshot clipboard_modal_new_snippet
  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true
}

case_gui_quick_paste_screenshots() {
  # 1. Quick-Paste Light EN
  "$APP" --quick-paste --demo --light --locale en < /dev/null > /tmp/clip_qp_light.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  sleep 2.2
  kill -0 "$pid"
  e2e_screenshot clipboard_quick_paste_light_en
  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true

  # 2. Quick-Paste Dark FR
  "$APP" --quick-paste --demo --dark --locale fr < /dev/null > /tmp/clip_qp_dark.log 2>&1 &
  pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  sleep 2.2
  kill -0 "$pid"
  e2e_screenshot clipboard_quick_paste_dark_fr
  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true
}

case_live_background_poller() {
  local PDIR="$WORK/poller_data"
  rm -rf "$PDIR" && mkdir -p "$PDIR"
  chmod 0700 "$PDIR"

  # Wait for ClipboardView::new() to initialize last_sys_count and start the poller
  # before copying so slow QEMU software rendering never races the initial count.
  local P_ACTIONS="$WORK/actions/poller_ready.actions"
  rm -f "$WORK/markers/m_poller_ready.txt"
  cat > "$P_ACTIONS" <<EOF
sleep 400
marker $WORK/markers/m_poller_ready.txt
EOF

  "$APP" --data-dir "$PDIR" --light --locale en --e2e-actions "$P_ACTIONS" < /dev/null > /tmp/clip_poller.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  wait_marker "$WORK/markers/m_poller_ready.txt" 20
  grep -q "poller=true" "$WORK/markers/m_poller_ready.txt"

  local payload="RenkuClipboard Live Poller E2E 2026"
  "$SYS_CLIP" -c "$payload"

  local captured=0
  for _ in $(seq 1 40); do
    if "$CLI" list --data-dir "$PDIR" --json 2>/dev/null | grep -q "$payload"; then
      captured=1
      break
    fi
    sleep 0.25
  done

  e2e_kill_app "apps/Clipboard"
  wait "$pid" 2>/dev/null || true
  test "$captured" -eq 1
}

case_interactive_main_gui_flows() {
  local MDIR="$WORK/main_gui_data"
  rm -rf "$MDIR" && mkdir -p "$MDIR"
  chmod 0700 "$MDIR"

  "$CLI" record --data-dir "$MDIR" --text "alpha editable clip" --source "Notes" >/dev/null
  sleep 0.1
  "$CLI" record --data-dir "$MDIR" --text "beta delete candidate" --source "Terminal" >/dev/null
  sleep 0.1
  "$CLI" record --data-dir "$MDIR" --text "gamma transform target" --source "Terminal" >/dev/null

  local ACTIONS="$WORK/actions/main_interactive.actions"
  rm -f "$WORK/markers"/m_main_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd search gamma
sleep 300
marker $WORK/markers/m_main_search.txt
cmd transform upper
sleep 300
cmd pin
sleep 200
cmd save-as-snippet
sleep 300
cmd select-collection 1
sleep 200
cmd confirm
sleep 400
marker $WORK/markers/m_main_snippet.txt
cmd clear-search
sleep 300
cmd search alpha
sleep 300
cmd edit
sleep 300
clear
type Edited In Live GUI
sleep 200
key enter
sleep 400
marker $WORK/markers/m_main_edited.txt
cmd clear-search
sleep 300
cmd search beta
sleep 300
cmd delete
sleep 400
marker $WORK/markers/m_main_confirm_delete.txt
sleep 900
cmd cancel
sleep 300
marker $WORK/markers/m_main_cancel_delete.txt
cmd delete
sleep 300
cmd confirm
sleep 400
marker $WORK/markers/m_main_deleted.txt
cmd privacy
sleep 300
cmd toggle-exclude-passwords
cmd retention 7
sleep 200
cmd close-modal
sleep 300
marker $WORK/markers/m_main_privacy.txt
sleep 300
cmd quit
EOF

  "$APP" --data-dir "$MDIR" --light --locale en --e2e-actions "$ACTIONS" < /dev/null > /tmp/clip_main_interactive.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15

  wait_marker "$WORK/markers/m_main_search.txt" 20
  grep -q "visible=1" "$WORK/markers/m_main_search.txt"

  wait_marker "$WORK/markers/m_main_snippet.txt" 20
  grep -q "snippets=1" "$WORK/markers/m_main_snippet.txt"
  grep -q "pinned=1" "$WORK/markers/m_main_snippet.txt"

  wait_marker "$WORK/markers/m_main_edited.txt" 20
  grep -q "modal=none" "$WORK/markers/m_main_edited.txt"

  wait_marker "$WORK/markers/m_main_confirm_delete.txt" 20
  grep -q "modal=confirm_delete" "$WORK/markers/m_main_confirm_delete.txt"
  grep -q "clips=3" "$WORK/markers/m_main_confirm_delete.txt"
  e2e_screenshot clipboard_modal_confirm_delete

  wait_marker "$WORK/markers/m_main_cancel_delete.txt" 20
  grep -q "modal=none" "$WORK/markers/m_main_cancel_delete.txt"
  grep -q "clips=3" "$WORK/markers/m_main_cancel_delete.txt"

  wait_marker "$WORK/markers/m_main_deleted.txt" 20
  grep -q "modal=none" "$WORK/markers/m_main_deleted.txt"
  grep -q "clips=2" "$WORK/markers/m_main_deleted.txt"

  wait_marker "$WORK/markers/m_main_privacy.txt" 20
  grep -q "exclude_passwords=false" "$WORK/markers/m_main_privacy.txt"
  grep -q "retention_days=7" "$WORK/markers/m_main_privacy.txt"
  wait_pid_exit "$pid" 15

  # Verify persisted state on disk via CLI
  local LIST_JSON STATUS_JSON
  LIST_JSON="$("$CLI" list --data-dir "$MDIR" --json)"
  echo "$LIST_JSON" | grep -q "GAMMA TRANSFORM TARGET"
  echo "$LIST_JSON" | grep -q "Edited In Live GUI"
  echo "$LIST_JSON" | grep -q "col-work-replies"
  ! echo "$LIST_JSON" | grep -q "beta delete candidate"

  STATUS_JSON="$("$CLI" status --data-dir "$MDIR" --json)"
  echo "$STATUS_JSON" | grep -q '"exclude_passwords":false'
  echo "$STATUS_JSON" | grep -q '"retention_days":7'
  echo "$STATUS_JSON" | grep -q '"pinned":1'
  echo "$STATUS_JSON" | grep -q '"total_clips":2'
}

case_interactive_quick_paste_flow() {
  local QDIR="$WORK/qp_interactive_data"
  rm -rf "$QDIR" && mkdir -p "$QDIR"
  chmod 0700 "$QDIR"

  "$CLI" record --data-dir "$QDIR" --text "qp-clip-one" --source "Notes" >/dev/null
  "$CLI" record --data-dir "$QDIR" --text "qp-clip-two-special" --source "Terminal" >/dev/null
  sleep 1.1
  "$CLI" record --data-dir "$QDIR" --text "qp-clip-three-newest" --source "Terminal" >/dev/null

  # 1. Search filter + Enter copies matching clip & exits Quick-Paste cleanly
  local ACTIONS_ENTER="$WORK/actions/qp_enter.actions"
  rm -f "$WORK/markers/m_qp_filtered.txt"
  cat > "$ACTIONS_ENTER" <<EOF
sleep 1000
cmd search special
sleep 300
marker $WORK/markers/m_qp_filtered.txt
sleep 200
key enter
EOF

  "$APP" --quick-paste --data-dir "$QDIR" --light --locale en --e2e-actions "$ACTIONS_ENTER" < /dev/null > /tmp/clip_qp_enter.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  wait_marker "$WORK/markers/m_qp_filtered.txt" 20
  grep -q "mode=quick_paste" "$WORK/markers/m_qp_filtered.txt"
  grep -q "visible=1" "$WORK/markers/m_qp_filtered.txt"
  wait_pid_exit "$pid" 15

  local pasted
  pasted="$("$SYS_CLIP" -p)"
  test "$pasted" = "qp-clip-two-special"

  # 2. Instant digit '1' pick copies newest clip & exits Quick-Paste cleanly
  local ACTIONS_DIGIT="$WORK/actions/qp_digit.actions"
  cat > "$ACTIONS_DIGIT" <<EOF
sleep 1000
key 1
EOF

  "$APP" --quick-paste --data-dir "$QDIR" --light --locale en --e2e-actions "$ACTIONS_DIGIT" < /dev/null > /tmp/clip_qp_digit.log 2>&1 &
  pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  wait_pid_exit "$pid" 15

  pasted="$("$SYS_CLIP" -p)"
  test "$pasted" = "qp-clip-three-newest"
}

case_background_watch_daemon_and_autostart() {
  local DDIR="$WORK/daemon_data"
  rm -rf "$DDIR" && mkdir -p "$DDIR"
  chmod 0700 "$DDIR"

  local LAUNCH_SCRIPT="/boot/home/config/settings/boot/launch/renku-clipboardd"
  # Ensure clean starting state
  "$CLI" --uninstall-autostart --data-dir "$DDIR" >/dev/null 2>&1 || true

  # 1. Install opt-in boot autostart script and verify permissions + status JSON
  "$CLI" --install-autostart --data-dir "$DDIR" | grep -q "Background clipboard capture enabled"
  test -f "$LAUNCH_SCRIPT"
  test -x "$LAUNCH_SCRIPT"
  grep -q "watch-daemon" "$LAUNCH_SCRIPT"
  "$CLI" autostart-status --data-dir "$DDIR" --json | grep -q '"autostart_enabled":true'

  # Wait for daemon lock to be held by the spawned background watch-daemon
  local running=0
  for _ in $(seq 1 30); do
    if "$CLI" status --data-dir "$DDIR" --json 2>/dev/null | grep -q '"daemon_running":true'; then
      running=1
      break
    fi
    sleep 0.2
  done
  test "$running" -eq 1

  # 2. Copy to system clipboard with NO GUI running -> daemon captures automatically via BClipboard::StartWatching
  local payload="RenkuClipboard Boot Daemon E2E 2026"
  "$SYS_CLIP" -c "$payload"
  local captured=0
  for _ in $(seq 1 40); do
    if "$CLI" list --data-dir "$DDIR" --json 2>/dev/null | grep -q "$payload"; then
      captured=1
      break
    fi
    sleep 0.2
  done
  test "$captured" -eq 1

  # 3. Secret heuristics must still block secrets in background watch-daemon
  "$SYS_CLIP" -c "ghp_9876543210fedcba9876543210fedcba9876"
  sleep 0.8
  ! "$CLI" list --data-dir "$DDIR" --json 2>/dev/null | grep -q "ghp_9876543210"

  # 3b. Self-echo guard: copying a snippet via CLI must NOT duplicate it into history
  "$CLI" snippet-add --data-dir "$DDIR" --title "Daemon Echo Test" --text "echo-self-guard-unique-token" >/dev/null
  local snip_id
  snip_id="$("$CLI" list --data-dir "$DDIR" --snippets | awk -F'\t' '{print $2}' | head -n 1)"
  test -n "$snip_id"
  "$CLI" copy --data-dir "$DDIR" --id "$snip_id" | grep -q '"copied_to_system":true'
  sleep 0.8
  # Must still have only 2 total entries (1 captured clip + 1 snippet), no duplicate history entry!
  "$CLI" status --data-dir "$DDIR" --json | grep -q '"total_clips":2'

  # 3c. Conflicting autostart flags must fail explicitly
  ! "$CLI" --install-autostart --uninstall-autostart >/dev/null 2>&1

  # 4. Uninstall cleanly removes boot script and stops the background daemon
  "$CLI" --uninstall-autostart --data-dir "$DDIR" | grep -q "disabled"
  test ! -e "$LAUNCH_SCRIPT"
  "$CLI" autostart-status --data-dir "$DDIR" --json | grep -q '"autostart_enabled":false'
  "$CLI" autostart-status --data-dir "$DDIR" --json | grep -q '"daemon_running":false'

  # 5. Live GUI Privacy toggle enables then disables autostart via E2E actions
  local ACTIONS="$WORK/actions/autostart_gui.actions"
  rm -f "$WORK/markers/m_auto_on.txt" "$WORK/markers/m_auto_off.txt"
  cat > "$ACTIONS" <<EOF
sleep 1000
cmd open-privacy
sleep 250
cmd toggle-autostart
sleep 300
marker $WORK/markers/m_auto_on.txt
cmd toggle-autostart
sleep 300
marker $WORK/markers/m_auto_off.txt
cmd quit
EOF
  "$APP" --data-dir "$DDIR" --light --locale en --e2e-actions "$ACTIONS" < /dev/null > /tmp/clip_autostart_gui.log 2>&1 &
  local pid=$!
  e2e_wait_proc "apps/Clipboard" 15
  wait_marker "$WORK/markers/m_auto_on.txt" 20
  grep -q "autostart=true" "$WORK/markers/m_auto_on.txt"
  wait_marker "$WORK/markers/m_auto_off.txt" 20
  grep -q "autostart=false" "$WORK/markers/m_auto_off.txt"
  wait_pid_exit "$pid" 15
  test ! -e "$LAUNCH_SCRIPT"
}

e2e_run "Binaries, BFS HVIF attributes & --help" case_package_and_bfs_attrs
e2e_run "Smart classification, deduplication & secret/app exclusion" case_classify_dedup_and_privacy
e2e_run "Quick Transforms, Snippets & headless Haiku clipboard copy" case_transforms_snippets_and_headless_copy
e2e_run "PNG image clip round-trip, system copy & orphan GC" case_png_image_roundtrip_and_gc
e2e_run "Control Center widget toggle (EN/FR) & SpotLight plugin copy" case_cc_widget_and_spotlight
e2e_run "Global shortcut installation (Alt+Shift+V -> --quick-paste)" case_global_shortcut_install
e2e_run "Headless GPUI software render (Main + Quick-Paste)" case_headless_gpui_render
e2e_run "Main 3-pane GUI (Light EN, Dark FR) & New Snippet modal screenshots" case_gui_main_and_modal_screenshots
e2e_run "Quick-Paste overlay (Light EN & Dark FR) screenshots" case_gui_quick_paste_screenshots
e2e_run "Live background clipboard poller capture & persistence" case_live_background_poller
e2e_run "Interactive Main GUI flows (Search, Transform, Pin, Snippet, Edit, Confirm Delete, Privacy)" case_interactive_main_gui_flows
e2e_run "Interactive Quick-Paste overlay (Search+Enter, 1-key pick & clean exit)" case_interactive_quick_paste_flow
e2e_run "Opt-in background watch-daemon & boot autostart (CLI + live GUI toggle)" case_background_watch_daemon_and_autostart

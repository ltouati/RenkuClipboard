#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Deep QEMU E2E test suite for RenkuClipboard inside live RenkuOS x86_64
# (sourced by ltouati/renku-gpui/.github/workflows/qemu-e2e.yml harness).

set -euo pipefail

WORK="/boot/system/cache/tmp/clipboard_e2e"
rm -rf "$WORK" && mkdir -p "$WORK/data" "$WORK/actions"
chmod 0700 "$WORK" "$WORK/data" "$WORK/actions"

APP="/boot/system/apps/Clipboard"
CLI="/boot/system/bin/renku-clipboard"
CC_WIDGET="/boot/system/add-ons/RenkuShell/ControlCenter/renku-clipboard-widget"
SPOTLIGHT="/boot/system/add-ons/RenkuSpotLight/renku-clipboard-plugin"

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

e2e_run "Binaries, BFS HVIF attributes & --help" case_package_and_bfs_attrs
e2e_run "Smart classification, deduplication & secret/app exclusion" case_classify_dedup_and_privacy
e2e_run "Quick Transforms, Snippets & headless Haiku clipboard copy" case_transforms_snippets_and_headless_copy
e2e_run "PNG image clip round-trip, system copy & orphan GC" case_png_image_roundtrip_and_gc
e2e_run "Control Center widget toggle (EN/FR) & SpotLight plugin copy" case_cc_widget_and_spotlight
e2e_run "Global shortcut installation (Alt+Shift+V -> --quick-paste)" case_global_shortcut_install
e2e_run "Headless GPUI software render (Main + Quick-Paste)" case_headless_gpui_render
e2e_run "Main 3-pane GUI (Light EN, Dark FR) & New Snippet modal screenshots" case_gui_main_and_modal_screenshots
e2e_run "Quick-Paste overlay (Light EN & Dark FR) screenshots" case_gui_quick_paste_screenshots

#!/usr/bin/env bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Build a standalone RenkuOS/Haiku .hpkg package for RenkuClipboard
# (including apps/Clipboard, bin/renku-clipboard, Control Center toggle widget,
# SpotLight plugin, Deskbar entry, 5-locale .catkeys, and Alt+Shift+V shortcut installer).

set -euo pipefail
umask 022

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${VERSION:-0.1.0}"
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(~[A-Za-z0-9.+]+)?$ ]]; then
  echo "Error: invalid VERSION '$VERSION'" >&2
  exit 1
fi

HAIKU_BUILD="${HAIKU_BUILD:-$ROOT_DIR/../haiku-nvmm/generated.x86_64}"
TOOLS_DIR="$HAIKU_BUILD/objects/linux/x86_64/release/tools"
APP_BINARY="${APP_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-clipboard}"
CC_WIDGET_BINARY="${CC_WIDGET_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-clipboard-widget}"
SPOTLIGHT_BINARY="${SPOTLIGHT_BINARY:-$ROOT_DIR/target/x86_64-unknown-haiku/release/renku-clipboard-plugin}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/dist}"
PACKAGE_TOOL="${PACKAGE_TOOL:-}"

if [[ -z "$PACKAGE_TOOL" ]]; then
  if [[ -x "$TOOLS_DIR/package/package" ]]; then
    PACKAGE_TOOL="$TOOLS_DIR/package/package"
  elif command -v package >/dev/null 2>&1; then
    PACKAGE_TOOL="$(command -v package)"
  else
    echo "Error: Haiku 'package' tool not found." >&2
    exit 1
  fi
fi

if [[ -d "$HAIKU_BUILD/objects/linux/lib" ]]; then
  export LD_LIBRARY_PATH="$HAIKU_BUILD/objects/linux/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi

for bin in "$APP_BINARY" "$CC_WIDGET_BINARY" "$SPOTLIGHT_BINARY"; do
  if [[ ! -f "$bin" || -L "$bin" ]]; then
    echo "Error: required regular binary not found at $bin." >&2
    exit 1
  fi
  if command -v readelf >/dev/null 2>&1; then
    RELOCS="$(readelf -rW "$bin")"
    if grep -Fq "R_X86_64_TPOFF" <<<"$RELOCS"; then
      echo "Error: $bin contains R_X86_64_TPOFF relocations unsupported by Haiku runtime_loader" >&2
      exit 1
    fi
  fi
done

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

mkdir -p "$STAGE_DIR/apps"
mkdir -p "$STAGE_DIR/bin"
mkdir -p "$STAGE_DIR/boot/post-install"
mkdir -p "$STAGE_DIR/add-ons/RenkuShell/ControlCenter"
mkdir -p "$STAGE_DIR/add-ons/RenkuSpotLight"
mkdir -p "$STAGE_DIR/data/licenses"
mkdir -p "$STAGE_DIR/data/deskbar/menu/Applications"
mkdir -p "$STAGE_DIR/data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard"
mkdir -p "$OUT_DIR"

cp "$APP_BINARY" "$STAGE_DIR/apps/Clipboard"
chmod 0755 "$STAGE_DIR/apps/Clipboard"

cp "$CC_WIDGET_BINARY" "$STAGE_DIR/add-ons/RenkuShell/ControlCenter/renku-clipboard-widget"
chmod 0755 "$STAGE_DIR/add-ons/RenkuShell/ControlCenter/renku-clipboard-widget"

cp "$SPOTLIGHT_BINARY" "$STAGE_DIR/add-ons/RenkuSpotLight/renku-clipboard-plugin"
chmod 0755 "$STAGE_DIR/add-ons/RenkuSpotLight/renku-clipboard-plugin"

cp "$ROOT_DIR/packaging/renku_clipboard_post_install.sh" \
  "$STAGE_DIR/boot/post-install/renku_clipboard_post_install.sh"
chmod 0755 "$STAGE_DIR/boot/post-install/renku_clipboard_post_install.sh"

RC_TOOL="${RC_TOOL:-$TOOLS_DIR/rc/rc}"; [[ -x "$RC_TOOL" ]] || RC_TOOL="$(command -v rc 2>/dev/null || true)"
XRES_TOOL="${XRES_TOOL:-$TOOLS_DIR/xres}"; [[ -x "$XRES_TOOL" ]] || XRES_TOOL="$(command -v xres 2>/dev/null || true)"
RESATTR_TOOL="${RESATTR_TOOL:-$TOOLS_DIR/resattr/resattr}"; [[ -x "$RESATTR_TOOL" ]] || RESATTR_TOOL="$(command -v resattr 2>/dev/null || true)"
SETTYPE_TOOL="${SETTYPE_TOOL:-$TOOLS_DIR/settype}"; [[ -x "$SETTYPE_TOOL" ]] || SETTYPE_TOOL="$(command -v settype 2>/dev/null || true)"

if [[ -x "$RC_TOOL" && -x "$XRES_TOOL" && -x "$RESATTR_TOOL" && -x "$SETTYPE_TOOL" ]]; then
  RSRC_TMP="$STAGE_DIR/Clipboard.rsrc"
  "$RC_TOOL" -o "$RSRC_TMP" "$ROOT_DIR/packaging/RenkuClipboard.rdef"
  "$XRES_TOOL" -o "$STAGE_DIR/apps/Clipboard" "$RSRC_TMP"
  "$RESATTR_TOOL" -O -o "$STAGE_DIR/apps/Clipboard" "$RSRC_TMP"
  "$SETTYPE_TOOL" -t application/x-vnd.Be-elfexecutable "$STAGE_DIR/apps/Clipboard"
  rm -f "$RSRC_TMP"
else
  python3 "$ROOT_DIR/scripts/embed-rdef.py" --require-bfs-attrs \
    "$STAGE_DIR/apps/Clipboard" "$ROOT_DIR/packaging/RenkuClipboard.rdef"
fi
python3 "$ROOT_DIR/scripts/embed-rdef.py" --verify \
  "$STAGE_DIR/apps/Clipboard" "application/x-vnd.RenkuOS-Clipboard" "$ROOT_DIR/packaging/RenkuClipboard.rdef"

ln -sf "../apps/Clipboard" "$STAGE_DIR/bin/renku-clipboard"
ln -sf "../../../../apps/Clipboard" "$STAGE_DIR/data/deskbar/menu/Applications/Clipboard"
cp "$ROOT_DIR/LICENSE" "$STAGE_DIR/data/licenses/MIT"
cp "$ROOT_DIR"/data/catalogs/*.catkeys \
  "$STAGE_DIR/data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/"
sed "s/@VERSION@/$VERSION/g" "$ROOT_DIR/packaging/PackageInfo.in" > "$STAGE_DIR/.PackageInfo"

HPKG_PATH="$OUT_DIR/renku_clipboard-${VERSION}-1-x86_64.hpkg"
rm -f "$HPKG_PATH"
"$PACKAGE_TOOL" create -C "$STAGE_DIR" "$HPKG_PATH"

PKG_ATTRS="$("$PACKAGE_TOOL" list -a "$HPKG_PATH")"
for req_attr in "<BEOS:ICON" "<BEOS:APP_SIG" "<BEOS:TYPE"; do
  if ! grep -Fq "$req_attr" <<<"$PKG_ATTRS"; then
    echo "Error: $HPKG_PATH is missing required BFS attribute '$req_attr'!" >&2
    exit 1
  fi
done

PKG_PATHS="$("$PACKAGE_TOOL" list -p "$HPKG_PATH")"
for required in \
  "apps/Clipboard" \
  "bin/renku-clipboard" \
  "boot/post-install/renku_clipboard_post_install.sh" \
  "add-ons/RenkuShell/ControlCenter/renku-clipboard-widget" \
  "add-ons/RenkuSpotLight/renku-clipboard-plugin" \
  "data/deskbar/menu/Applications/Clipboard" \
  "data/licenses/MIT" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/en.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/fr.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/de.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/es.catkeys" \
  "data/locale/catalogs/application/x-vnd.RenkuOS-Clipboard/ja.catkeys"; do
  if ! grep -Fxq "$required" <<<"$PKG_PATHS"; then
    echo "Error: $HPKG_PATH is missing required entry '$required'!" >&2
    exit 1
  fi
done

echo "[OK] Built package: $HPKG_PATH"

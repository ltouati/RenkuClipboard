#!/bin/sh
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT

set -eu
BIN="/boot/system/apps/Clipboard"
if [ -x "$BIN" ] && [ ! -L "$BIN" ]; then
  "$BIN" --install-shortcuts >/dev/null 2>&1 || true
fi
exit 0

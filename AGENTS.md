# RenkuClipboard Agent Instructions

- Pure Rust with `#![forbid(unsafe_code)]` in all app, core, Control Center widget, and SpotLight plugin crates; all Haiku C++/`libbe` FFI is isolated in `crates/renku-clipboard-sys`.
- Zero `Arc<Mutex<...>>` across the workspace.
- Every `.rs`, `.cpp`, `.sh`, `.py`, and `.rdef` file must begin with `SPDX-License-Identifier: MIT`.
- Never log clipboard contents or secrets, and never record concealed/password clipboard items.
- Follow strict Red-Green-Refactor TDD and verify host tests, `clippy -D warnings`, `.catkeys` parity across all 5 locales (`en`, `fr`, `de`, `es`, `ja`), and QEMU E2E tests before releasing.

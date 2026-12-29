// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

fn main() {
    println!("cargo:rerun-if-changed=cpp/clipboard_bridge.cpp");
    println!("cargo:rerun-if-env-changed=HAIKU_SYSROOT");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "haiku" {
        let sysroot = std::env::var("HAIKU_SYSROOT")
            .expect("HAIKU_SYSROOT must be set when cross-compiling for x86_64-unknown-haiku");
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .file("cpp/clipboard_bridge.cpp")
            .flag("-std=c++17")
            .flag("-O2")
            .flag(format!("--sysroot={sysroot}"))
            .include(format!("{sysroot}/boot/system/develop/headers"))
            .include(format!("{sysroot}/boot/system/develop/headers/os"))
            .include(format!("{sysroot}/boot/system/develop/headers/os/app"))
            .include(format!("{sysroot}/boot/system/develop/headers/os/interface"))
            .include(format!("{sysroot}/boot/system/develop/headers/os/storage"))
            .include(format!("{sysroot}/boot/system/develop/headers/os/support"))
            .compile("renku_clipboard_bridge");
        println!("cargo:rustc-link-lib=be");
        println!("cargo:rustc-link-lib=stdc++");
    }
}

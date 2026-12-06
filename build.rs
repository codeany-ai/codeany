use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=packaging/macos/Info.plist.in");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || env::var_os("CARGO_FEATURE_APP").is_some()
    {
        return;
    }
    // A standalone macOS server has no .app/Contents/Info.plist. Include
    // the product identity and privacy purpose strings in the Mach-O itself.
    let plist = include_str!("packaging/macos/Info.plist.in")
        .replace("@NAME@", "CodeAny")
        .replace("@BUNDLE_ID@", "ai.codeany.server")
        .replace("@VERSION@", env!("CARGO_PKG_VERSION"))
        .replace("@ICON_ENTRY@", "");
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("CodeAny-Info.plist");
    fs::write(&path, plist).unwrap();
    // Pass the path as its own argument (a workspace path can contain commas).
    for arg in ["-sectcreate", "__TEXT", "__info_plist"] {
        println!("cargo:rustc-link-arg-bin=codeany=-Xlinker");
        println!("cargo:rustc-link-arg-bin=codeany={arg}");
    }
    println!("cargo:rustc-link-arg-bin=codeany=-Xlinker");
    println!("cargo:rustc-link-arg-bin=codeany={}", path.display());
}

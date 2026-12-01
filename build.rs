use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn hash_source(path: &Path, hash: &mut Sha256) {
    if path.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for entry in entries {
            hash_source(&entry, hash);
        }
    } else {
        // Frame the portable path and content so different source trees never
        // produce the same input merely by moving a file boundary.
        let name = path.to_string_lossy().replace('\\', "/");
        let bytes = fs::read(path).unwrap();
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
}

fn desktop_build() {
    let sources = ["src", "build.rs", "Cargo.toml", "Cargo.lock", "packaging"];
    let mut hash = Sha256::new();
    for path in sources {
        println!("cargo:rerun-if-changed={path}");
        hash_source(Path::new(path), &mut hash);
    }
    println!("cargo:rustc-env=CODEANY_BUILD_ID={:x}", hash.finalize());
}

fn main() {
    desktop_build();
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

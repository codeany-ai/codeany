use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn hash_source(path: &Path, hash: &mut Sha256) {
    if !path.exists() {
        return;
    }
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
        let name = path.to_string_lossy().replace('\\', "/");
        let bytes = fs::read(path).unwrap();
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
}

fn main() {
    let root = Path::new("../..");
    let sources = [
        "crates",
        "skills",
        "src",
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "packaging",
    ];
    let mut hash = Sha256::new();
    for rel in sources {
        let p = root.join(rel);
        println!("cargo:rerun-if-changed={}", p.display());
        hash_source(&p, &mut hash);
    }
    println!("cargo:rustc-env=CODEANY_BUILD_ID={:x}", hash.finalize());
}

// Embed the same portable source identity checked by the distributed collector.
// The executable hash is still pinned separately for each machine.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn excluded(name: &str) -> bool {
    matches!(name, "results" | ".results" | "Demonstrations" | "Logs" |
        "TrainingHistory~" | "target" | ".git" | "__pycache__")
}

fn collect(directory: &Path, rust_only: bool, paths: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("read native source directory") {
        let entry = entry.expect("read native source entry");
        let name = entry.file_name();
        let name = name.to_str().expect("native source names must be UTF-8");
        if excluded(name) || name.ends_with(".meta") || name.ends_with(".pyc") {
            continue;
        }
        let kind = entry.file_type().expect("inspect native source entry");
        assert!(!kind.is_symlink(), "native source cannot be redirected");
        let path = entry.path();
        if kind.is_dir() {
            collect(&path, rust_only, paths);
        } else if kind.is_file() && (!rust_only || path.extension().is_some_and(|s| s == "rs")) {
            paths.push(path);
        }
    }
}

fn source_digest(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("read native source");
    let text = path.extension().and_then(|s| s.to_str())
        .is_some_and(|s| matches!(s, "rs" | "toml" | "lock" | "json"));
    let mut hash = Sha256::new();
    if text {
        // Normalize Git's CRLF and CR checkouts exactly as the Python controller.
        let mut normalized = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte == b'\r' {
                normalized.push(b'\n');
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
            } else {
                normalized.push(byte);
            }
            index += 1;
        }
        hash.update(normalized);
    } else {
        hash.update(bytes);
    }
    format!("{:x}", hash.finalize())
}

fn main() {
    let host = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let native = host.parent().unwrap().parent().unwrap();
    let mut paths = vec![native.join("Cargo.toml"), native.join("Cargo.lock"),
        native.join("tools/policy_runtime_sources.json")];
    for name in ["bees-sim", "bees-gameplay", "bees-hivemind",
        "bees-private-permissions", "bees-clipboard", "bees-host"] {
        let directory = native.join("crates").join(name);
        println!("cargo:rerun-if-changed={}", directory.display());
        paths.push(directory.join("Cargo.toml"));
        collect(&directory, true, &mut paths);
    }
    println!("cargo:rerun-if-changed={}", native.join("assets").display());
    collect(&native.join("assets"), false, &mut paths);
    for name in ["native-two-player.run.json", "native-two-player.scene.json",
        "native-skirmish.scene.json", "native-queen.scene.json"] {
        paths.push(native.join("examples").join(name));
    }
    let mut entries: Vec<_> = paths.iter().map(|path| {
        println!("cargo:rerun-if-changed={}", path.display());
        let relative = path.strip_prefix(native).unwrap();
        let name = format!("native/{}", relative.components()
            .map(|part| part.as_os_str().to_str().unwrap()).collect::<Vec<_>>().join("/"));
        assert!(name.is_ascii(), "native source names must be ASCII");
        (name, source_digest(path))
    }).collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let packed = serde_json::to_vec(&entries).expect("serialize native source identity");
    println!("cargo:rustc-env=BEES_NATIVE_SOURCE_RUNTIME_SHA256={:x}", Sha256::digest(packed));
}

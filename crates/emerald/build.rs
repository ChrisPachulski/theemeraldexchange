//! Embeds the built web app (`dist/`, from `npm run build`) into the binary.
//!
//! EMERALD_DIST_DIR overrides the directory; default is `<repo>/dist`. With no
//! built app (a plain `cargo check` in CI) the table is empty and the binary
//! serves a one-page notice instead. Packaging sets EMERALD_REQUIRE_WEB=1 to
//! reject a missing build, independently of the Cargo profile.

use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=EMERALD_DIST_DIR");
    println!("cargo:rerun-if-env-changed=EMERALD_REQUIRE_WEB");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist = std::env::var_os("EMERALD_DIST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../../dist"));
    println!("cargo:rerun-if-changed={}", dist.display());

    let mut files = Vec::new();
    let index = dist.join("index.html");
    if index.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
        walk(&dist, &mut files);
        files.sort();
    } else {
        assert!(
            std::env::var("EMERALD_REQUIRE_WEB").as_deref() != Ok("1"),
            "EMERALD_REQUIRE_WEB=1 but {} is missing or empty. Run `npm ci && npm run build` before packaging emerald.",
            index.display()
        );
        println!(
            "cargo:warning=no built web app at {} (run `npm run build`): emerald will serve a placeholder page",
            dist.display()
        );
    }

    let mut hasher = DefaultHasher::new();
    let mut table = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    for file in &files {
        let abs = file.canonicalize().unwrap();
        let rel = file
            .strip_prefix(&dist)
            .unwrap()
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        rel.hash(&mut hasher);
        std::fs::read(&abs).unwrap().hash(&mut hasher);
        writeln!(
            table,
            "    ({rel:?}, include_bytes!({:?})),",
            abs.display().to_string()
        )
        .unwrap();
    }
    table.push_str("];\n");
    writeln!(
        table,
        "pub const STAMP: &str = \"{:016x}\";",
        hasher.finish()
    )
    .unwrap();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("spa.rs");
    std::fs::write(out, table).unwrap();
}

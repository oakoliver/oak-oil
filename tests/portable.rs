// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! Under `trim-paths` (Rust 1.101), a second checkout of a project reuses
//! the units the first one stored, including one whose build script sets
//! OUT_DIR, and still ends with the files a stock `cargo build` writes. A
//! unit whose output names its checkout (`env!("CARGO_MANIFEST_DIR")`) is
//! compiled again.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TRIM: [(&str, &str); 2] = [
    ("CARGO_PROFILE_DEV_TRIM_PATHS", "all"),
    ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_TRIM_PATHS", "all"),
];

fn trim_paths_stable() -> bool {
    let out = Command::new("cargo").arg("-V").output().unwrap();
    let v = String::from_utf8_lossy(&out.stdout);
    // "cargo 1.101.0 (...)"
    v.split_whitespace()
        .nth(1)
        .and_then(|s| s.split('.').nth(1))
        .and_then(|m| m.parse::<u32>().ok())
        .is_some_and(|m| m >= 101)
}

fn write(p: &Path, s: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap();
}

fn project(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"gen\", \"here\", \"app\"]\nresolver = \"2\"\n",
    );
    let pkg = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{deps}"
        )
    };
    write(&dir.join("gen/Cargo.toml"), &pkg("gen", ""));
    write(
        &dir.join("gen/build.rs"),
        "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
         std::fs::write(format!(\"{out}/n.rs\"), \"pub const N: u32 = 7;\").unwrap();\n    \
         println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
    );
    write(
        &dir.join("gen/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/n.rs\"));\npub fn twice() -> u32 { assert!(N > 0); N * 2 }\n",
    );
    write(&dir.join("here/Cargo.toml"), &pkg("here", ""));
    write(
        &dir.join("here/src/lib.rs"),
        "pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n",
    );
    write(
        &dir.join("app/Cargo.toml"),
        &pkg(
            "app",
            "gen = { path = \"../gen\" }\nhere = { path = \"../here\" }\n",
        ),
    );
    write(
        &dir.join("app/src/main.rs"),
        "fn main() { println!(\"{} {}\", gen::twice(), here::dir().len() > 0); }\n",
    );
}

fn cmd(program: &str, dir: &Path, store: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC")
        .env_remove("OAKOIL_ROOT")
        .env("OAKOIL_HOME", store)
        .env("OAKOIL_SYNC_STORE", "1")
        .env("CARGO_INCREMENTAL", "0")
        .envs(TRIM);
    c
}

/// (from store, compiled) from `cargo oil build`'s summary.
fn oil_build(dir: &Path, store: &Path) -> (u32, u32) {
    let out = cmd(env!("CARGO_BIN_EXE_cargo-oil"), dir, store)
        .args(["build", "--offline"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "cargo oil build failed:\n{err}");
    let line = err
        .lines()
        .find(|l| l.contains("rustc calls:"))
        .unwrap_or_else(|| panic!("no summary in:\n{err}"));
    let before = |word: &str| -> u32 {
        let head = &line[..line.find(word).unwrap()];
        head.split_whitespace()
            .last()
            .unwrap()
            .trim_start_matches('(')
            .parse()
            .unwrap()
    };
    (before(" from store"), before(" compiled"))
}

fn files(target: &Path) -> BTreeMap<String, Vec<u8>> {
    const SKIP: [&str; 7] = [
        ".rustc_info.json",
        "oakoil/",
        "/.fingerprint/",
        "/incremental/",
        ".cargo-lock",
        ".cargo-build-lock",
        ".cargo-artifact-lock",
    ];
    let mut out = BTreeMap::new();
    let mut stack = vec![target.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().filter_map(Result::ok) {
            let p = e.path();
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let rel = p
                    .strip_prefix(target)
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                if !rel.ends_with(".d") && !SKIP.iter().any(|s| format!("/{rel}").contains(s)) {
                    out.insert(rel, fs::read(&p).unwrap());
                }
            }
        }
    }
    out
}

#[test]
fn second_checkout_reuses_units_under_trim_paths() {
    if !trim_paths_stable() {
        eprintln!("skipped: trim-paths needs Cargo 1.101");
        return;
    }
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("portable");
    let _ = fs::remove_dir_all(&base);
    let store = base.join("store");
    let a = base.join("a");
    let b = base.join("a-longer-path").join("b");
    project(&a);
    project(&b);

    let (hit, compiled) = oil_build(&a, &store);
    assert_eq!(hit, 0);
    assert!(compiled >= 4, "{compiled}");

    // gen's build script, its run's compile of gen, and nothing that names the checkout
    let (hit, compiled) = oil_build(&b, &store);
    assert!(hit >= 2, "second checkout took {hit} from the store");
    assert!(
        compiled >= 2,
        "here and app name their checkout: {compiled}"
    );

    // byte-identical to stock cargo in the same checkout
    let oil_target = b.join("oil-target");
    fs::rename(b.join("target"), &oil_target).unwrap();
    let out = cmd("cargo", &b, &store)
        .args(["build", "--offline"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (oil, stock) = (files(&oil_target), files(&b.join("target")));
    let differ: Vec<_> = stock
        .iter()
        .filter(|(k, v)| oil.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .chain(oil.keys().filter(|k| !stock.contains_key(*k)).cloned())
        .collect();
    assert!(differ.is_empty(), "differ from stock: {differ:?}");
    let run = Command::new(oil_target.join("debug/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "14 true");
}

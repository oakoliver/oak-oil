// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! What a replayed plan must notice beyond manifests and env, as stock Cargo
//! does: a `rerun-if-changed` path outside the package (present or not yet
//! created), and a toolchain binary replaced in place (`rustup update`).
//! And a replay holds Cargo's build-dir lock, so a concurrent stock `cargo`
//! and the replay never write the same target dir at once.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

struct Ws {
    dir: PathBuf,
    shared: PathBuf,
    target: PathBuf,
    store: PathBuf,
    rustc: Option<PathBuf>,
}

impl Ws {
    fn new(name: &str) -> Ws {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&base);
        let ws = Ws {
            dir: base.join("ws"),
            shared: base.join("shared"),
            target: base.join("target"),
            store: base.join("store"),
            rustc: None,
        };
        fs::create_dir_all(ws.dir.join("src")).unwrap();
        fs::create_dir_all(&ws.shared).unwrap();
        fs::write(ws.shared.join("value.txt"), "one").unwrap();
        fs::write(
            ws.dir.join("Cargo.toml"),
            "[package]\nname = \"watch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        // Reads a file outside the package, and one that may not exist yet.
        fs::write(
            ws.dir.join("build.rs"),
            "fn main() {\n    \
             println!(\"cargo:rerun-if-changed=build.rs\");\n    \
             println!(\"cargo:rerun-if-changed=../shared/value.txt\");\n    \
             println!(\"cargo:rerun-if-changed=../shared/later.txt\");\n    \
             let v = std::fs::read_to_string(\"../shared/value.txt\").unwrap();\n    \
             let l = std::fs::read_to_string(\"../shared/later.txt\").unwrap_or_else(|_| \"none\".into());\n    \
             println!(\"cargo:rustc-env=WATCH_VALUE={} {}\", v.trim(), l.trim());\n}\n",
        )
        .unwrap();
        fs::write(
            ws.dir.join("src/main.rs"),
            "fn main() { println!(\"{}\", env!(\"WATCH_VALUE\")); }\n",
        )
        .unwrap();
        ws
    }

    fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.current_dir(&self.dir)
            .env("CARGO_TARGET_DIR", &self.target)
            .env("OAKOIL_HOME", &self.store)
            .env("OAKOIL_SYNC_STORE", "1")
            .env("CARGO_INCREMENTAL", "0");
        match &self.rustc {
            Some(r) => c.env("RUSTC", r),
            None => c.env_remove("RUSTC"),
        };
        c
    }

    fn oil_build(&self) -> Output {
        self.cmd(env!("CARGO_BIN_EXE_cargo-oil"))
            .args(["build", "--offline"])
            .output()
            .unwrap()
    }

    /// `cargo oil build`, then what the binary prints; and oil's stderr.
    fn build(&self) -> (String, String) {
        let out = self.oil_build();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "cargo oil build failed:\n{stderr}");
        let run = Command::new(self.target.join("debug").join("watch"))
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&run.stdout).trim().to_string(),
            stderr,
        )
    }
}

/// Rewrites a file with a later mtime than any stamp taken so far.
fn rewrite(p: &Path, text: &str) {
    fs::write(p, text).unwrap();
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
}

fn replayed_without_work(stderr: &str) -> bool {
    stderr.contains("0 from store, 0 compiled") && !stderr.contains("re-planning")
}

#[test]
fn rerun_if_changed_outside_the_package() {
    let ws = Ws::new("rerun_if_changed_outside_the_package");
    assert_eq!(ws.build().0, "one none");
    let (got, stderr) = ws.build();
    assert_eq!(got, "one none");
    assert!(replayed_without_work(&stderr), "{stderr}");

    rewrite(&ws.shared.join("value.txt"), "two");
    let (got, stderr) = ws.build();
    assert_eq!(got, "two none", "{stderr}");
    assert!(stderr.contains("value.txt changed"), "{stderr}");

    // a declared path that did not exist at record time, created now
    rewrite(&ws.shared.join("later.txt"), "here");
    let (got, stderr) = ws.build();
    assert_eq!(got, "two here", "{stderr}");
    assert!(stderr.contains("later.txt changed"), "{stderr}");
}

#[test]
fn toolchain_replaced_in_place_replans() {
    let mut ws = Ws::new("toolchain_replaced_in_place_replans");
    // A rustc at a fixed path, replaced in place as `rustup update` does.
    let real = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let real = PathBuf::from(String::from_utf8_lossy(&real.stdout).trim())
        .join("bin")
        .join("rustc");
    let shim = ws.dir.parent().unwrap().join("toolchain").join("rustc");
    fs::create_dir_all(shim.parent().unwrap()).unwrap();
    rewrite(
        &shim,
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", real.display()),
    );
    Command::new("chmod")
        .args(["+x", shim.to_str().unwrap()])
        .status()
        .unwrap();
    ws.rustc = Some(shim.clone());

    assert_eq!(ws.build().0, "one none");
    let (_, stderr) = ws.build();
    assert!(replayed_without_work(&stderr), "{stderr}");

    rewrite(
        &shim,
        &format!("#!/bin/sh\n# updated\nexec '{}' \"$@\"\n", real.display()),
    );
    let (got, stderr) = ws.build();
    assert_eq!(got, "one none");
    assert!(
        stderr.contains("re-planning") && stderr.contains("toolchain/rustc changed"),
        "{stderr}"
    );
}

#[test]
#[allow(clippy::incompatible_msrv)] // the test runs on the current toolchain
fn replay_waits_for_cargos_build_lock() {
    let ws = Ws::new("replay_waits_for_cargos_build_lock");
    assert_eq!(ws.build().0, "one none");
    // Cargo 1.100 has `.cargo-build-lock`; before the build-dir split, only
    // `.cargo-lock`.
    let debug = ws.target.join("debug");
    let lock_file = [".cargo-build-lock", ".cargo-lock"]
        .map(|n| debug.join(n))
        .into_iter()
        .find(|p| p.is_file())
        .expect("no Cargo lock file in the profile dir");
    let held = fs::File::open(&lock_file).unwrap();
    held.lock().unwrap();

    let mut child = ws
        .cmd(env!("CARGO_BIN_EXE_cargo-oil"))
        .args(["build", "--offline"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the replay did not wait for the lock"
    );
    held.unlock().unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("waiting for the lock"), "{stderr}");
    assert!(replayed_without_work(&stderr), "{stderr}");
}

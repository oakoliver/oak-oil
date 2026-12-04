// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! What Cargo says about a build, from its stable JSON messages
//! (`--message-format=json-diagnostic-rendered-ansi`): every unit it
//! considered, fresh or not, with its output files, and every build-script
//! run. Compiler diagnostics are printed as Cargo would print them.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One compile unit as Cargo reported it.
#[derive(Debug, Clone)]
pub struct Artifact {
    pub target_name: String,
    pub filenames: Vec<PathBuf>,
    pub fresh: bool,
}

#[derive(Default, Debug)]
pub struct Report {
    pub ok: bool,
    pub artifacts: Vec<Artifact>,
    /// Build-script run dirs, from `out_dir`: `<profile>/build/<pkg>-<id>`,
    /// or with Cargo's per-unit layout (1.100) both `<unit dir>/run` and
    /// `<unit dir>/out`.
    pub run_dirs: Vec<PathBuf>,
}

/// Runs `cargo <args>` with JSON messages; `env` is added to Cargo's env.
pub fn run(cwd: &Path, args: &[String], env: &[(&str, &std::ffi::OsStr)]) -> io::Result<Report> {
    let mut cmd = Command::new("cargo");
    cmd.args(args)
        .arg("--message-format=json-diagnostic-rendered-ansi")
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let mut r = Report::default();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line?;
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            println!("{line}"); // not a message: build output Cargo passes through
            continue;
        };
        match v["reason"].as_str() {
            Some("compiler-artifact") => r.artifacts.push(Artifact {
                target_name: v["target"]["name"].as_str().unwrap_or_default().to_string(),
                filenames: v["filenames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f.as_str().map(PathBuf::from))
                    .collect(),
                fresh: v["fresh"].as_bool().unwrap_or(false),
            }),
            Some("build-script-executed") => {
                if let Some(run_dir) = v["out_dir"].as_str().and_then(|o| Path::new(o).parent()) {
                    if unit_dir(run_dir).is_some() {
                        r.run_dirs.push(run_dir.join("run"));
                        r.run_dirs.push(run_dir.join("out"));
                    } else {
                        r.run_dirs.push(run_dir.to_path_buf());
                    }
                }
            }
            Some("compiler-message") => {
                if let Some(text) = v["message"]["rendered"].as_str() {
                    let _ = io::stderr().write_all(text.as_bytes());
                }
            }
            _ => {}
        }
    }
    r.ok = child.wait()?.success();
    Ok(r)
}

/// `<name>-<16 hex>` (optionally `lib` prefix and extensions) → the hex id.
pub fn hash_id(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    let (_, id) = stem.rsplit_once('-')?;
    (id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn is_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A unit dir of Cargo's per-unit build-dir layout (Cargo 1.100):
/// `<profile>/build/<pkg>/<id>`, holding `out/` (rustc's outputs, or a
/// build script's OUT_DIR), `fingerprint/` and, for a build-script run,
/// `run/`. Returns (profile dir, package, id).
pub fn unit_dir(d: &Path) -> Option<(PathBuf, String, String)> {
    let id = d.file_name()?.to_str()?;
    let pkg_dir = d.parent()?;
    let build = pkg_dir.parent()?;
    (is_id(id) && build.file_name()? == "build").then(|| {
        (
            build.parent().unwrap_or(build).to_path_buf(),
            pkg_dir.file_name().unwrap().to_string_lossy().to_string(),
            id.to_string(),
        )
    })
}

/// The package a build-script dir belongs to: `<profile>/build/<pkg>-<id>`,
/// or `<profile>/build/<pkg>/<id>` and its `out` and `run` (Cargo 1.100).
pub fn pkg_of_dir(p: &Path) -> Option<String> {
    if let Some((_, pkg, _)) = unit_dir(p).or_else(|| p.parent().and_then(unit_dir)) {
        return Some(pkg);
    }
    Some(
        p.file_name()?
            .to_string_lossy()
            .rsplit_once('-')?
            .0
            .to_string(),
    )
}

/// The dir Cargo uplifts a unit's final outputs into, and where examples
/// go, for a rustc out dir of either layout.
pub fn uplift_dirs(out_dir: &Path) -> Vec<PathBuf> {
    match out_dir.parent().and_then(unit_dir) {
        Some((profile, _, _)) => vec![profile.join("examples"), profile],
        None => out_dir
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect(),
    }
}

/// The unit's profile dir and Cargo unit id, from one of its output files:
/// `<profile>/deps/libx-<id>.rlib`, `<profile>/examples/x-<id>`,
/// `<profile>/build/<pkg>-<id>/build-script-build`, or any file in
/// `<profile>/build/<pkg>/<id>/out/` (Cargo 1.100). `None` for files with no
/// id in their path (uplifted copies, `cdylib` crates before 1.100).
pub fn unit_of_file(f: &Path) -> Option<(PathBuf, String)> {
    let parent = f.parent()?;
    let dir_name = parent.file_name()?.to_str()?;
    if dir_name == "out"
        && let Some((profile, _, id)) = parent.parent().and_then(unit_dir)
    {
        return Some((profile, id));
    }
    if dir_name == "deps" || dir_name == "examples" {
        let id = hash_id(f.file_name()?.to_str()?)?;
        return Some((parent.parent()?.to_path_buf(), id.to_string()));
    }
    let grand = parent.parent()?;
    if grand.file_name()?.to_str()? == "build" {
        let id = hash_id(dir_name)?;
        return Some((grand.parent()?.to_path_buf(), id.to_string()));
    }
    None
}

/// Files with the same size and nanosecond mtime: Cargo's uplifted copy and
/// its original in `deps/`.
pub fn stat_key(p: &Path) -> Option<(u64, i64, i64)> {
    let m = fs::metadata(p).ok()?;
    Some((m.len(), m.mtime(), m.mtime_nsec()))
}

/// Every fingerprint dir of a profile: `<profile>/.fingerprint/<pkg>-<id>`
/// and `<profile>/build/<pkg>/<id>/fingerprint` (Cargo 1.100).
pub fn all_fingerprint_dirs(profile: &Path) -> Vec<PathBuf> {
    let read = |d: PathBuf| {
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
    };
    let mut v: Vec<PathBuf> = read(profile.join(".fingerprint")).collect();
    for pkg in read(profile.join("build")) {
        if pkg
            .file_name()
            .is_some_and(|n| hash_id(&n.to_string_lossy()).is_some())
        {
            continue; // `<pkg>-<id>`: a build-script dir of the older layout
        }
        v.extend(
            read(pkg)
                .map(|u| u.join("fingerprint"))
                .filter(|f| f.is_dir()),
        );
    }
    v
}

/// The unit id of a fingerprint dir of either layout.
pub fn fingerprint_dir_id(d: &Path) -> Option<String> {
    if d.file_name()? == "fingerprint" {
        return d.parent().and_then(unit_dir).map(|(_, _, id)| id);
    }
    let (_, id) = d.file_name()?.to_str()?.rsplit_once('-')?;
    is_id(id).then(|| id.to_string())
}

/// Cargo's fingerprint dirs for a unit that has no id in its file names
/// (`cdylib` crates): every fingerprint dir holding `lib-`, `bin-` or
/// `example-<target>`, newest first.
pub fn fingerprint_dirs_by_target(profile: &Path, target_name: &str) -> Vec<PathBuf> {
    let files = ["lib", "bin", "example"].map(|k| format!("{k}-{target_name}"));
    let mut v: Vec<(i64, PathBuf)> = all_fingerprint_dirs(profile)
        .into_iter()
        .filter_map(|d| {
            let m = files.iter().find_map(|f| fs::metadata(d.join(f)).ok())?;
            Some((m.mtime() * 1_000_000_000 + m.mtime_nsec(), d))
        })
        .collect();
    v.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    v.into_iter().map(|(_, p)| p).collect()
}

/// The fingerprint dir of a unit id: `<profile>/.fingerprint/<pkg>-<id>`,
/// or `<profile>/build/<pkg>/<id>/fingerprint` (Cargo 1.100).
pub fn fingerprint_dir_by_id(profile: &Path, id: &str) -> Option<PathBuf> {
    let suffix = format!("-{id}");
    let old = fs::read_dir(profile.join(".fingerprint"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
        });
    old.or_else(|| {
        fs::read_dir(profile.join("build"))
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path().join(id).join("fingerprint"))
            .find(|f| f.is_dir())
    })
}

/// The fingerprint dir of a build-script run dir of either layout.
/// Package name of a build-script run dir: `<unit dir>/run` (Cargo 1.100) or
/// `<profile>/build/<pkg>-<id>`.
pub fn run_dir_package(run_dir: &Path) -> Option<String> {
    if run_dir.file_name()? == "run" {
        return unit_dir(run_dir.parent()?).map(|(_, pkg, _)| pkg);
    }
    let name = run_dir.file_name()?.to_str()?;
    let (pkg, id) = name.rsplit_once('-')?;
    is_id(id).then(|| pkg.to_string())
}

pub fn run_fingerprint_dir(run_dir: &Path) -> Option<PathBuf> {
    if run_dir.file_name()? == "run" {
        let unit = run_dir.parent()?;
        return unit_dir(unit).map(|_| unit.join("fingerprint"));
    }
    if run_dir.file_name()? == "out" && run_dir.parent().and_then(unit_dir).is_some() {
        return None; // paired through its `run` sibling
    }
    let profile = run_dir.parent()?.parent()?;
    Some(profile.join(".fingerprint").join(run_dir.file_name()?))
}

/// Profile dir of an output file, whatever its layout.
pub fn profile_of_file(f: &Path) -> Option<PathBuf> {
    if let Some((profile, _)) = unit_of_file(f) {
        return Some(profile);
    }
    let parent = f.parent()?;
    match parent.file_name()?.to_str()? {
        "deps" | "examples" => parent.parent().map(Path::to_path_buf),
        _ => Some(parent.to_path_buf()), // uplifted into the profile dir
    }
}

/// Index of record outputs by (size, mtime) for mapping uplifted files back
/// to their unit.
pub fn stat_index<'a>(
    outputs: impl Iterator<Item = (&'a str, PathBuf)>,
) -> HashMap<(u64, i64, i64), String> {
    let mut m = HashMap::new();
    for (key, p) in outputs {
        if let Some(k) = stat_key(&p) {
            m.insert(k, key.to_string());
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_from_paths() {
        assert_eq!(
            unit_of_file(Path::new(
                "/t/x86_64-apple-darwin/debug/deps/libserde-b611c61aabb71f5f.rlib"
            )),
            Some((
                PathBuf::from("/t/x86_64-apple-darwin/debug"),
                "b611c61aabb71f5f".into()
            ))
        );
        assert_eq!(
            unit_of_file(Path::new(
                "/t/debug/build/libc-57a6e4d171dba0c1/build-script-build"
            )),
            Some((PathBuf::from("/t/debug"), "57a6e4d171dba0c1".into()))
        );
        assert_eq!(unit_of_file(Path::new("/t/debug/my-app")), None);
        assert_eq!(
            unit_of_file(Path::new("/t/debug/deps/libffi_shim.dylib")),
            None
        );
        assert_eq!(
            profile_of_file(Path::new("/t/debug/my-app")),
            Some(PathBuf::from("/t/debug"))
        );
    }

    #[test]
    fn per_unit_layout() {
        let f = Path::new("/t/debug/build/fx-app/0a3c6244cbbbedd3/out/fx_app");
        assert_eq!(
            unit_of_file(f),
            Some((PathBuf::from("/t/debug"), "0a3c6244cbbbedd3".into()))
        );
        assert_eq!(profile_of_file(f), Some(PathBuf::from("/t/debug")));
        let run = Path::new("/t/debug/build/fx-gen/19177aea33ee9436/run");
        assert_eq!(pkg_of_dir(run).as_deref(), Some("fx-gen"));
        // OUT_DIR's parent, the unit dir itself
        assert_eq!(pkg_of_dir(run.parent().unwrap()).as_deref(), Some("fx-gen"));
        assert_eq!(
            run_fingerprint_dir(run),
            Some(PathBuf::from(
                "/t/debug/build/fx-gen/19177aea33ee9436/fingerprint"
            ))
        );
        assert_eq!(
            run_fingerprint_dir(Path::new("/t/debug/build/fx-gen/19177aea33ee9436/out")),
            None
        );
        assert_eq!(
            fingerprint_dir_id(Path::new(
                "/t/debug/build/fx-gen/19177aea33ee9436/fingerprint"
            ))
            .as_deref(),
            Some("19177aea33ee9436")
        );
        assert_eq!(
            uplift_dirs(Path::new("/t/debug/build/fx-app/0a3c6244cbbbedd3/out")),
            vec![
                PathBuf::from("/t/debug/examples"),
                PathBuf::from("/t/debug")
            ]
        );
        // The older layout is unchanged.
        let old = Path::new("/t/debug/build/fx-gen-b7f2cc0fda482a28");
        assert_eq!(pkg_of_dir(old).as_deref(), Some("fx-gen"));
        assert_eq!(
            run_fingerprint_dir(old),
            Some(PathBuf::from(
                "/t/debug/.fingerprint/fx-gen-b7f2cc0fda482a28"
            ))
        );
        assert_eq!(
            uplift_dirs(Path::new("/t/debug/deps")),
            vec![PathBuf::from("/t/debug")]
        );
        // A build script's OUT_DIR in the older layout is not a unit.
        assert_eq!(
            unit_of_file(Path::new(
                "/t/debug/build/fx-gen-b7f2cc0fda482a28/out/generated.rs"
            )),
            None
        );
    }
}

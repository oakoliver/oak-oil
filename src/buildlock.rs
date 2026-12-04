// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! Cargo's build-directory lock, held while the executor writes a target
//! dir, so a stock `cargo` (or rust-analyzer) on the same dir waits instead
//! of reading half-restored outputs, and the executor waits for them.
//!
//! Cargo 1.100 takes three `flock`s per profile dir, the artifact locks
//! (`.cargo-lock`, `.cargo-artifact-lock`) first and `.cargo-build-lock`
//! last. Holding only the last one serializes with Cargo without a
//! lock-order deadlock. Cargo before the build-dir split has only
//! `.cargo-lock`.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub struct Held(#[allow(dead_code)] Vec<File>);

/// Locks every profile dir below `target` that holds one of `within`.
pub fn acquire(target: &Path, within: &[PathBuf]) -> Held {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in children(target)
        .into_iter()
        .chain(children(target).iter().flat_map(|d| children(d)))
    {
        if (d.join(".cargo-build-lock").is_file() || d.join(".cargo-lock").is_file())
            && within.iter().any(|w| w.starts_with(&d))
        {
            dirs.push(d);
        }
    }
    dirs.sort();
    dirs.dedup();
    let mut held = Vec::new();
    for d in dirs {
        let f = d.join(".cargo-build-lock");
        let f = if f.is_file() {
            f
        } else {
            d.join(".cargo-lock")
        };
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&f) else {
            continue;
        };
        let fd = file.as_raw_fd();
        // SAFETY: flock on an open descriptor; released when `file` closes.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            eprintln!(
                "oil: waiting for the lock on {} (another cargo is building)",
                d.display()
            );
            if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
                continue;
            }
        }
        held.push(file);
    }
    Held(held)
}

fn children(d: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_only_profile_dirs_of_the_plan() {
        let t = std::env::temp_dir().join(format!("oil-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        for d in ["debug", "release", "x86_64-apple-darwin/debug"] {
            std::fs::create_dir_all(t.join(d)).unwrap();
            File::create(t.join(d).join(".cargo-build-lock")).unwrap();
        }
        let held = acquire(&t, &[t.join("debug/build/a/0123456789abcdef/fingerprint")]);
        assert_eq!(held.0.len(), 1);
        // a second taker of debug's lock would block; release's is free
        let other = File::open(t.join("release/.cargo-build-lock")).unwrap();
        assert_eq!(
            unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let busy = File::open(t.join("debug/.cargo-build-lock")).unwrap();
        assert_ne!(
            unsafe { libc::flock(busy.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(held);
        assert_eq!(
            unsafe { libc::flock(busy.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let _ = std::fs::remove_dir_all(&t);
    }
}

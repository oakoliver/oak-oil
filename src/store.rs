// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! The content-addressed store under `~/.oakoil` (or `$OAKOIL_HOME`).
//!
//! Two levels, like a compiler cache:
//! - `manifests/<mkey>/<obj>.json`: for one command line + flags + dependency
//!   contents (the manifest key), the source files and env vars a past compile
//!   read and their hashes then. Several entries per key, one per source state.
//! - `objects/<obj>/`: the outputs of that compile, stored once.
//! - `blobs/<blake3>`: file contents. Object files of 4 KiB and more are hard
//!   links to their blob, so the same bytes stored by several objects (one
//!   crate built in several projects or worktrees) take disk once, on every
//!   filesystem. Store files are never written in place; restores copy
//!   (clone) them out.
//!
//! Paths inside the target dir are stored as `{T}` so units whose artifacts
//! hold no target path can be shared across projects.

use crate::hashing::{HashCache, hash_bytes, hash_file};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

pub const TARGET_TOKEN: &str = "{T}";

fn shard(id: &str) -> &str {
    id.get(..2).unwrap_or("__")
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub obj: String,
    /// (path with `{T}`, blake3)
    pub inputs: Vec<(String, String)>,
    pub env: Vec<(String, Option<String>)>,
    /// (file name, blake3 of the stored bytes)
    pub files: Vec<(String, String)>,
    /// rustc's stderr (JSON diagnostics and artifact notices), with `{T}`.
    pub stderr: Vec<String>,
}

pub struct Store {
    root: PathBuf,
    /// Bytes of new blobs this process stored, for `gc::auto`.
    added: AtomicU64,
    /// Bytes this process copied (cloned) out of the store into target dirs.
    restored: AtomicU64,
    /// Bytes this process copied into the store (before deduplication).
    copied: AtomicU64,
}

/// Files below this size are not linked to blobs: they take a block either
/// way, and a few small files (empty ones) are in almost every object, more
/// than ext4's 65,000 links per inode.
pub const BLOB_MIN: u64 = 4096;

/// Written into an object dir once its files are linked to blobs.
pub const DEDUP_MARK: &str = ".blobs";

pub fn blob_path(root: &Path, hash: &str) -> PathBuf {
    root.join("blobs").join(shard(hash)).join(hash)
}

/// Replace `p` (a file in the store) by a hard link to its blob, creating the
/// blob from `p` when it is new. `known` is the file's hash when the caller
/// has it (a new object: the hash its entry lists, taken from the file it was
/// copied from), so the file is not read again; otherwise it is hashed. An
/// existing blob of another size is left alone. Returns the bytes of a new
/// blob (0 when the blob existed or the file is too small). A file that
/// cannot take another link stays as is.
pub fn link_blob(root: &Path, p: &Path, known: Option<&str>) -> io::Result<u64> {
    let md = fs::symlink_metadata(p)?;
    if !md.is_file() || md.nlink() > 1 || md.len() < BLOB_MIN {
        return Ok(0);
    }
    let h = match known {
        Some(h) => h.to_string(),
        None => hash_file(p)?,
    };
    let blob = blob_path(root, &h);
    if fs::metadata(&blob).is_ok_and(|b| b.len() != md.len()) {
        return Ok(0); // not the same bytes: keep the file
    }
    fs::create_dir_all(blob.parent().unwrap())?;
    match fs::hard_link(p, &blob) {
        Ok(()) => Ok(md.blocks() * 512),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let name = p.file_name().unwrap().to_string_lossy();
            let tmp = p.with_file_name(format!(".{name}.{}.link", std::process::id()));
            let _ = fs::remove_file(&tmp);
            match fs::hard_link(&blob, &tmp) {
                Ok(()) => fs::rename(&tmp, p).map(|()| 0),
                Err(e) if e.raw_os_error() == Some(libc::EMLINK) => Ok(0),
                Err(e) => Err(e),
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::EMLINK) => Ok(0),
        Err(e) => Err(e),
    }
}

/// Link every file of an object dir to its blob (objects stored before
/// blobs existed), keeping the dir's mtime: `gc` reads it as the store time.
/// Returns the bytes of new blobs.
pub fn dedup_object(root: &Path, dir: &Path) -> io::Result<u64> {
    let mtime = fs::metadata(dir)?.modified()?;
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    let mut added = 0;
    for rel in files {
        let name = rel.to_string_lossy();
        if name == ".last-use" || name == DEDUP_MARK {
            continue;
        }
        added += link_blob(root, &dir.join(&rel), None)?;
    }
    fs::write(dir.join(DEDUP_MARK), b"")?;
    File::open(dir)?.set_modified(mtime)?;
    Ok(added)
}

/// The checkout's root (the Cargo workspace root) is written as a token
/// too, so a unit built with `trim-paths` whose outputs hold no path of the
/// checkout can be reused by another checkout of the same project.
pub const ROOT_TOKEN: &str = "{R}";

static ROOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Env var that hands the root to the rustc wrapper and the store drain.
pub const ROOT_ENV: &str = "OAKOIL_ROOT";

/// The front end sets the root once, before any key is computed.
/// `OAKOIL_PORTABLE=0` turns sharing across checkouts off.
pub fn init_checkout_root(root: Option<&Path>) {
    let off = std::env::var("OAKOIL_PORTABLE").is_ok_and(|v| v == "0");
    let _ = ROOT.set(
        root.filter(|_| !off)
            .map(|r| r.to_string_lossy().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty()),
    );
}

/// The checkout's root: set by `init_checkout_root`, or (in the wrapper and
/// the drain) taken from `OAKOIL_ROOT`.
pub fn portable_root() -> Option<&'static str> {
    ROOT.get_or_init(|| {
        std::env::var(ROOT_ENV)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
    })
    .as_deref()
}

/// Outputs stored as text with the target dir (and portable root) replaced
/// by tokens, rewritten on restore: rustc's dep-info, and the remap table
/// rustc writes next to an artifact under `trim-paths` (Rust 1.101), which
/// names the workspace and target dirs. Neither is compared by hash.
pub fn is_text_sidecar(name: &str) -> bool {
    name.ends_with(".d") || name.ends_with(".trim-paths.json")
}

pub fn norm(s: &str, target: &str) -> String {
    let s = s.replace(target, TARGET_TOKEN);
    match portable_root() {
        Some(r) => s.replace(r, ROOT_TOKEN),
        None => s,
    }
}

pub fn denorm(s: &str, target: &str) -> String {
    let s = s.replace(TARGET_TOKEN, target);
    match portable_root() {
        Some(r) => s.replace(ROOT_TOKEN, r),
        None => s,
    }
}

impl Store {
    pub fn open() -> io::Result<Store> {
        let root = std::env::var_os("OAKOIL_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".oakoil")
            });
        for d in ["objects", "manifests", "tmp", "blobs"] {
            fs::create_dir_all(root.join(d))?;
        }
        Ok(Store {
            root,
            added: AtomicU64::new(0),
            restored: AtomicU64::new(0),
            copied: AtomicU64::new(0),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Bytes of new blobs stored by this process so far.
    pub fn added(&self) -> u64 {
        self.added.load(Ordering::Relaxed)
    }

    /// Bytes restored from the store into target dirs by this process.
    pub fn restored(&self) -> u64 {
        self.restored.load(Ordering::Relaxed)
    }

    /// Bytes copied into the store by this process, before deduplication.
    pub fn copied(&self) -> u64 {
        self.copied.load(Ordering::Relaxed)
    }

    fn count_restored(&self, n: u64) {
        self.restored.fetch_add(n, Ordering::Relaxed);
    }

    /// Link the files of a new object (still in `tmp`) to blobs, named by
    /// the hashes its entry lists.
    fn link_new_object(&self, dir: &Path, listed: &[(String, String)]) -> io::Result<()> {
        let mut added = 0;
        for (rel, h) in listed {
            added += link_blob(&self.root, &dir.join(rel), Some(h))?;
        }
        fs::write(dir.join(DEDUP_MARK), b"")?;
        self.added.fetch_add(added, Ordering::Relaxed);
        Ok(())
    }

    fn manifest_dir(&self, mkey: &str) -> PathBuf {
        self.root.join("manifests").join(shard(mkey)).join(mkey)
    }

    /// An empty or malformed id maps to a path that does not exist, so a
    /// lookup misses and a restore fails with an error, never a panic.
    fn object_dir(&self, obj: &str) -> PathBuf {
        self.root.join("objects").join(shard(obj)).join(obj)
    }

    /// The newest entry for `mkey` whose recorded inputs still hash the same.
    pub fn lookup(
        &self,
        mkey: &str,
        target: &str,
        hc: &HashCache,
        env_get: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Entry> {
        let dir = self.manifest_dir(mkey);
        let mut entries: Vec<(SystemTime, PathBuf)> = fs::read_dir(&dir)
            .ok()?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.0));
        for (_, path) in entries {
            let Ok(e) = fs::read(&path)
                .map_err(drop)
                .and_then(|b| serde_json::from_slice::<Entry>(&b).map_err(drop))
            else {
                continue;
            };
            let inputs_ok = e.inputs.iter().all(|(p, h)| {
                hc.get(Path::new(&denorm(p, target)))
                    .is_ok_and(|now| &now == h)
            });
            // Values are compared with the target dir and checkout root as
            // tokens: an OUT_DIR names the checkout it was recorded in.
            let env_ok = e.env.iter().all(|(k, v)| {
                env_get(k).map(|now| norm(&now, target)) == v.as_deref().map(|v| norm(v, target))
            });
            if inputs_ok && env_ok && self.complete(&e) {
                return Some(e);
            }
        }
        None
    }

    /// The entry's object holds every file it lists, and more than dep-info:
    /// every compile leaves an artifact beside it. Older versions could store
    /// an entry while a later build was rewriting the outputs (dep-info only),
    /// or name files that an existing object of the same id lacked.
    fn complete(&self, e: &Entry) -> bool {
        let obj = self.object_dir(&e.obj);
        e.files.iter().any(|(n, _)| !is_text_sidecar(n))
            && e.files.iter().all(|(n, _)| obj.join(n).is_file())
    }

    /// True when `out_dir` already holds exactly this entry's outputs.
    pub fn is_present(&self, e: &Entry, out_dir: &Path, hc: &HashCache) -> bool {
        e.files.iter().all(|(name, h)| {
            is_text_sidecar(name) && out_dir.join(name).is_file()
                || hc.get(&out_dir.join(name)).is_ok_and(|now| &now == h)
        })
    }

    /// Clone the entry's files into `out_dir` (APFS clonefile through
    /// `fs::copy`: independent files, no extra disk) and stamp them now, so
    /// Cargo and later units see them as new.
    pub fn materialize(
        &self,
        e: &Entry,
        out_dir: &Path,
        target: &str,
        hc: &HashCache,
    ) -> io::Result<()> {
        let obj = self.object_dir(&e.obj);
        let now = SystemTime::now();
        fs::create_dir_all(out_dir)?;
        for (name, h) in &e.files {
            let dst = out_dir.join(name);
            let _ = fs::remove_file(&dst);
            if is_text_sidecar(name) {
                fs::write(&dst, denorm(&fs::read_to_string(obj.join(name))?, target))?;
            } else {
                self.count_restored(fs::copy(obj.join(name), &dst)?);
                File::options().write(true).open(&dst)?.set_modified(now)?;
                hc.seed(&dst, h);
            }
        }
        // Rewritten .d files and seeded hashes are newer than the clones.
        for (name, _) in e.files.iter().filter(|(n, _)| is_text_sidecar(n)) {
            File::options()
                .write(true)
                .open(out_dir.join(name))?
                .set_modified(now)?;
        }
        self.touch(&e.obj);
        Ok(())
    }

    /// Record that an object was just used, for `gc`. At most one write an
    /// hour per object, so no-op builds stay read-only in practice.
    pub fn touch(&self, obj: &str) {
        let f = self.object_dir(obj).join(".last-use");
        let recent = fs::metadata(&f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age.as_secs() < 3600);
        if !recent {
            let _ = fs::write(f, b"");
        }
    }

    /// Store the outputs of a finished compile under `mkey`. With
    /// `not_after`, an output modified after that time (rewritten by a later
    /// compile) aborts the put with `ErrorKind::Interrupted`; it is checked
    /// after each file is read, so the bytes stored are the compile's own.
    #[allow(clippy::too_many_arguments)]
    pub fn put(
        &self,
        mkey: &str,
        inputs: Vec<(String, String)>,
        env: Vec<(String, Option<String>)>,
        outputs: &[PathBuf],
        stderr: Vec<String>,
        target: &str,
        hc: &HashCache,
        not_after: Option<SystemTime>,
    ) -> io::Result<Entry> {
        let unchanged = |p: &Path| -> io::Result<()> {
            match not_after {
                Some(end) if fs::metadata(p)?.modified()? > end => Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    format!("{} rewritten since its compile", p.display()),
                )),
                _ => Ok(()),
            }
        };
        // The output names are part of the id: an existing object of this id
        // then holds the same files (older versions left it out).
        let names: Vec<_> = outputs.iter().filter_map(|p| p.file_name()).collect();
        let obj = hash_bytes(
            format!(
                "{mkey}\n{}\n{names:?}",
                serde_json::to_string(&(&inputs, &env)).unwrap_or_default()
            )
            .as_bytes(),
        );
        let final_dir = self.object_dir(&obj);
        let mut files = Vec::new();
        if final_dir.is_dir() {
            for p in outputs {
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                let h = if is_text_sidecar(&name) {
                    String::new()
                } else {
                    hc.get(p)?
                };
                unchanged(p)?;
                files.push((name, h));
            }
        } else {
            let tmp = self
                .root
                .join("tmp")
                .join(format!("{obj}.{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            fs::create_dir_all(&tmp)?;
            let copied = (|| -> io::Result<()> {
                for p in outputs {
                    let name = p.file_name().unwrap().to_string_lossy().to_string();
                    if is_text_sidecar(&name) {
                        fs::write(tmp.join(&name), norm(&fs::read_to_string(p)?, target))?;
                        files.push((name, String::new()));
                    } else {
                        let n = fs::copy(p, tmp.join(&name))?;
                        self.copied.fetch_add(n, Ordering::Relaxed);
                        files.push((name, hc.get(p)?));
                    }
                    unchanged(p)?;
                }
                Ok(())
            })();
            let linked = copied.and_then(|()| {
                let listed: Vec<_> = files
                    .iter()
                    .filter(|(_, h)| !h.is_empty())
                    .cloned()
                    .collect();
                self.link_new_object(&tmp, &listed)
            });
            if let Err(e) = linked {
                let _ = fs::remove_dir_all(&tmp);
                return Err(e);
            }
            fs::create_dir_all(final_dir.parent().unwrap())?;
            if fs::rename(&tmp, &final_dir).is_err() {
                let _ = fs::remove_dir_all(&tmp); // another process stored it first
            }
        }
        let env = env
            .into_iter()
            .map(|(k, v)| (k, v.map(|v| norm(&v, target))))
            .collect();
        let entry = Entry {
            obj: obj.clone(),
            inputs,
            env,
            files,
            stderr,
        };
        let mdir = self.manifest_dir(mkey);
        fs::create_dir_all(&mdir)?;
        let tmp = mdir.join(format!(".{obj}.{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&entry)?)?;
        fs::rename(tmp, mdir.join(format!("{obj}.json")))?;
        Ok(entry)
    }

    /// Store a whole directory (Cargo state such as a fingerprint dir or a
    /// build-script run dir) as one object; returns its id.
    pub fn put_tree(&self, dir: &Path, hc: &HashCache) -> io::Result<String> {
        let mut files = Vec::new();
        collect_files(dir, dir, &mut files)?;
        files.sort();
        let mut listing = Vec::new();
        for rel in &files {
            listing.push((rel.clone(), hc.get(&dir.join(rel))?));
        }
        let obj = hash_bytes(serde_json::to_string(&listing)?.as_bytes());
        let final_dir = self.object_dir(&obj);
        if !final_dir.is_dir() {
            let tmp = self
                .root
                .join("tmp")
                .join(format!("{obj}.{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            for rel in &files {
                let dst = tmp.join("tree").join(rel);
                fs::create_dir_all(dst.parent().unwrap())?;
                let n = fs::copy(dir.join(rel), dst)?;
                self.copied.fetch_add(n, Ordering::Relaxed);
            }
            fs::create_dir_all(&tmp)?;
            fs::write(tmp.join("tree.json"), serde_json::to_vec(&listing)?)?;
            let in_tree: Vec<(String, String)> = listing
                .iter()
                .map(|(rel, h)| {
                    (
                        Path::new("tree").join(rel).to_string_lossy().to_string(),
                        h.clone(),
                    )
                })
                .collect();
            if let Err(e) = self.link_new_object(&tmp, &in_tree) {
                let _ = fs::remove_dir_all(&tmp);
                return Err(e);
            }
            fs::create_dir_all(final_dir.parent().unwrap())?;
            if fs::rename(&tmp, &final_dir).is_err() {
                let _ = fs::remove_dir_all(&tmp);
            }
        }
        Ok(obj)
    }

    /// Recreate a stored directory, every file stamped now.
    pub fn restore_tree(&self, obj: &str, dir: &Path) -> io::Result<()> {
        let src = self.object_dir(obj);
        let listing: Vec<(PathBuf, String)> =
            serde_json::from_slice(&fs::read(src.join("tree.json"))?)?;
        let now = SystemTime::now();
        for (rel, _) in &listing {
            let dst = dir.join(rel);
            fs::create_dir_all(dst.parent().unwrap())?;
            let _ = fs::remove_file(&dst);
            self.count_restored(fs::copy(src.join("tree").join(rel), &dst)?);
            File::options().write(true).open(&dst)?.set_modified(now)?;
        }
        self.touch(obj);
        fs::create_dir_all(dir)
    }
}

impl Store {
    /// Like `restore_tree`, but only files that are missing.
    pub fn restore_tree_missing(&self, obj: &str, dir: &Path) -> io::Result<()> {
        let src = self.object_dir(obj);
        let listing: Vec<(PathBuf, String)> =
            serde_json::from_slice(&fs::read(src.join("tree.json"))?)?;
        let now = SystemTime::now();
        for (rel, _) in &listing {
            let dst = dir.join(rel);
            if dst.exists() {
                continue;
            }
            fs::create_dir_all(dst.parent().unwrap())?;
            self.count_restored(fs::copy(src.join("tree").join(rel), &dst)?);
            File::options().write(true).open(&dst)?.set_modified(now)?;
        }
        self.touch(obj);
        Ok(())
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            collect_files(root, &e.path(), out)?;
        } else if t.is_file() {
            out.push(e.path().strip_prefix(root).unwrap().to_path_buf());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn put_skips_outputs_rewritten_after_the_compile() {
        let base = std::env::temp_dir().join(format!("oil-store-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("store");
        for d in ["objects", "manifests", "tmp"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let store = Store {
            root,
            added: AtomicU64::new(0),
            restored: AtomicU64::new(0),
            copied: AtomicU64::new(0),
        };
        let out = base.join("out");
        fs::create_dir_all(&out).unwrap();
        let bin = out.join("app-0123456789abcdef");
        fs::write(&bin, b"compile 1").unwrap();
        let end = SystemTime::now();
        // A later compile rewrites the output before the drain stores it.
        File::options()
            .write(true)
            .open(&bin)
            .unwrap()
            .set_modified(end + Duration::from_secs(5))
            .unwrap();
        let hc = HashCache::default();
        let t = base.to_string_lossy().to_string();
        let put = |not_after| {
            store.put(
                "mkey",
                vec![],
                vec![("X".into(), Some("1".into()))],
                std::slice::from_ref(&bin),
                vec![],
                &t,
                &hc,
                not_after,
            )
        };
        let err = put(Some(end)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(
            store
                .lookup("mkey", &t, &hc, &|_| Some("1".into()))
                .is_none()
        );
        assert_eq!(fs::read_dir(store.root.join("tmp")).unwrap().count(), 0);
        // Without a bound (jobs spooled by older versions) it stores.
        put(None).unwrap();
        assert!(
            store
                .lookup("mkey", &t, &hc, &|_| Some("1".into()))
                .is_some()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn identical_outputs_share_one_blob() {
        let base = std::env::temp_dir().join(format!("oil-blob-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let store = Store {
            root: base.join("store"),
            added: AtomicU64::new(0),
            restored: AtomicU64::new(0),
            copied: AtomicU64::new(0),
        };
        for d in ["objects", "manifests", "tmp", "blobs"] {
            fs::create_dir_all(store.root.join(d)).unwrap();
        }
        let hc = HashCache::default();
        let big = vec![7u8; 64 * 1024];
        let mut stored = Vec::new();
        // The same rlib built in two projects, stored under two keys.
        for (i, mkey) in ["mkey-a", "mkey-b"].iter().enumerate() {
            let out = base.join(format!("p{i}/target/debug/deps"));
            fs::create_dir_all(&out).unwrap();
            let lib = out.join("libx-0123456789abcdef.rlib");
            fs::write(&lib, &big).unwrap();
            let t = base
                .join(format!("p{i}/target"))
                .to_string_lossy()
                .to_string();
            let e = store
                .put(
                    mkey,
                    vec![],
                    vec![],
                    std::slice::from_ref(&lib),
                    vec![],
                    &t,
                    &hc,
                    None,
                )
                .unwrap();
            stored.push(store.object_dir(&e.obj).join("libx-0123456789abcdef.rlib"));
        }
        let (a, b) = (
            fs::metadata(&stored[0]).unwrap(),
            fs::metadata(&stored[1]).unwrap(),
        );
        assert_ne!(stored[0], stored[1]);
        assert_eq!(a.ino(), b.ino(), "one blob, two links");
        assert_eq!(a.nlink(), 3);
        assert_eq!(
            store.added(),
            fs::metadata(&stored[0]).unwrap().blocks() * 512
        );
        // Restores are copies: writing one never changes the store.
        let dst = base.join("restored.rlib");
        fs::copy(&stored[0], &dst).unwrap();
        fs::write(&dst, b"changed").unwrap();
        assert_eq!(fs::read(&stored[1]).unwrap(), big);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_blob_of_another_size_is_not_linked() {
        let base = std::env::temp_dir().join(format!("oil-blob-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("blobs/ab")).unwrap();
        fs::write(base.join("blobs/ab/abcd"), vec![1u8; 4096]).unwrap();
        let f = base.join("x.rlib");
        fs::write(&f, vec![1u8; 8192]).unwrap();
        assert_eq!(link_blob(&base, &f, Some("abcd")).unwrap(), 0);
        assert_eq!(fs::metadata(&f).unwrap().nlink(), 1);
        let _ = fs::remove_dir_all(&base);
    }
}

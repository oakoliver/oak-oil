// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! `cargo oil gc`: keep the store (`~/.oakoil`) bounded.
//!
//! An object's last use is when it was last restored into a target dir or
//! confirmed present there, or when it was stored. Objects unused for longer
//! than the age limit go first; then the least recently used, until the
//! store fits 90% of the size limit, so the next builds do not trigger it
//! again at once. Bytes shared by several objects (hard links to one blob)
//! count once, split between them. A build that loses an object mid-restore fails
//! that restore and re-plans through Cargo: GC never produces a wrong output,
//! only a slower build.

use crate::store::{DEDUP_MARK, dedup_object};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub struct Limits {
    pub max_age: Duration,
    pub max_bytes: u64,
}

impl Limits {
    pub const DEFAULT_AGE_DAYS: u64 = 30;
    pub const DEFAULT_MAX_GIB: u64 = 40;

    /// Defaults, overridden by `OAKOIL_GC_MAX_AGE_DAYS` and `OAKOIL_GC_MAX_SIZE`.
    pub fn from_env() -> Limits {
        let days = std::env::var("OAKOIL_GC_MAX_AGE_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(Self::DEFAULT_AGE_DAYS);
        let bytes = std::env::var("OAKOIL_GC_MAX_SIZE")
            .ok()
            .and_then(|v| parse_size(&v))
            .unwrap_or(Self::DEFAULT_MAX_GIB << 30);
        Limits {
            max_age: Duration::from_secs(days * 86_400),
            max_bytes: bytes,
        }
    }
}

/// `40G`, `500M`, `1024` (bytes).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last()? {
        'G' | 'g' => (&s[..s.len() - 1], 1u64 << 30),
        'M' | 'm' => (&s[..s.len() - 1], 1u64 << 20),
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        _ => (s, 1),
    };
    num.trim()
        .parse::<f64>()
        .ok()
        .map(|n| (n * mult as f64) as u64)
}

pub fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.2} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b => format!("{:.0} KiB", b as f64 / 1024.0),
    }
}

#[derive(Debug, Clone)]
struct Object {
    dir: PathBuf,
    last_use: SystemTime,
    bytes: u64,
}

#[derive(Default, Debug)]
pub struct Report {
    pub objects: usize,
    pub bytes: u64,
    pub removed: usize,
    pub removed_bytes: u64,
    pub blobs_removed: usize,
    pub stale_manifests: usize,
}

/// Which objects to remove: past the age limit, then oldest first until the
/// rest fits the size limit, or 90% of it once the limit is exceeded.
fn select(mut objs: Vec<Object>, limits: &Limits, now: SystemTime) -> Vec<Object> {
    objs.sort_by_key(|o| o.last_use);
    let mut total: u64 = objs.iter().map(|o| o.bytes).sum();
    let fit = if total > limits.max_bytes {
        limits.max_bytes - limits.max_bytes / 10
    } else {
        limits.max_bytes
    };
    let mut out = Vec::new();
    for o in objs {
        let too_old = now
            .duration_since(o.last_use)
            .is_ok_and(|age| age > limits.max_age);
        if too_old || total > fit {
            total -= o.bytes;
            out.push(o);
        }
    }
    out
}

pub fn run(store_root: &Path, limits: &Limits, dry_run: bool) -> io::Result<Report> {
    let now = SystemTime::now();
    if !dry_run {
        // Stores written from here on count toward the next run.
        let _ = fs::remove_file(store_root.join(INGESTED));
        clear_tmp(&store_root.join("tmp"), now);
        dedup_objects(store_root)?;
    }
    let mut objects = scan_objects(&store_root.join("objects"))?;
    if dry_run {
        // The real run deduplicates first, which can bring the store under
        // the limit: size objects as they will be after it.
        simulate_dedup(store_root, &mut objects);
    }
    let mut r = Report {
        objects: objects.len(),
        bytes: objects.iter().map(|o| o.bytes).sum(),
        ..Report::default()
    };
    let victims = select(objects, limits, now);
    r.removed = victims.len();
    r.removed_bytes = victims.iter().map(|o| o.bytes).sum();
    if dry_run {
        return Ok(r);
    }
    let tmp = store_root.join("tmp");
    fs::create_dir_all(&tmp)?;
    for o in &victims {
        // Rename first: a reader sees the whole object or none of it.
        let name = o.dir.file_name().unwrap().to_string_lossy().to_string();
        let doomed = tmp.join(format!("gc-{name}-{}", std::process::id()));
        if fs::rename(&o.dir, &doomed).is_ok() {
            let _ = fs::remove_dir_all(&doomed);
        }
    }
    r.blobs_removed = sweep_blobs(&store_root.join("blobs"));
    r.stale_manifests =
        prune_manifests(&store_root.join("manifests"), &store_root.join("objects"))?;
    // The size after this run: `auto` adds what was stored since.
    let _ = fs::write(
        store_root.join(LAST_RUN),
        (r.bytes - r.removed_bytes).to_string(),
    );
    Ok(r)
}

const LAST_RUN: &str = "gc-last-run";
/// Bytes of new blobs stored since the last run, one line per store write.
const INGESTED: &str = "ingested";
const LOCK: &str = "gc.lock";

/// Automatic GC after a background store write: once a day, and as soon as
/// the store (its size after the last run plus what was stored since) passes
/// the size limit. `OAKOIL_GC=off` disables it.
/// Returns the run's report and duration when it ran.
pub fn auto(store_root: &Path, added: u64) -> Option<(Report, f64)> {
    if std::env::var("OAKOIL_GC").is_ok_and(|v| v == "off") {
        return None;
    }
    if added > 0
        && let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(store_root.join(INGESTED))
    {
        use std::io::Write;
        let _ = writeln!(f, "{added}");
    }
    let limits = Limits::from_env();
    if !due(store_root, &limits, SystemTime::now()) {
        return None;
    }
    // One run at a time; a lock older than an hour was left by a crash.
    let lock = store_root.join(LOCK);
    let stale = fs::metadata(&lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > Duration::from_secs(3600));
    if stale {
        let _ = fs::remove_file(&lock);
    }
    if fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .is_ok()
    {
        let t0 = std::time::Instant::now();
        let r = run(store_root, &limits, false).ok();
        let _ = fs::remove_file(&lock);
        return r.map(|r| (r, t0.elapsed().as_secs_f64()));
    }
    None
}

/// The store's size as `auto` sees it: after the last run plus what was
/// stored since. `None` before the first run of this version.
pub fn size_estimate(store_root: &Path) -> Option<u64> {
    let after_last = fs::read_to_string(store_root.join(LAST_RUN))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(after_last + ingested(store_root))
}

fn ingested(store_root: &Path) -> u64 {
    fs::read_to_string(store_root.join(INGESTED))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .sum()
}

fn due(store_root: &Path, limits: &Limits, now: SystemTime) -> bool {
    let marker = store_root.join(LAST_RUN);
    let recent = fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        // A marker newer than `now` (a run since, or clock skew) is recent.
        .map(|t| now.duration_since(t).unwrap_or_default())
        .is_some_and(|age| age < Duration::from_secs(86_400));
    if !recent {
        return true;
    }
    // Versions before 0.4 left the marker empty: size unknown, run once.
    let Some(after_last) = fs::read_to_string(&marker)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return true;
    };
    after_last.saturating_add(ingested(store_root)) > limits.max_bytes
}

/// Objects stored before blobs existed: link their files to blobs once.
fn dedup_objects(store_root: &Path) -> io::Result<()> {
    let Ok(shards) = fs::read_dir(store_root.join("objects")) else {
        return Ok(());
    };
    for shard in shards.filter_map(Result::ok) {
        let Ok(rd) = fs::read_dir(shard.path()) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            let dir = e.path();
            if dir.is_dir() && !dir.join(DEDUP_MARK).exists() {
                // An object removed meanwhile (another gc) is fine to skip.
                let _ = dedup_object(store_root, &dir);
            }
        }
    }
    Ok(())
}

/// What `dedup_objects` would do to each object's size, without linking
/// anything: files of objects not deduplicated yet are hashed and counted as
/// links to their blob, sharing its bytes with every other link (as
/// `dir_bytes` counts them afterwards). Objects already deduplicated keep
/// their size, so a blob that gains links leaves them slightly overcounted.
fn simulate_dedup(store_root: &Path, objects: &mut [Object]) {
    struct File {
        obj: usize,
        hash: String,
        bytes: u64,
    }
    let mut files = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        if o.dir.join(DEDUP_MARK).exists() {
            continue;
        }
        let mut stack = vec![o.dir.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.filter_map(Result::ok) {
                let Ok(m) = e.metadata() else { continue };
                if m.is_dir() {
                    stack.push(e.path());
                } else if m.is_file() && m.nlink() == 1 && m.len() >= crate::store::BLOB_MIN {
                    let blob_len = |h: &str| {
                        fs::metadata(crate::store::blob_path(store_root, h)).map(|b| b.len())
                    };
                    if let Ok(hash) = crate::hashing::hash_file(&e.path())
                        // a blob of another size is left alone, as link_blob does
                        && blob_len(&hash).map_or(true, |l| l == m.len())
                    {
                        files.push(File {
                            obj: i,
                            hash,
                            bytes: m.blocks() * 512,
                        });
                    }
                }
            }
        }
    }
    // links per blob after dedup: the ones objects have now, plus the new
    let mut links: std::collections::HashMap<&str, u64> = Default::default();
    for f in &files {
        let now = fs::metadata(crate::store::blob_path(store_root, &f.hash))
            .map_or(0, |b| b.nlink().saturating_sub(1));
        *links.entry(&f.hash).or_insert(now) += 1;
    }
    for f in &files {
        let o = &mut objects[f.obj];
        o.bytes = o.bytes - f.bytes + f.bytes / links[f.hash.as_str()];
    }
}

/// Blobs no object links to any more.
fn sweep_blobs(blobs: &Path) -> usize {
    let mut removed = 0;
    let Ok(shards) = fs::read_dir(blobs) else {
        return 0;
    };
    for shard in shards.filter_map(Result::ok) {
        let Ok(rd) = fs::read_dir(shard.path()) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            if e.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1)
                && fs::remove_file(e.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// Leftovers of interrupted store writes and GC runs, older than a day.
fn clear_tmp(tmp: &Path, now: SystemTime) {
    let Ok(rd) = fs::read_dir(tmp) else { return };
    for e in rd.filter_map(Result::ok) {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > Duration::from_secs(86_400));
        if old {
            let p = e.path();
            let _ = fs::remove_dir_all(&p).or_else(|_| fs::remove_file(&p));
        }
    }
}

fn scan_objects(objects: &Path) -> io::Result<Vec<Object>> {
    let mut out = Vec::new();
    let Ok(shards) = fs::read_dir(objects) else {
        return Ok(out);
    };
    for shard in shards.filter_map(Result::ok) {
        let Ok(rd) = fs::read_dir(shard.path()) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            let stored = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let used = fs::metadata(dir.join(".last-use"))
                .and_then(|m| m.modified())
                .ok();
            out.push(Object {
                last_use: used.map_or(stored, |u| u.max(stored)),
                bytes: dir_bytes(&dir),
                dir,
            });
        }
    }
    Ok(out)
}

/// Manifest entries whose object is gone, and manifest dirs left empty.
fn prune_manifests(manifests: &Path, objects: &Path) -> io::Result<usize> {
    let mut live: HashSet<String> = HashSet::new();
    if let Ok(shards) = fs::read_dir(objects) {
        for s in shards.filter_map(Result::ok) {
            if let Ok(rd) = fs::read_dir(s.path()) {
                live.extend(
                    rd.filter_map(Result::ok)
                        .map(|e| e.file_name().to_string_lossy().to_string()),
                );
            }
        }
    }
    let mut removed = 0;
    let Ok(shards) = fs::read_dir(manifests) else {
        return Ok(0);
    };
    for shard in shards.filter_map(Result::ok) {
        let Ok(keys) = fs::read_dir(shard.path()) else {
            continue;
        };
        for key in keys.filter_map(Result::ok) {
            let Ok(entries) = fs::read_dir(key.path()) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(obj) = name.strip_suffix(".json")
                    && !obj.starts_with('.')
                    && !live.contains(obj)
                {
                    let _ = fs::remove_file(entry.path());
                    removed += 1;
                }
            }
            let _ = fs::remove_dir(key.path()); // only succeeds when empty
        }
    }
    Ok(removed)
}

fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                // A hard link to a blob: the blob's other links share it.
                Ok(m) if m.nlink() > 1 => total += m.blocks() * 512 / (m.nlink() - 1),
                Ok(m) => total += m.blocks() * 512,
                Err(_) => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(name: &str, days_ago: u64, gib: u64, now: SystemTime) -> Object {
        Object {
            dir: PathBuf::from(name),
            last_use: now - Duration::from_secs(days_ago * 86_400),
            bytes: gib << 30,
        }
    }

    #[test]
    fn age_then_size() {
        let now = SystemTime::now();
        let limits = Limits {
            max_age: Duration::from_secs(30 * 86_400),
            max_bytes: 10 << 30,
        };
        let objs = vec![
            obj("old", 40, 1, now), // past the age limit
            obj("a", 20, 6, now),   // oldest within age: goes to fit 10 GiB
            obj("b", 10, 6, now),   // kept
            obj("c", 1, 3, now),    // kept
        ];
        let names: Vec<String> = select(objs, &limits, now)
            .into_iter()
            .map(|o| o.dir.display().to_string())
            .collect();
        assert_eq!(names, vec!["old", "a"]);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("40G"), Some(40 << 30));
        assert_eq!(parse_size("512m"), Some(512 << 20));
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("x"), None);
    }

    #[test]
    fn size_triggers_before_a_day() {
        let root = std::env::temp_dir().join(format!("oil-gc-due-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let limits = Limits {
            max_age: Duration::from_secs(30 * 86_400),
            max_bytes: 10 << 30,
        };
        let now = SystemTime::now();
        assert!(due(&root, &limits, now), "never ran");
        fs::write(root.join(LAST_RUN), "").unwrap();
        assert!(due(&root, &limits, now), "size unknown (older version)");
        fs::write(root.join(LAST_RUN), (8u64 << 30).to_string()).unwrap();
        assert!(!due(&root, &limits, now));
        fs::write(
            root.join(INGESTED),
            format!("{}\n{}\n", 1u64 << 30, 1u64 << 30),
        )
        .unwrap();
        assert!(!due(&root, &limits, now), "exactly at the limit");
        fs::write(root.join(INGESTED), format!("{}\n", 3u64 << 30)).unwrap();
        assert!(due(&root, &limits, now), "over the limit");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_blobs_count_once() {
        let root = std::env::temp_dir().join(format!("oil-gc-share-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["objects/aa/aa1", "objects/aa/aa2", "blobs"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let f1 = root.join("objects/aa/aa1/libx.rlib");
        fs::write(&f1, vec![3u8; 1 << 20]).unwrap();
        fs::copy(&f1, root.join("objects/aa/aa2/libx.rlib")).unwrap();
        for o in ["aa1", "aa2"] {
            dedup_object(&root, &root.join("objects/aa").join(o)).unwrap();
        }
        let objs = scan_objects(&root.join("objects")).unwrap();
        let total: u64 = objs.iter().map(|o| o.bytes).sum();
        let one = fs::metadata(&f1).unwrap().blocks() * 512;
        assert!(total <= one + 64 * 1024, "{total} vs {one}");
        // Removing one object keeps the blob; removing both frees it.
        fs::remove_dir_all(root.join("objects/aa/aa1")).unwrap();
        assert_eq!(sweep_blobs(&root.join("blobs")), 0);
        fs::remove_dir_all(root.join("objects/aa/aa2")).unwrap();
        assert_eq!(sweep_blobs(&root.join("blobs")), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_counts_dedup() {
        let root = std::env::temp_dir().join(format!("oil-gc-dry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["objects/aa/aa1", "objects/aa/aa2", "blobs"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        // two copies of one file, not deduplicated yet: 2 MiB now, 1 MiB after
        let f1 = root.join("objects/aa/aa1/libx.rlib");
        fs::write(&f1, vec![5u8; 1 << 20]).unwrap();
        fs::copy(&f1, root.join("objects/aa/aa2/libx.rlib")).unwrap();
        let limits = Limits {
            max_age: Duration::from_secs(365 * 86_400),
            max_bytes: 3 << 19, // 1.5 MiB
        };
        let dry = run(&root, &limits, true).unwrap();
        assert_eq!(dry.removed, 0, "dry run must see the store after dedup");
        assert!(dry.bytes < 3 << 19, "{}", dry.bytes);
        assert!(
            !root.join("objects/aa/aa1").join(DEDUP_MARK).exists(),
            "dry run linked"
        );
        let real = run(&root, &limits, false).unwrap();
        assert_eq!(real.removed, dry.removed);
        let _ = fs::remove_dir_all(&root);
    }
}

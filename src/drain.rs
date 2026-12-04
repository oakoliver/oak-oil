// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! Store writes outside the build: the executor hands its queue to a
//! detached `cargo oil store-drain` running at background QoS (efficiency
//! cores on Apple Silicon) and returns. `cargo oil wait-store` waits for
//! running drains.

use crate::hashing::HashCache;
use crate::unit::{Ctx, PutJob};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize)]
struct Batch {
    target: PathBuf,
    jobs: Vec<PutJob>,
    /// A plan whose snapshots of Cargo state still need storing.
    #[serde(default)]
    plan: Option<PathBuf>,
    /// The checkout's root the jobs were keyed with.
    #[serde(default)]
    root: Option<PathBuf>,
}

fn spool_dir(target: &Path) -> PathBuf {
    target.join("oakoil").join("pending")
}

/// Wrapper mode: write this unit's queued store writes to the target's spool.
pub fn spool(ctx: &Ctx, key: &str) -> io::Result<()> {
    let jobs = ctx.take_puts();
    if jobs.is_empty() {
        return Ok(());
    }
    let dir = spool_dir(&ctx.target);
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".{key}.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&jobs)?)?;
    fs::rename(tmp, dir.join(format!("{key}.{}.json", std::process::id())))
}

/// After recording: store the spooled writes and the plan's snapshots,
/// in the background unless OAKOIL_SYNC_STORE is set.
pub fn after_record(target: &Path, plan: &Path) -> io::Result<()> {
    let mut jobs = Vec::new();
    if let Ok(rd) = fs::read_dir(spool_dir(target)) {
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json")
                && let Ok(v) = fs::read(&p)
                    .map_err(drop)
                    .and_then(|b| serde_json::from_slice::<Vec<PutJob>>(&b).map_err(drop))
            {
                jobs.extend(v);
                let _ = fs::remove_file(&p);
            }
        }
    }
    let batch = Batch {
        target: target.to_path_buf(),
        jobs,
        plan: Some(plan.to_path_buf()),
        root: crate::store::portable_root().map(PathBuf::from),
    };
    if std::env::var_os("OAKOIL_SYNC_STORE").is_some() {
        return process(batch);
    }
    let store = crate::store::Store::open()?;
    launch(store.root(), &batch)
}

fn drains_dir(store_root: &Path) -> PathBuf {
    store_root.join("drains")
}

pub fn spawn(ctx: &Ctx) -> io::Result<()> {
    let jobs = ctx.take_puts();
    if jobs.is_empty() {
        return Ok(());
    }
    launch(
        ctx.store.root(),
        &Batch {
            target: ctx.target.clone(),
            jobs,
            plan: None,
            root: crate::store::portable_root().map(PathBuf::from),
        },
    )
}

fn launch(store_root: &Path, batch: &Batch) -> io::Result<()> {
    let dir = drains_dir(store_root);
    fs::create_dir_all(&dir)?;
    let file = dir.join(format!("batch-{}.json", std::process::id()));
    fs::write(&file, serde_json::to_vec(batch)?)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("store-drain")
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid in the child before exec only detaches it from our
    // session and process group; it touches no shared state.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(())
}

/// `cargo oil store-drain <batch>`: store every job of the batch.
pub fn run(batch_file: &Path) -> io::Result<()> {
    background_qos();
    let batch: Batch = serde_json::from_slice(&fs::read(batch_file)?)?;
    let store_root = crate::store::Store::open()?.root().to_path_buf();
    let marker = drains_dir(&store_root).join(format!("{}.pid", std::process::id()));
    fs::write(&marker, b"")?;
    let _ = fs::remove_file(batch_file);
    let result = process(batch);
    let _ = fs::remove_file(marker);
    result
}

fn process(batch: Batch) -> io::Result<()> {
    let t0 = Instant::now();
    let u0 = crate::stats::Usage::now();
    crate::store::init_checkout_root(batch.root.as_deref());
    let ctx = Ctx::new(batch.target, HashCache::default())?;
    let jobs = std::thread::available_parallelism().map_or(4, |n| n.get() / 2);
    let n_jobs = batch.jobs.len();
    ctx.run_puts(batch.jobs, jobs);
    if let Some(plan_file) = batch.plan
        && let Some(mut plan) = crate::plan::load(&plan_file)
    {
        plan.fill_snapshots(&ctx.store, &ctx.hc)?;
        plan.save(&plan_file)?;
    }
    let store_s = t0.elapsed().as_secs_f64();
    let gc = crate::gc::auto(ctx.store.root(), ctx.store.added());
    crate::stats::append(
        &ctx.target,
        "store",
        serde_json::json!({
            "jobs": n_jobs,
            "copied_bytes": ctx.store.copied(),
            "new_blob_bytes": ctx.store.added(),
            "store_s": crate::stats::round3(store_s),
            "gc": gc.map(|(r, secs)| serde_json::json!({
                "secs": crate::stats::round3(secs),
                "bytes_before": r.bytes,
                "removed_objects": r.removed,
                "removed_bytes": r.removed_bytes,
                "removed_blobs": r.blobs_removed,
            })),
            "store_bytes_est": crate::gc::size_estimate(ctx.store.root()),
            "wall_s": crate::stats::round3(t0.elapsed().as_secs_f64()),
            "usage": crate::stats::Usage::since(&u0).json(),
        }),
    );
    Ok(())
}

/// Waits until no drain is running; returns how long it waited.
pub fn wait(store_root: &Path) -> Duration {
    let t0 = Instant::now();
    let dir = drains_dir(store_root);
    loop {
        let busy = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("batch-") {
                    return true;
                }
                let pid: i32 = name.trim_end_matches(".pid").parse().unwrap_or(0);
                // SAFETY: signal 0 only checks that the process exists.
                pid > 0 && unsafe { libc::kill(pid, 0) } == 0
            });
        if !busy {
            return t0.elapsed();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// This thread yields to compiles: on Apple Silicon, background QoS runs it
/// on the efficiency cores; on Linux, lowest CPU and idle IO priority.
pub fn background_qos() {
    #[cfg(target_os = "macos")]
    // SAFETY: sets the calling thread's own QoS class; no pointers involved.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: plain syscalls on the calling process; no pointers involved.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3;
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0,
            IOPRIO_CLASS_IDLE << 13,
        );
    }
}

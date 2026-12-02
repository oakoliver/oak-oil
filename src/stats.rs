// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)

//! What a build cost: one JSON line per `cargo oil build`/`test` and per
//! background store write, appended to `<target>/oakoil/stats.jsonl`
//! (`OAKOIL_STATS=off` disables it). `lab/compare.py` reads it.
//!
//! CPU and disk IO come from the kernel's own accounting:
//! - this process: CPU time, and bytes read from and written to disk
//!   (macOS `proc_pid_rusage`, Linux `/proc/self/io`);
//! - its waited-for children (rustc, or Cargo and the rustc processes it
//!   ran): CPU time and block IO operations (`getrusage(RUSAGE_CHILDREN)`).
//!   Bytes are not available for children on macOS.

use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub cpu_s: f64,
    pub disk_read: u64,
    pub disk_written: u64,
    pub children_cpu_s: f64,
    pub children_blocks_in: u64,
    pub children_blocks_out: u64,
}

impl Usage {
    pub fn now() -> Usage {
        let mut u = Usage::default();
        // SAFETY: getrusage fills the struct it is given; no other memory.
        unsafe {
            let mut r: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_SELF, &mut r) == 0 {
                u.cpu_s = secs(r.ru_utime) + secs(r.ru_stime);
            }
            let mut c: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_CHILDREN, &mut c) == 0 {
                u.children_cpu_s = secs(c.ru_utime) + secs(c.ru_stime);
                u.children_blocks_in = c.ru_inblock as u64;
                u.children_blocks_out = c.ru_oublock as u64;
            }
        }
        (u.disk_read, u.disk_written) = self_disk_io();
        u
    }

    /// What happened between `earlier` and now.
    pub fn since(earlier: &Usage) -> Usage {
        let n = Usage::now();
        Usage {
            cpu_s: n.cpu_s - earlier.cpu_s,
            disk_read: n.disk_read.saturating_sub(earlier.disk_read),
            disk_written: n.disk_written.saturating_sub(earlier.disk_written),
            children_cpu_s: n.children_cpu_s - earlier.children_cpu_s,
            children_blocks_in: n
                .children_blocks_in
                .saturating_sub(earlier.children_blocks_in),
            children_blocks_out: n
                .children_blocks_out
                .saturating_sub(earlier.children_blocks_out),
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "cpu_s": round3(self.cpu_s),
            "disk_read": self.disk_read,
            "disk_written": self.disk_written,
            "children_cpu_s": round3(self.children_cpu_s),
            "children_blocks_in": self.children_blocks_in,
            "children_blocks_out": self.children_blocks_out,
        })
    }
}

fn secs(t: libc::timeval) -> f64 {
    t.tv_sec as f64 + t.tv_usec as f64 / 1e6
}

pub fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

#[cfg(target_os = "macos")]
fn self_disk_io() -> (u64, u64) {
    // SAFETY: proc_pid_rusage writes one rusage_info_v4 into the buffer we
    // own, sized for that flavor.
    unsafe {
        let mut ri: libc::rusage_info_v4 = std::mem::zeroed();
        let rc = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            &mut ri as *mut _ as *mut libc::rusage_info_t,
        );
        if rc == 0 {
            (ri.ri_diskio_bytesread, ri.ri_diskio_byteswritten)
        } else {
            (0, 0)
        }
    }
}

#[cfg(target_os = "linux")]
fn self_disk_io() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    };
    (field("read_bytes:"), field("write_bytes:"))
}

/// Append one record (with `kind`, time and version added) to the target's
/// stats file. Errors are ignored: stats never fail a build.
pub fn append(target: &Path, kind: &str, mut v: Value) {
    if std::env::var("OAKOIL_STATS").is_ok_and(|s| s == "off") {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    if let Some(m) = v.as_object_mut() {
        m.insert("kind".into(), kind.into());
        m.insert("ts".into(), json!(round3(ts)));
        m.insert("oil".into(), env!("CARGO_PKG_VERSION").into());
    }
    let dir = target.join("oakoil");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("stats.jsonl"))
    {
        // One write per line: lines from concurrent processes do not mix.
        let _ = f.write_all(format!("{v}\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_counts_own_work() {
        let u0 = Usage::now();
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        let d = Usage::since(&u0);
        assert!(d.cpu_s > 0.0, "{d:?}");
    }

    #[test]
    fn appends_lines() {
        let t = std::env::temp_dir().join(format!("oil-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        append(&t, "build", json!({"wall_s": 1.5}));
        append(&t, "store", json!({"secs": 0.2}));
        let text = std::fs::read_to_string(t.join("oakoil/stats.jsonl")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "build");
        assert_eq!(lines[1]["secs"], 0.2);
        let _ = std::fs::remove_dir_all(&t);
    }
}

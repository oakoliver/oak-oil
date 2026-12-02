#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
# Copyright (c) 2026 Antonio Carlos Carvalho de Oliveira (Oak Oliver)
"""Before/after on real workspaces: speed, store size, disk use and IO.

For each project and tool (stock Cargo, or a cargo-oil binary), on fresh
copies of the project at three paths (A, B, C: a checkout and two more
worktrees) with an empty store:

  1 A cold build             5 A rm -rf target, build
  2 A no-change build        6 A stock `cargo build` after it (oil tools):
  3 A edit + build               units Cargo still recompiles
  4 A revert + build         7 B cold build   8 C cold build

Per step: wall time; CPU of the processes the step waited for (Cargo,
rustc, Oak Oil); for Oak Oil, the background store writes after it (time,
CPU, bytes) from `target/oakoil/stats.jsonl`; and the bytes the machine's
disks read and wrote during the step and its store writes (all processes:
run on a quiet machine). At the end: disk use of the three target dirs and
the store (`du`, hard links once, clones in full) and the change in free
disk space (clones once).

  compare.py run --out DIR --project NAME=SRC:EDIT_FILE [--project ...]
                 --tool stock --tool NAME=PATH_TO_CARGO_OIL [--tool ...]
                 [--reps N] [--work DIR] [--exclude PATTERN]...
                 [--link NAME=REL:PATH]...

--reps runs every tool N times, the tool order rotating each time; the
report gives medians. --link makes REL (relative to the dir holding the
copies) a symlink to PATH, for path dependencies outside the project.
  compare.py report DIR        markdown tables from DIR/results.json

Tools run one after another, each on its own copies and store, deleted
afterwards. Projects are named by NAME only in the results.
"""

import argparse
import json
import os
import re
import resource
import shutil
import subprocess
import sys
import time
from pathlib import Path

EDIT_MARK = "\n// oak-oil compare: edit\n"


def disk_bytes():
    """Bytes read and written by every disk since boot (macOS ioreg, Linux
    /proc/diskstats)."""
    if sys.platform == "darwin":
        out = subprocess.run(
            ["ioreg", "-c", "IOBlockStorageDriver", "-r", "-w0", "-d", "1"],
            capture_output=True,
            text=True,
        ).stdout
        r = sum(int(x) for x in re.findall(r'"Bytes \(Read\)"=(\d+)', out))
        w = sum(int(x) for x in re.findall(r'"Bytes \(Write\)"=(\d+)', out))
        return r, w
    r = w = 0
    for line in Path("/proc/diskstats").read_text().splitlines():
        f = line.split()
        if re.fullmatch(r"(sd[a-z]+|nvme\d+n\d+|vd[a-z]+)", f[2]):
            r += int(f[5]) * 512
            w += int(f[9]) * 512
    return r, w


def free_bytes(path):
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def du_bytes(*paths):
    paths = [str(p) for p in paths if Path(p).exists()]
    if not paths:
        return 0
    out = subprocess.run(["du", "-sk", "-c", *paths], capture_output=True, text=True).stdout
    return int(out.strip().splitlines()[-1].split()[0]) * 1024


def children_cpu():
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def stats_lines(target):
    f = Path(target) / "oakoil" / "stats.jsonl"
    if not f.exists():
        return []
    return [json.loads(l) for l in f.read_text().splitlines() if l.strip()]


def copy_project(src, dst, excludes):
    shutil.rmtree(dst, ignore_errors=True)
    cmd = ["rsync", "-a", "--exclude=/target"]
    for e in excludes:
        cmd.append(f"--exclude={e}" if not e.startswith("+") else f"--include={e[1:]}")
    subprocess.run(cmd + [f"{src}/", f"{dst}/"], check=True)


class Runner:
    def __init__(self, tool, oil, store, log):
        self.tool, self.oil, self.store, self.log = tool, oil, store, log
        self.env = dict(os.environ, OAKOIL_HOME=str(store))
        self.env.pop("CARGO_TARGET_DIR", None)

    def cmd(self, stock=False):
        if stock or self.oil is None:
            # units Cargo compiled, from its JSON messages (not packages)
            return ["cargo", "build", "--message-format=json-render-diagnostics"]
        return [str(self.oil), "build"]

    def step(self, name, cwd, stock=False):
        target = Path(cwd) / "target"
        n_stats = len(stats_lines(target))
        d0, c0, t0 = disk_bytes(), children_cpu(), time.monotonic()
        p = subprocess.run(self.cmd(stock), cwd=cwd, env=self.env, capture_output=True, text=True)
        wall = time.monotonic() - t0
        cpu = children_cpu() - c0
        with open(self.log, "a") as f:
            f.write(f"\n### {self.tool} {name} ({wall:.2f}s, exit {p.returncode})\n{p.stderr[-4000:]}\n")
        if p.returncode != 0:
            raise RuntimeError(f"{self.tool} {name} failed: {p.stderr[-2000:]}")
        r = {"step": name, "wall_s": round(wall, 3), "cpu_s": round(cpu, 3)}
        if stock or self.oil is None:
            units = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
            arts = [u for u in units if u.get("reason") == "compiler-artifact"]
            r["compiled"] = sum(1 for u in arts if not u.get("fresh"))
            r["fresh"] = sum(1 for u in arts if u.get("fresh"))
        else:
            # Oak Oil's summary line, the same in every version
            m = re.search(r"(\d+) fresh, (\d+) from store, (\d+) compiled", p.stderr)
            if m:
                r.update(mode="exec", fresh=int(m[1]), hit=int(m[2]), compiled=int(m[3]))
            m = re.search(r"rustc calls: (\d+) from store, (\d+) compiled, (\d+) fresh", p.stderr)
            if m:
                r.update(mode="record", hit=int(m[1]), compiled=int(m[2]), fresh=int(m[3]))
        if self.oil is not None and not stock:
            t1 = time.monotonic()
            subprocess.run([str(self.oil), "wait-store"], cwd=cwd, env=self.env, capture_output=True)
            r["store_wait_s"] = round(time.monotonic() - t1, 3)
            new = stats_lines(target)[n_stats:]
            builds = [s for s in new if s.get("kind") == "build"]
            stores = [s for s in new if s.get("kind") == "store"]
            if builds:
                b = builds[-1]
                r.update(reason=b.get("reason"), restored_bytes=b.get("restored_bytes"))
            if stores:
                r["store"] = {
                    "wall_s": round(sum(s["wall_s"] for s in stores), 3),
                    "cpu_s": round(
                        sum(s["usage"]["cpu_s"] + s["usage"]["children_cpu_s"] for s in stores), 3
                    ),
                    "copied_bytes": sum(s.get("copied_bytes", 0) for s in stores),
                    "new_blob_bytes": sum(s.get("new_blob_bytes", 0) for s in stores),
                    "gc": [s["gc"] for s in stores if s.get("gc")],
                }
            elif self.oil is not None:
                # versions without stats: the store's growth over the step
                r["store_du"] = du_bytes(self.store)
        d1 = disk_bytes()
        r["disk_read"] = d1[0] - d0[0]
        r["disk_written"] = d1[1] - d0[1]
        print(
            f"  {self.tool:10} {name:28} {wall:8.2f}s  cpu {cpu:8.1f}s"
            f"  compiled {r.get('compiled')} hit {r.get('hit', '-')} {r.get('mode', '')}",
            flush=True,
        )
        return r


def run_tool(project, src, edit_file, tool, oil, work, excludes, links, log):
    root = work / project / tool
    shutil.rmtree(root, ignore_errors=True)
    root.mkdir(parents=True)
    for rel, path in links:
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).symlink_to(path)
    store = root / "store"
    a, b, c = root / "A", root / "B", root / "C"
    for d in (a, b, c):
        copy_project(src, d, excludes)
    free0 = free_bytes(root)
    run = Runner(tool, oil, store, log)
    steps = []
    edit = a / edit_file
    orig = edit.read_text()
    try:
        steps.append(run.step("1 A cold build", a))
        steps.append(run.step("2 A no-change build", a))
        edit.write_text(orig + EDIT_MARK)
        steps.append(run.step("3 A edit + build", a))
        edit.write_text(orig)
        steps.append(run.step("4 A revert + build", a))
        shutil.rmtree(a / "target")
        steps.append(run.step("5 A rm -rf target, build", a))
        if oil is not None:
            steps.append(run.step("6 A stock cargo after it", a, stock=True))
        steps.append(run.step("7 B cold build", b))
        steps.append(run.step("8 C cold build", c))
    finally:
        edit.write_text(orig)
    disk = {
        "targets_du": du_bytes(a / "target", b / "target", c / "target"),
        "store_du": du_bytes(store),
        "all_du": du_bytes(a / "target", b / "target", c / "target", store),
        "free_space_used": free0 - free_bytes(root),
    }
    if store.exists():
        objs = store / "objects"
        disk["store_objects"] = sum(1 for s in objs.iterdir() for _ in s.iterdir()) if objs.exists() else 0
    shutil.rmtree(root, ignore_errors=True)
    return {"steps": steps, "disk": disk}


def cmd_run(args):
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    work = Path(args.work or out / "work")
    res_file = out / "results.json"
    results = json.loads(res_file.read_text()) if res_file.exists() else {}
    rustc = subprocess.run(["rustc", "-V"], capture_output=True, text=True).stdout.strip()
    results.setdefault("_meta", {})["rustc"] = rustc
    tools = []
    for t in args.tool:
        name, _, path = t.partition("=")
        tools.append((name, Path(path).resolve() if path else None))
    links = []
    for l in args.link:
        name, _, rest = l.partition("=")
        rel, _, path = rest.partition(":")
        links.append((name, rel, Path(path)))
    for p in args.project:
        name, _, rest = p.partition("=")
        src, _, edit_file = rest.rpartition(":")
        mine = [(r, path) for n, r, path in links if n == name]
        print(f"== {name}", flush=True)
        for rep in range(args.reps):
            k = rep % len(tools)
            for tool, oil in tools[k:] + tools[:k]:
                done = results.get(name, {}).get(tool, {}).get("reps", [])
                if len(done) > rep:
                    continue
                print(f" rep {rep + 1}", flush=True)
                try:
                    r = run_tool(name, Path(src), edit_file, tool, oil, work, args.exclude,
                                 mine, out / f"{name}.log")
                except RuntimeError as e:
                    print(f"  {tool}: {e}", flush=True)
                    r = {"error": str(e)[:2000]}
                results.setdefault(name, {}).setdefault(tool, {"reps": []})["reps"].append(r)
                res_file.write_text(json.dumps(results, indent=1))
    print(f"results: {res_file}")


def gib(b):
    return f"{b / 2**30:.2f}"


def med(xs):
    xs = sorted(xs)
    if not xs:
        return 0
    n = len(xs)
    return xs[n // 2] if n % 2 else (xs[n // 2 - 1] + xs[n // 2]) / 2


def cmd_report(args):
    results = json.loads((Path(args.dir) / "results.json").read_text())
    meta = results.pop("_meta", {})
    print(f"Toolchain: {meta.get('rustc', '?')}\n")
    for project, by_tool in results.items():
        ok = {t: [r for r in v["reps"] if "steps" in r] for t, v in by_tool.items()}
        tools = [t for t in by_tool if ok[t]]
        reps = min((len(ok[t]) for t in tools), default=0)
        print(f"### {project} (median of {reps})\n")
        for t, v in by_tool.items():
            for r in v["reps"]:
                if "error" in r:
                    print(f"- {t}: a run failed: {r['error'][:300]}\n")
        if not tools:
            continue
        names = []
        for t in tools:
            for s in ok[t][0]["steps"]:
                if s["step"] not in names:
                    names.append(s["step"])

        def step(t, n, field):
            vals = [s[field] for r in ok[t] for s in r["steps"] if s["step"] == n and s.get(field) is not None]
            return med(vals) if vals else None

        print("| Step | " + " | ".join(f"{t} (s)" for t in tools) + " | "
              + " | ".join(f"{t} compiled" for t in tools) + " |")
        print("|" + " --- |" * (1 + 2 * len(tools)))
        for n in names:
            walls = [step(t, n, "wall_s") for t in tools]
            comp = [step(t, n, "compiled") for t in tools]
            print("| " + " | ".join([n] + [f"{w:.2f}" if w is not None else "" for w in walls]
                                    + [f"{c:.0f}" if c is not None else "" for c in comp]) + " |")
        print()

        def total(t, f):
            return med([sum(f(s) for s in r["steps"]) for r in ok[t]])

        def disk(t, k):
            return med([r["disk"].get(k, 0) for r in ok[t]])

        rows = [
            ("Wall, all steps (s)", lambda t: f"{total(t, lambda s: s['wall_s']):.1f}"),
            ("Background store writes (s)", lambda t: f"{total(t, lambda s: s.get('store_wait_s', 0)):.1f}"
             if t != "stock" else "–"),
            ("CPU, builds (s)", lambda t: f"{total(t, lambda s: s['cpu_s']):.0f}"),
            # Versions without stats.jsonl (before 0.4) report no store CPU.
            ("CPU, store writes (s)", lambda t: f"{total(t, lambda s: s.get('store', {}).get('cpu_s', 0)):.0f}"
             if any(s.get("store") for r in ok[t] for s in r["steps"]) else "–"),
            ("Disk read (GiB)", lambda t: gib(total(t, lambda s: s['disk_read']))),
            ("Disk written (GiB)", lambda t: gib(total(t, lambda s: s['disk_written']))),
            ("Target dirs A+B+C (GiB, du)", lambda t: gib(disk(t, "targets_du"))),
            ("Store (GiB, du)", lambda t: gib(disk(t, "store_du"))),
            ("Targets + store (GiB, du)", lambda t: gib(disk(t, "all_du"))),
            ("Free space used (GiB)", lambda t: gib(disk(t, "free_space_used"))),
        ]
        print("| Totals | " + " | ".join(tools) + " |")
        print("|" + " --- |" * (1 + len(tools)))
        for label, f in rows:
            print(f"| {label} | " + " | ".join(f(t) for t in tools) + " |")
        print()


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--out", required=True)
    r.add_argument("--work")
    r.add_argument("--project", action="append", required=True)
    r.add_argument("--tool", action="append", required=True)
    r.add_argument("--reps", type=int, default=1)
    r.add_argument("--link", action="append", default=[])
    r.add_argument("--exclude", action="append", default=[],
                   help="rsync pattern to leave out of the copies; +PATTERN includes")
    rp = sub.add_parser("report")
    rp.add_argument("dir")
    a = ap.parse_args()
    cmd_run(a) if a.cmd == "run" else cmd_report(a)


if __name__ == "__main__":
    main()

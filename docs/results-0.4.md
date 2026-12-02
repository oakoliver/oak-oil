# 0.4 against 0.3.2 and stock Cargo, December 2026

Three of our largest projects, each built by stock Cargo, Oak Oil 0.3.2 and
Oak Oil 0.4, three times, the order of the tools rotating per rep. Every run
starts from fresh copies of the project (A, B, C: three checkouts of the same
source at different paths) and, for Oak Oil, an empty store.

- Apple M5 Max (18 cores, 128 GiB), macOS 27.0.1, APFS, Rust 1.100.0.
- P1: a game, 430 units. P2: 165 units. P3: 233 units.
- Steps: 1 cold build of A; 2 build again; 3 edit a library many crates
  depend on, build; 4 revert, build; 5 `rm -rf target`, build; 6 stock
  Cargo on the result (it must compile nothing); 7, 8 cold builds of B and C.
- "Disk read/written" is the whole machine's disk traffic during each step
  and its background store write (`ioreg`), so it includes other processes.
  The machine was not idle (other jobs ran throughout), so single times move
  by about 10%; the tables are medians.
- "Free space used" is the drop in free disk space over all steps. `du`
  counts an APFS clone in full in every place it appears; free space counts
  its blocks once.
- Reproduce: `lab/compare.py run --reps 3 --tool stock --tool 0.3.2=PATH
  --tool 0.4=PATH --project NAME=DIR:EDIT_FILE`, then `lab/compare.py report`.

Toolchain: rustc 1.100.0 (0ef1bc386 2026-11-09)

### P1 (median of 3)

| Step | stock (s) | 0.3.2 (s) | 0.4 (s) | stock compiled | 0.3.2 compiled | 0.4 compiled |
| --- | --- | --- | --- | --- | --- | --- |
| 1 A cold build | 146.38 | 147.29 | 150.74 | 430 | 427 | 430 |
| 2 A no-change build | 0.48 | 0.23 | 0.23 | 0 | 0 | 0 |
| 3 A edit + build | 2.35 | 2.01 | 1.92 | 2 | 2 | 2 |
| 4 A revert + build | 1.95 | 0.19 | 0.23 | 2 | 0 | 0 |
| 5 A rm -rf target, build | 155.41 | 2.22 | 2.72 | 430 | 2 | 2 |
| 7 B cold build | 149.42 | 127.28 | 127.42 | 430 | 225 | 228 |
| 8 C cold build | 147.89 | 117.05 | 129.56 | 430 | 225 | 227 |
| 6 A stock cargo after it |  | 0.19 | 0.21 |  | 0 | 0 |

| Totals | stock | 0.3.2 | 0.4 |
| --- | --- | --- | --- |
| Wall, all steps (s) | 602.9 | 396.5 | 413.8 |
| Background store writes (s) | – | 32.5 | 36.9 |
| CPU, builds (s) | 7219 | 4868 | 4918 |
| CPU, store writes (s) | – | – | 28 |
| Disk read (GiB) | 15.37 | 19.67 | 18.31 |
| Disk written (GiB) | 38.48 | 27.37 | 25.07 |
| Target dirs A+B+C (GiB, du) | 21.13 | 20.40 | 20.40 |
| Store (GiB, du) | 0.00 | 18.63 | 13.67 |
| Targets + store (GiB, du) | 21.13 | 39.03 | 34.07 |
| Free space used (GiB) | 20.69 | 18.89 | 18.92 |

### P2 (median of 3)

| Step | stock (s) | 0.3.2 (s) | 0.4 (s) | stock compiled | 0.3.2 compiled | 0.4 compiled |
| --- | --- | --- | --- | --- | --- | --- |
| 1 A cold build | 21.29 | 22.86 | 22.95 | 166 | 166 | 165 |
| 2 A no-change build | 0.12 | 0.20 | 0.20 | 0 | 0 | 0 |
| 3 A edit + build | 2.78 | 1.42 | 1.37 | 40 | 2 | 2 |
| 4 A revert + build | 2.78 | 0.21 | 0.21 | 40 | 0 | 0 |
| 5 A rm -rf target, build | 21.98 | 1.60 | 1.64 | 166 | 1 | 2 |
| 7 B cold build | 21.53 | 22.85 | 21.03 | 166 | 99 | 98 |
| 8 C cold build | 21.55 | 22.46 | 21.25 | 166 | 99 | 100 |
| 6 A stock cargo after it |  | 0.12 | 0.12 |  | 0 | 0 |

| Totals | stock | 0.3.2 | 0.4 |
| --- | --- | --- | --- |
| Wall, all steps (s) | 92.4 | 71.6 | 68.5 |
| Background store writes (s) | – | 16.6 | 23.6 |
| CPU, builds (s) | 793 | 571 | 557 |
| CPU, store writes (s) | – | – | 22 |
| Disk read (GiB) | 0.54 | 2.92 | 0.99 |
| Disk written (GiB) | 12.00 | 8.88 | 8.16 |
| Target dirs A+B+C (GiB, du) | 8.62 | 7.96 | 7.95 |
| Store (GiB, du) | 0.00 | 4.71 | 4.35 |
| Targets + store (GiB, du) | 8.62 | 12.67 | 12.31 |
| Free space used (GiB) | 6.69 | 6.09 | 6.07 |

### P3 (median of 3)

| Step | stock (s) | 0.3.2 (s) | 0.4 (s) | stock compiled | 0.3.2 compiled | 0.4 compiled |
| --- | --- | --- | --- | --- | --- | --- |
| 1 A cold build | 51.72 | 52.68 | 51.50 | 233 | 231 | 231 |
| 2 A no-change build | 0.28 | 0.21 | 0.22 | 0 | 0 | 0 |
| 3 A edit + build | 9.43 | 2.31 | 2.48 | 27 | 7 | 7 |
| 4 A revert + build | 8.13 | 0.22 | 0.25 | 27 | 0 | 0 |
| 5 A rm -rf target, build | 51.05 | 6.14 | 6.23 | 233 | 2 | 2 |
| 7 B cold build | 50.71 | 49.96 | 48.55 | 233 | 125 | 126 |
| 8 C cold build | 52.63 | 48.61 | 49.21 | 233 | 125 | 126 |
| 6 A stock cargo after it |  | 0.14 | 0.15 |  | 0 | 0 |

| Totals | stock | 0.3.2 | 0.4 |
| --- | --- | --- | --- |
| Wall, all steps (s) | 224.7 | 162.5 | 158.6 |
| Background store writes (s) | – | 27.7 | 34.1 |
| CPU, builds (s) | 1050 | 707 | 699 |
| CPU, store writes (s) | – | – | 27 |
| Disk read (GiB) | 16.79 | 11.98 | 12.32 |
| Disk written (GiB) | 35.03 | 16.70 | 17.75 |
| Target dirs A+B+C (GiB, du) | 17.01 | 15.72 | 15.72 |
| Store (GiB, du) | 0.00 | 9.07 | 8.40 |
| Targets + store (GiB, du) | 17.01 | 24.79 | 24.12 |
| Free space used (GiB) | 13.95 | 11.96 | 11.62 |

## Reading it

- **Store size.** 0.4 keeps identical files once: the store is 26% smaller
  on P1, 8% on P2 and 7% on P3. In this test every project lives at three
  paths and is built once at each, so most stored files differ by their
  embedded paths and little is shared. A store that has lived for months
  shares more: converting a real 92.6 GiB store gave 60.3 GiB.
- **Free disk space** is the same for 0.3.2 and 0.4 (both 9–17% below
  stock). On APFS the store's copies are clones that share blocks with the
  target dirs, so dedup frees blocks only once those target dirs are gone.
- **Build speed** is the same for 0.3.2 and 0.4. Against stock: all steps
  together 22–34% less time; revert 8–37× faster, `rm -rf target` 8–70×,
  edit 1.2–4.1×; a second and third checkout up to 1.26× on P1 and within
  noise on P2 and P3, where over half the units still compile: crates with
  build scripts, proc-macros and workspace crates are kept per project.
- **CPU and disk writes.** Across all steps, counting its store writes,
  Oak Oil spends 27–33% less CPU than stock and the machine writes 29–52%
  less to disk.
- **Store writes cost more in 0.4**: 13–42% more time than 0.3.2 (36.9 s vs
  32.5 s on P1, 24 s vs 17 s on P2, 34 s vs 28 s on P3, over all steps). They
  run in the background after the build, which does not wait for them.

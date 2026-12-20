# exs2sfz

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](https://github.com/the-shop/mitnc/blob/main/LICENSE)

**English** | [简体中文](README.zh-CN.md)

Convert **Logic Pro EXS24 / Sampler instruments (`.exs`) to SFZ**, and transcode the samples to **FLAC** in bulk.

A rewrite aimed at the pain points of [convertWithMoss](https://github.com/git-moss/convertWithMoss):

| Problem | convertWithMoss | exs2sfz |
| --- | --- | --- |
| Speed | Users report only 300–400 MB converted overnight | **14 instruments / 169 MB in 4.8 s** with the libFLAC backend (measured on a 4-core x86 box; an M2 Max is faster) |
| New formats | Older versions abort with `Unknown EXS block type: 7/8/10/11` | Skipped safely by block length; unknown blocks never change the result |
| Batch | GUI, one instrument at a time | Pass a directory, `.exs` files are found recursively, samples located automatically, converted in parallel |
| Multiple groups on one key | No special handling, they play on top of each other | Automatic `seq_length` / `seq_position` round-robin |
| Sample paths | Relies on absolute macOS paths | Multi-root index + six-stage matching (including type 11 bookmarks) + Unicode normalization |
| Advanced parameters | Mostly regions and loops | Envelopes / filter / pitch bend / polyphony / group offsets written into `<global>` / `<group>` |
| When it hangs | Just sits there | After 15 s without progress it prints *which instrument*, *which step*, and whether it is waiting on memory, on disk, or actually computing (see 11.2) |

---

## 1. Using it on macOS (Apple silicon)

```bash
# 1) Install libFLAC — this is the speed-critical part, see section 5
brew install flac

# 2) Build
cargo build --release          # binary at target/release/exs2sfz

# 3) Check the backends
./target/release/exs2sfz --backends x
# libflac  : 可用（最快）
# cli      : 可用（/opt/homebrew/bin/flac）
# builtin  : 始终可用（纯 Rust 兜底）
# 当前选用 : libflac
```

(The backend report is printed in Chinese; `--backends` alone lists availability without converting anything.)

macOS-specific handling:

| Item | What we do |
| --- | --- |
| libFLAC loading | `dlopen` tries `libFLAC.14/12.dylib`, `/opt/homebrew/lib/`, `/usr/local/lib/` in turn — no hard-coded path, no `DYLD_LIBRARY_PATH` needed |
| Thread QoS | Worker threads are raised to `QOS_CLASS_USER_INITIATED` at startup. Under the default QoS macOS pushes background threads onto efficiency cores and downclocks them; measured throughput differs by more than 20% |
| Filename Unicode | macOS returns NFD (`e` + combining accent), EXS files usually store NFC. Both the index and the lookups normalize to NFC, otherwise accented sample names never match |
| Filesystem case | Comparisons are lowercased, matching APFS's default case-insensitive behavior and the source library |
| Thread count | Defaults to `available_parallelism()` (M2 Max = 12); performance and efficiency cores together give the highest total throughput |
| Logic 12 library | `~/Music/Logic Pro Library.bundle` and the other standard locations are added to the sample roots automatically (see 7.5) |

> Apple silicon has **no** dedicated ALAC decoding hardware (that block is for H.264/HEVC video), so decoding runs on the CPU with NEON.
> That is why this project does not add an AudioToolbox/CoreAudio FFI layer: the hand-written parallel ALAC decoder already runs at **1350× realtime**
> (719 s of audio decoded in 0.53 s) and accounts for under 15% of total runtime — switching to a system API would not pay for the cross-platform
> maintenance cost. The part actually worth accelerating is **encoding**, see section 5.

## 2. Building

```bash
cargo build --release
cargo test --release           # end-to-end tests (synthetic EXS -> SFZ + FLAC, including the macOS NFD name case)
```

The only runtime dependency is the optional `flac` binary (used by the libflac / cli backends). Everything works without it — it falls back to the built-in pure-Rust encoder.

## 3. Usage

```bash
# Single instrument
./target/release/exs2sfz "/path/Sampler/Drums & Percussion/Conga Bright Performance.exs" -o sfz_out

# Batch: point at a directory, .exs files are found recursively, samples located automatically
./target/release/exs2sfz "/Music/Logic/Sampler" --sample-root "/Music/Logic" -o sfz_out

# Batch without an explicit sample root: inferred from 3 ancestor levels above the .exs + the standard Logic locations
./target/release/exs2sfz "/Music/Logic" -o sfz_out

# Logic Pro 12: the whole library is one bundle, just point at it
./target/release/exs2sfz "$HOME/Music/Logic Pro Library.bundle" -o sfz_out --skip-existing

# Resume after an interruption, finished instruments are skipped
./target/release/exs2sfz "/Music/Logic" -o sfz_out --skip-existing

# Inspect the parsed structure (zones/groups/samples/ranges) without writing anything
./target/release/exs2sfz --inspect "/path/xxx.exs"

# Decode every FLAC afterwards to verify the frame counts
./target/release/exs2sfz "/path/xxx.exs" --verify
```

A real library layout (the `tree.txt` case, `.exs` and samples in two separate subtrees):

```
Logic/
├── Sampler Instruments/Drums & Percussion/Conga Bright Performance.exs
└── Samples/Drums & Percussion/Percussion/Conga Bright_consolidated.caf
```

Just run it on `Logic/`: the `.exs` files are found recursively, `Samples/` is indexed automatically, and the
`/Library/Application Support/.../Conga Bright_consolidated.caf` recorded in the EXS is matched to the real location by filename.

Output layout (one directory per instrument, duplicates get `_2`, `_3`):

```
sfz_out/
└── Conga_Bright_Performance/
    ├── Conga_Bright_Performance.sfz
    ├── .exs2sfz_source            # records the source .exs, reused on re-runs
    └── samples/
        ├── 0001_tb_basstone_k57_1-6.flac
        └── ...
```

### Options

| Option | Description |
| --- | --- |
| `-o, --out <DIR>` | Output root, defaults to `sfz_out` |
| `--sample-root <DIR>` | Sample search root, repeatable. Defaults to the input directory + 3 ancestor levels above the `.exs` + the standard Logic locations (including `Logic Pro Library.bundle`) |
| `--backend auto\|libflac\|cli\|builtin` | FLAC encoding backend, defaults to `auto` (pick the fastest) |
| `--backends` | List backend availability and exit |
| `--format flac\|wav\|copy` | `flac` by default; `wav` writes PCM; `copy` copies the original file and the SFZ uses `offset`/`end` |
| `--flac-effort fast\|normal\|best` | Compression effort (maps to libFLAC 0 / 5 / 8) |
| `-j, --jobs <N>` | Thread count, defaults to the number of available cores |
| `--flat` | Put samples next to the SFZ (default is a `samples/` subdirectory) |
| `--verify` | Re-decode and verify frame counts after writing |
| `--cache-mb <MB>` | Decoded-audio cache limit, defaults to 2048 |
| `--mem-mb <MB>` | Memory budget for **concurrent decoding**, defaults to 1/3 of physical RAM (2048–16384). A single file larger than the budget runs alone, the rest queue up instead of pushing the machine into swap (see 11.2) |
| `--stall-warn <SEC>` | Print "which step is stuck" after this many seconds without progress, default 15; `0` disables it (see 11.2) |
| `--instrument-timeout <SEC>` | Give up on an instrument after this many seconds and move on, default `0` (unlimited). A value like 600 is recommended for overnight runs (see 11.2) |
| `--no-round-robin` | Disable round-robin, multiple groups on one key play on top of each other |
| `--no-choke` | Do not emit `group`/`off_by` exclusive groups (for byte-level alignment with convertWithMoss) |
| `--no-instrument-params` | Do not write envelope/filter/velocity tracking into `<global>` (for players that reject those opcodes) |
| `--skip-existing` | Skip instruments that were already converted (resume) |
| `--report <FILE>` | Write a JSON report (missing samples, timings, sizes, match-method statistics) |
| `--polyphony <N>` | Override `<global> polyphony` (defaults to the EXS value, 1 for monophonic legato) |
| `--inspect` / `--dry-run` / `-q` | Structure dump / dry run / quiet mode |

## 4. Measured performance

Test file: `Conga Bright Performance.exs` (548 zones / 26 groups), the sample is a single
`Conga Bright_consolidated.caf` (ALAC, 719 s), output is 548 regions / 505 deduplicated FLACs / 12.1 MB.

Test machine: 4 vCPU (cgroup-limited), Rust release. **On macOS run `--backends` yourself — the numbers there are better.**

| Mode | Time | Output |
| --- | --- | --- |
| `--format copy` (decode + slice only, no encoding) | **0.49 s** | 719 s of ALAC decoded ≈ 1500× realtime |
| Default (libflac backend) | **0.78 s** | 12.10 MB |
| `--backend cli` | 1.17 s | 12.10 MB |
| `--backend builtin` | 2.17 s | 12.07 MB |
| Batch of 14 instruments / 7070 samples | **4.84 s / 169 MB** | peak memory 272 MB |

That is roughly **35 MB/s** on 4 cores. `convertWithMoss` needs a whole night for 300–400 MB — this project needs **a dozen seconds**.

### Why it is fast

1. **A consolidated file is decoded once.** Zones point into one large file through `(sampleStart, sampleEnd)` frame ranges; decoding per zone would decode 719 s of audio 548 times. We decode the whole file once and slice it in memory by frame range.
2. **Parallel ALAC decoding.** ALAC frames are independent; the packet table in `pakt` is split into N groups and decoded by rayon threads into a preallocated interleaved buffer.
3. **Encoding goes through libFLAC** (next section), **2.8×** faster than the pure-Rust encoder.
4. **Zero-copy slicing + deduplication.** The same `(file, start, end)` is encoded once; with interleaved layout `[start, end)` is a contiguous slice that is fed straight into `FLAC__stream_encoder_process_interleaved`.
5. No external processes (libflac backend) and no temporary WAV files on disk anywhere in the pipeline.

> Correctness: output PCM is **sample-for-sample identical to ffmpeg's decode of the same range (max diff = 0.0)**; 15 slices were spot-checked.

## 5. Encoder: why libFLAC, and can I just use the `flac` command?

Short answer: **yes, and you should** — but not by driving the pipeline through the CLI, rather by calling libFLAC as a library.

### 5.1 Measured difference between the three backends

Same real 24-bit stereo material (120 s):

| Encoder | Time | Output size |
| --- | --- | --- |
| libFLAC (`flac -5`) | **0.38 s** | 17.72 MB |
| libFLAC (`flac -8`) | 1.38 s | 17.57 MB |
| pure-Rust flacenc (fast) | 0.92 s | 71.44 MB |
| pure-Rust flacenc (normal) | 2.40 s | 71.43 MB |
| pure-Rust flacenc (best) | 2.64 s | 71.43 MB |

The difference is not only speed: **on high-entropy audio flacenc inflates the data to more than 2× the original** (libFLAC gets it down to 51%).
The reason is that flacenc has no wasted-bits detection and a weaker Rice parameter search. No amount of tuning fixes that.

### 5.2 Why "dynamic loading of libFLAC" instead of "shelling out to `flac`"

| Approach | Speed | Cost |
| --- | --- | --- |
| **Dynamically load libFLAC** (default) | fastest | needs `brew install flac`; `dlopen` keeps it out of the build-time dependencies |
| `flac` subprocess (piped) | 30–50% slower | one `fork`+`exec` per sample (2–4 ms on macOS); 548 samples means 1–2 s of pure startup overhead |
| pure-Rust flacenc | 2.8× slower | and 2× larger output; kept only as a zero-dependency fallback |

`--backend cli` pipes PCM in on stdin and FLAC out on stdout, with no temporary files, so its only
difference from libflac is process startup: 0.78 s vs 1.17 s measured.

### 5.3 And why not use a CLI tool for **decoding**

`ffmpeg` / `afconvert` are fast on a single file, but our case is **one 719-second CAF sliced into 548 pieces**:

- every invocation has to reopen the file, seek into the middle, and rebuild the decoder state;
- 548 `fork`+`exec` pairs cost 1–2 s of startup alone (more on macOS);
- decoding once in-process takes 0.53 s, multithreaded.

So the architecture is: **decoding stays in-process and parallel, encoding is delegated to libFLAC**. Both ends get the best option.

### 5.4 Backend selection rules

`--backend auto` (default):

1. libFLAC can be `dlopen`ed → `libflac`
2. otherwise `flac` is on `PATH` (including `/opt/homebrew/bin`, `/usr/local/bin`) → `cli`
3. otherwise → `builtin`

If a backend errors out at runtime, we print one warning and **degrade to the built-in encoder automatically** — a batch never fails because of that.

## 6. Side-by-side comparison with convertWithMoss

Both tools converted the same `Conga Bright Performance.exs` (548 zones / 26 groups / 505 unique sample ranges), region by region:

| Item | convertWithMoss | exs2sfz | Verdict |
| --- | --- | --- | --- |
| Region count | 548 | 548 | ✅ identical |
| Key + velocity combinations | 506 | 506 | ✅ identical (set difference is empty) |
| Volume | 548 entries | 548 entries | ✅ 0 differences |
| Pan | 548 entries | 548 entries | ✅ 0 differences |
| Slice ranges | `offset`/`end`, 548 sets | frame counts of 548 slices | ✅ 548/548 frame counts match |
| Sample organization | one 719 s FLAC + `offset`/`end` | 505 deduplicated individual slices | see below |
| Exclusive groups | none | 26 × `group=`/`off_by=` | see below |
| Multiple groups per key | all `seq_position=1` | 252 regions use `seq_length` round-robin | see below |
| Fine tuning | lost | `tune=50/40/30` (3 regions) | see below |
| Root key spelling | `key=57` | `lokey`+`hikey`+`pitch_keycenter` | equivalent, the latter can express a key range |
| Global section | `polyphony=16` / `bend_up=200` | same `polyphony` / `bend_up` | identical |
| Envelope | `ampeg_sustain=100` on every region | `<global> ampeg_*` only when non-default | no 548 redundant lines |
| Filter | yes (`fil_type`/`cutoff`/`resonance`) | same mapping plus `fil_keytrack`/`fil_veltrack` | see 10.2 |

### 6.1 Sample organization

convertWithMoss converts the whole consolidated file into **one** 719-second FLAC, and every region points
into the middle of it with `offset`/`end`. exs2sfz **cuts the 505 unique ranges into separate files**.

| | One big file + offset | Individual slices (this project) |
| --- | --- | --- |
| Player compatibility | needs a player that can seek in large files | works in any SFZ player |
| First-load cost | decode to file start, then seek | a few tens of KB per sample |
| File count | 1 | 505 |
| Size | 12.4 MB | 12.1 MB (ranges deduplicated) |

Both are valid SFZ; individual slices are more robust in sfizz/Sforzando/ARIA.

### 6.2 Exclusive groups (choke)

EXS groups carry an `exclusive` field (in this instrument the low group = 5 and the high group = 6, 13 groups each).
The semantics match SFZ's `group`/`off_by`: a new note in the same group cuts the old one. convertWithMoss does not emit it,
exs2sfz does. **If you need per-region alignment with convertWithMoss, add `--no-choke`.**

### 6.3 Multiple groups per key (round-robin)

Six keys in this instrument have two sampling variants each (`s1`/`s3`, 252 regions landing on overlapping key/velocity
ranges). convertWithMoss writes `seq_position=1` on all of them and no `seq_length` — under the SFZ spec both regions
match the trigger, so the player plays **both at once**: double volume and phase cancellation.
exs2sfz writes `seq_length=2` + `seq_position=1/2`, so they alternate.
If your instrument layers multiple microphones instead of variants, add `--no-round-robin` to restore layering.

### 6.4 Two bugs found during the comparison

1. **Volume/pan were being overridden.** We used to write `volume=-12` in `<group>` and `volume=2` in `<region>`,
   which looks like -10 dB, but in SFZ the region **overrides** the group, so +2 dB was in effect — 12 dB louder
   than convertWithMoss. Now both levels are **summed first** and written into the region; the group section no
   longer emits `volume`/`pan`.
2. **`coarse_tune` read one byte off.** We were reading `tailTune` instead of `coarseTuning`, which detunes any
   third-party library with coarse tuning. The test file has both at 0, so it never showed up.

## 7. The EXS format: block types, version differences, and the Logic 12 library

### 7.1 Full block type table (including the ones old tools call "unknown")

A binary `.exs` is a sequence of blocks: an 84-byte header plus variable-length content, magic `TBOS`/`JBOS` for
little-endian and `SOBT`/`SOBJ` for big-endian. One measured 548-zone instrument contains **1695 blocks**:

| Type | Bytes | Count (measured) | Real meaning | What we do |
| --- | --- | --- | --- | --- |
| 0x00 | 88 | 1 | instrument header: zone/group/sample counts | parse and cross-check |
| 0x01 | 148 | 548 | zone: mapping, ranges, loop, tuning | **fully parsed** (including the extension area beyond byte 96) |
| 0x02 | 140 | 26 | group: volume/pan/exclusive group/envelope offsets | fully parsed |
| 0x03 | 600 | 548 | sample: path, sample rate, bit depth, frame count | fully parsed |
| 0x04 | 1108 | 1 | instrument parameters (envelope/filter/LFO/mod matrix) | **decoded into physical units** and written to the SFZ |
| 0x05 | variable | 0 | tagged records: float records not belonging to a multisample | recognized, skipped |
| 0x07 | 48 | 20 | **instrument display name**: drum-piece names such as `Conga High Open Tone`, content all zero | **recognized**, names used in `--inspect` and warnings |
| 0x08 | 4 | 2 | group folder marker (`Conga Bright Low` / `High`), content all zero | recognized, skipped |
| 0x0A | variable | 0 | bplist: the Sampler UI layout | recognized, skipped |
| 0x0B | 1224 | 549 | **bplist: macOS file bookmarks** (`CFileRef_URL` + `CFileRef_Bookmark_`) | **parsed into full sample paths**, first priority for locating samples |

`Unknown EXS block type: 7 (Name: Conga High Open Tone, Size: 48)` is the message from the `default` branch of older
convertWithMoss versions. It is not an error: those blocks **carry no mapping data**, they are just display names
Logic gives drum pieces. We recognize them, collect the names for diagnostics, and convert normally.

### 7.2 About "the new Logic Pro 12.4 format"

The research result has to be stated plainly, to avoid over-promising:

* The **file structure of `.exs` gained no new public block types in 12.x**. As of the latest convertWithMoss commit
  (2026-10-31) the block types still stop at `0x0B`, matching the table above; we cover the same set and skip any new
  type safely by length (never aborting).
* The real change in Logic 12 is the **library layout**: Apple merged factory instruments, patches, Apple Loops and samples
  into a single `~/Music/Logic Pro Library.bundle`. That is what this release adapts to (see 7.5).
* Newer versions write zone blocks as **148 bytes** and group blocks as 140 bytes; the extra bytes at the end are
  timestamps and extension fields. Parsers that only read the first 96 bytes lose the extension area after
  `flexSpeed`/`tailTune`/`coarseTuning`.

If you hit a block this tool does **not** recognize, `--inspect` prints `type N (0xNN): count / bytes` together with an
`unrecognized` marker — send that file over and reverse engineering can continue. That is currently the only reliable
way to extend coverage.

### 7.3 Group-level envelope/filter offsets: field positions confirmed, values need validation

The EXS24 Group window has "Offset" sliders for Env1 Attack/Decay/Sustain/Release and Filter Cutoff/Resonance; in the
file these are group block offsets 56/60/64/68 (u32) and 41/43 (i8).
Field positions were cross-checked against **three real instruments** (table below); the 120-byte groups of Logic 9/10
and the 140-byte groups of Logic 12 line up exactly at these positions:

| Anchor field | Group offset | Old version measured | Logic 12 measured |
| --- | --- | --- | --- |
| `volume` / `pan` | 0 / 1 | -12 / ±20 | -12 / ±20 |
| `exclusive` | 4 | 5 | 5 / 6 (Low / High) |
| `velFade` / `keyFade` (with 128 center offset) | 32 / 35 | 0 / 0 | 128 / 128 → 0 |
| `roundRobinGroupPos` | 80 | -1 | -1 |
| `startNote` / `endNote` | 88 / 89 | 0 / 127 | 0 / 127 |
| `env1Attack/Decay/Sustain/Release Offset` | 56 / 60 / 64 / 68 | 0 / 0 / 0 / 0 | 0 / 0 / 0 / **210** |

The problem is the last row: Logic 12 writes **210 (0xD2)** into the release field, the same value for all 26 groups,
while attack/decay/sustain are 0. 210 is not a curve index in 0..127, and all 26 groups being identical means it can
only be unused dirty data — not "every group raises release by 210".

So the implementation is: **read the field, but only accept −127..127**; out-of-range values are treated as "not set"
and a line is written into the SFZ explaining it (`--inspect` marks it `(out of range, ignored)`).
Legal offsets are converted into that group's absolute envelope and written into the matching `<group>` section — and
the conversion must happen **on the raw 0..127 parameter**, because the curve is `10*(p/127)^4`:
raising release from 0 to 21 is 0→0.05 s, but from 100 to 121 is 3.1→7.4 s. Adding seconds would be completely wrong.

### 7.4 Fields we read but do not map (an honest list)

| Field | Position | Why it is not mapped |
| --- | --- | --- |
| `flexSpeed` / `flexOptions` | zone offsets 77–78 | Logic Flex Time; SFZ has no equivalent concept |
| `tailTune` | zone offset 79 | tail fine tuning; SFZ has no separate tail channel |
| `loopEqualPower` | zone loopOptions bit 1 | SFZ's `loop_crossfade` does not distinguish equal-power from equal-gain curves |
| LFO rate | params `0x3D`/`0x3F`/`0xA7` | 0..127 is a private curve index with no calibration table; guessing makes vibrato absurdly fast or slow |
| `AMP_VELOCITY_CURVE` | params `0x183` | curve shape parameter, conversion rule not calibrated |
| master volume | params `0x07` | `<global> volume` is overridden by regions in SFZ, writing it would shift levels; the value is noted in an SFZ comment |

LFO is the only *obviously missing* advanced feature. We chose not to write rather than to guess: SFZ's `lfo01_rate`
is in Hz, and whether EXS's 98 means 1 Hz or 12.6 Hz cannot be determined from the file itself. A wrong guess is worse
than nothing.

### 7.5 Logic Pro 12's `Logic Pro Library.bundle`

Starting with Logic Pro 12 / MainStage 4, all factory content lives in one bundle. Key facts:

* `Logic Pro Library.bundle` **is still a directory** (right-click → "Show Package Contents" in Finder), not a disk
  image; **no mounting or decryption needed**;
* internal layout: `Plug-In Settings/Sampler/` (`.exs`), `Samples/` (CAF/AIF/AAZ), `Patches/`;
* user instruments still live in `~/Music/Audio Music Apps/`, and their samples may already point into the bundle's `Samples/`.

So these paths are added to the **default sample roots** (only when they exist):

```
~/Music/Logic Pro Library.bundle
~/Music/Audio Music Apps
~/Library/Application Support/Logic
~/Library/Application Support/com.apple.musicapps.content
/Library/Application Support/Logic
```

Both layouts were verified to resolve automatically:

| Layout | Result |
| --- | --- |
| exs and caf both inside the bundle (different subtrees) | 548 regions / 505 samples ✅ |
| exs in `Audio Music Apps`, caf in the bundle's `Samples/` | 548 regions / 505 samples ✅ |

The walk skips `.git`, `.Trash`, `node_modules`, `__MACOSX` and similar directories so that pointing at a home
directory does not scan the world.

---

## 8. Supported input

### 8.1 Binary `.exs` (Logic native)

84-byte block header:

| Offset | Length | Meaning |
| --- | --- | --- |
| 0 | 1 | byte order: 0 = big-endian, 1 = little-endian |
| 1 | 2 | version (1, 0) |
| 3 | 1 | type (low 4 bits) + flags (0x40/0x80) |
| 4 | 4 | content length (big-endian variants need bit 15 masked off) |
| 8 | 4 | block index |
| 12 | 4 | flags |
| 16 | 4 | magic `TBOS`/`JBOS` (little-endian) or `SOBT`/`SOBJ` (big-endian) |
| 20 | 64 | name (NUL-terminated, non-UTF-8 decoded as MacRoman) |

Fields read from the zone block (148 bytes):

| Offset | Field | Offset | Field |
| --- | --- | --- | --- |
| 0 | option bits: one-shot / pitch / reverse / velRange / output | 20–27 | loopStart / loopEnd |
| 1 | root key | 28–31 | loopCrossfade (ms) |
| 2 | fineTune (±99 cents) | 32 | loopTune |
| 3 | pan (±50) | 33 | loop option bits: on / equalPower / playToEndOnRelease |
| 4 | volumeAdjust (dB) | 34 | loopDirection (0 forward / 1 backward / 2 alternating) |
| 5 | volumeScale | 78 | flexSpeed |
| 6–7 | keyLow / keyHigh | 79 | tailTune |
| 9–10 | velocityLow / High | **80** | **coarseTuning** |
| 12–19 | sampleStart / sampleEnd | 82 | output |
| — | — | 88 / 92 | groupIndex / sampleIndex |

> Note that `coarseTuning` is at **80** (77 `flexOptions`, 78 `flexSpeed`, 79 `tailTune`, 81 reserved).
> Being one byte off detunes any third-party library with coarse tuning; this tool was checked against CWM's read order.

### 8.2 Text `.exs`

The line-oriented form common in third-party libraries. Best-effort parsing of `Instrument:`, `Group N`, `Zone N`,
`Key Range`, `Vel Range`, `Sample:`, `Loop Start/End`, `Tune`, `Volume`, `Pan`.

### 8.3 Audio

| Container | Codecs | Notes |
| --- | --- | --- |
| CAF | ALAC, AAC-LC, LPCM (8/16/24/32-bit int, 32/64-bit float, both endiannesses, interleaved/deinterleaved) | hand-written container parser (`desc`/`kuki`/`pakt`/`data`); ALAC decoded in parallel groups; AAC via symphonia (AudioSpecificConfig from the ESDS inside `kuki`); the LPCM path has 8 unit tests |
| WAV | PCM 8/16/24/32, float32/64, A-law, µ-law | hand-written container parser (see 8.5) |
| AIFF / AIFF-C | big-endian PCM, `sowt` little-endian, float, A-law, µ-law | hand-written container parser (see 8.5) |
| FLAC | — | symphonia |

For "one big packed file" samples such as `_consolidated.caf`, only the frame ranges referenced by zones are exported,
never the whole thing.

### 8.4 Timeline: priming / remainder must be trimmed

Besides the packet table, the CAF `pakt` chunk carries three numbers: `priming` (encoder delay), `remainder` (tail padding)
and `num_valid_frames` (valid frame count).
When Logic reads the file through ExtAudioFile it sees the track **after trimming both ends**, and **the zone
`start`/`end` values in the EXS are based on that timeline**.

Measured on `Chinese Kit_consolidated.caf` (AAC-LC 44.1 k mono, 22881 packets):

| Item | Value |
| --- | --- |
| Total packet frames | 23430144 (= 22881 × 1024) |
| priming / remainder | 2112 / 960 |
| num_valid_frames | 23427072 |

`2112` is exactly the Apple AAC encoder delay. Without trimming, **every sample starts 48 ms early** and percussion
transients get chopped off. So after decoding we trim to `[priming, priming + valid)`; factory ALAC files always have
priming 0, so that path is unchanged (its output is byte-identical to 0.2.2).

How we know the trim is correct: comparing the same file against ffmpeg's decode sample by sample, after trimming both
sides have **exactly the same frame count (23427072), mean difference 0.47 LSB, max difference 1** — so decoding is
sample-accurate; without trimming the whole stream is offset by exactly 2112 frames relative to the reference — that is
the physical quantity of priming.

### 8.5 Why WAV / AIFF do not use symphonia

These two containers should be the simplest of all, but symphonia 0.5 is too strict in two places, and Logic's sample
libraries contain **a lot** of both patterns:

| Pattern | symphonia's reaction | Reality |
| --- | --- | --- |
| AIFF `SSND` chunk with non-zero `offset` / `blockSize` (allowed by the AIFF spec) | `No support for AIFF block-aligned data`, gives up on the file | the audio data is intact, offset is just the data start |
| a chunk declares a length larger than its RIFF parent (common in old Logic files, e.g. `LIST` claiming 2 GB) | `chunk length exceeds parent (list) chunk length` | the following `data` chunk is actually fine |

In an 899-instrument library these two patterns caused **1057 decode failures and 22 completely silent instruments**.
So WAV / AIFF now go through hand-written parsers:

- when a length cannot be trusted, bound by the **actual file length** and, after the anomalous chunk, step in 2-byte
  alignment to **find the next valid chunk header** (only known chunk ids with a plausible length, so the literal
  `data` bytes inside audio payloads are not mistaken for a header);
- AIFF handles `SSND.offset` correctly and supports AIFF-C `sowt` (little-endian PCM);
- the sample rate is reconstructed from AIFF's 80-bit Extended float correctly;
- codecs we cannot handle (ADPCM, MP3) **fall back to symphonia**, and the error message reports both reasons.

The hand-written part covers "container + PCM conversion" only; measured against ffmpeg it is sample-accurate
(16/24-bit max difference 0, float32 1 LSB).

## 9. Locating samples

EXS files store absolute macOS paths (for example `/Library/Application Support/com.apple.musicapps.legacycontent/Samples/...`),
which inevitably break on another machine or another directory layout. Resolution order:

0. **type 11 bookmark** (Logic 12): the absolute path in `CFileRef_URL` matches directly;
   if the whole library moved, try re-joining the last 2–5 path components against each sample root;
1. absolute/relative path matches directly;
2. exact filename match (after NFD/NFC normalization — macOS returns NFD, EXS usually stores NFC);
3. alternate extensions, `_consolidated` suffix stripped (`.caf`/`.aif`/`.aiff`/`.wav`/`.flac`/…);
4. normalized match (alphanumerics only);
5. fuzzy match with edit distance ≤ 2.

Why stage 0 matters: Logic 12's sample block only has 256 bytes for the path, and measured files **only store the
directory** (`.../Drums & Percussion/Percussion`); the filename comes from another 256-byte field. Once that one is
empty or truncated, the bookmark is all that is left. In the measured instrument all 548/548 samples had a bookmark path.

The index covers the standard Logic paths listed in 7.5 by default; `--sample-root` overrides it.
The report counts how many zones each match method resolved, so false matches are easy to spot.

**When something is not found, first work out which category it is.** `missing` in the report has three sources:
all five match stages failed, the sample block is out of range, or the file was found but failed to decode. For the
"all stages failed" case there is another layer:

| Recorded path | Meaning | What to do |
| --- | --- | --- |
| `/Library/Application Support/com.apple.musicapps.legacycontent/…` | Logic's **optional additional content** (legacy sample packs); when not downloaded the whole set is absent from disk | Open Logic → "Download Additional Content", or point `--sample-root` at its real location |
| `/Library/Application Support/Logic/EXS Factory Samples/…` | the install location of older Logic versions (now folded into the bundle) | same as above |
| `<bundle>/Samples/…` with a matching filename | file missing or inconsistently named | the summary lists them by directory; a whole missing directory usually means an incomplete pack |

The summary now groups by **filename** and by **directory**, so you can tell at a glance whether "a few files are
missing" or "a whole content pack is missing". (Runtime output is currently Chinese-only; the sample below is verbatim.)

```
缺失采样引用: 454 处
缺失的文件（按引用的 zone 数排序）：
  - Arcing Drone_consolidated.caf　1 个 zone
缺失集中在这些目录（按 zone 数排序）：
  - Textures/Drones　24 个 zone
  - Textures/FX　392 个 zone
```

## 10. SFZ mapping

### 10.1 Basic mapping

| EXS | SFZ |
| --- | --- |
| zone.key / keyLow / keyHigh | `pitch_keycenter` / `lokey` / `hikey` |
| velocityLow / High | `lovel` / `hivel` |
| coarseTune + fineTune | `tune` (cents) |
| zone volume / pan | `volume` (dB) / `pan` (×2 → -100..100) |
| group volume/pan | **summed** with the zone values and written into the region (regions override groups, they cannot be split) |
| group exclusive group | `group=N` + `off_by=N` (drum choke) |
| one-shot | `loop_mode=one_shot` |
| loop on/off + start/end/crossfade | `loop_mode=loop_continuous` + `loop_start`/`loop_end`/`loop_crossfade` |
| loopDirection = 2 | `loop_type=alternate` (alternating loop) |
| playToEndOnRelease | `loop_mode=loop_sustain` (loop stops on key release) |
| pitch tracking off | `pitch_keytrack=0` |
| reverse | `direction=reverse` |
| multiple groups per key (`s1`/`s3`) | `seq_length` + `seq_position` round-robin instead of layering |

### 10.2 Instrument-level parameters (new)

| EXS parameter | SFZ opcode | Conversion |
| --- | --- | --- |
| ENV1 delay/attack/hold/decay/release | `ampeg_delay/attack/hold/decay/release` | `10*(p/127)^4` seconds |
| ENV1 sustain (0..127) | `ampeg_sustain` | ×100/127 → 0..100 |
| ENV1 low-velocity attack | `ampeg_vel2attack` | `attack(low) - attack(high)` seconds |
| ENV1 attack curve | `ampeg_attack_shape` | `curve/99*10`, clamped to ±10 |
| ENV1_VEL_SENS (-60..0) | `amp_veltrack` | `-v/60*100` |
| VOLUME_KEYSCALE (0..1000) | `amp_keytrack` | `/1000`, i.e. 100% = 1 dB/key |
| FILTER1 toggle/type | `fil_type` | 0/1/2/3→lpf_4p/4p/2p/1p, 4→hpf_2p, 5→bpf_2p |
| FILTER1_CUTOFF (0..1000) | `cutoff` | `p/1000*20000` Hz; ≥995 treated as fully open and omitted |
| FILTER1_RESO (0..1000) | `resonance` | `p/1000*40` dB |
| FILTER1_KEYTRACK | `fil_keytrack` | `p/1000*100` cents/key |
| mod: velocity → cutoff | `fil_veltrack` | `amount/1000*9600` cents |
| mod: ENV2 → cutoff | `fileg_depth` + `fileg_*` | `amount/1000*9600` cents; emitted only when that route exists |
| PITCH_BEND_UP / DOWN | `bend_up` / `bend_down` | semitones ×100; `-1` means linked to up |
| group `env1*Offset` (56–68) | `ampeg_*` in that group's `<group>` | added to the raw 0..127 value before the curve conversion; out-of-range (e.g. 210) ignored |
| group `cutoffOffset` / `resonanceOffset` (41/43) | `cutoff` / `resonance` in that group's `<group>` | added directly to the 0..1000 normalized value |
| POLYPHONY_VOICES | `polyphony` | direct |
| MONO_LEGATO | `polyphony=1` | SFZ has no portamento opcode |
| TRANSPOSE + COARSE/FINE_TUNE | `transpose` + `tune` | semitones / cents |
| group releaseTrigger | `trigger=release` | key release triggers the sample |

The `<global>` section is emitted only when it has real content, so one-shot percussion does not get a wall of defaults.

### 10.3 Where the conversion formulas come from

Envelope times are not a linear table, they follow a **quartic curve**:

```
seconds = 10 * (parameter / 127)^4
```

This is not a guess. convertWithMoss calibrated six points against a Logic reference instrument (19→5 ms, 27→20 ms,
53→303 ms, 71→977 ms, 94→3 s, 127→10 s), and a four-point fit is within 3%. Read linearly, a 7.5 ms attack would
become 1.65 s and notes would fade in inaudibly. This tool has the formula built in, and a unit test guards those six
points (`src/exs/params.rs::envelope_curve_matches_reference_points`).

The filter and key-tracking coefficients are aligned with convertWithMoss's SFZ output (`amp_keytrack` 100% = 1 dB/key,
`fil_keytrack` 100 = 1:1 tracking, `fileg_depth`/`fil_veltrack` full scale 9600 cents), so both tools produce the same
level and filter behavior for the same instrument.

### 10.4 Examples

Real output (drum instrument, ENV1 all default so no `ampeg_*`). Comment lines inside the SFZ are emitted in Chinese:

```sfz
<global>
// Logic master volume -6 dB 未写入（SFZ 里会与 region 音量叠加规则冲突），需要时手动调 volume
// 26 个组的包络偏移字段越界（例：0/0/0/210），已按“未设置”忽略；Logic 12 会在 release 字段写常量 210，那不是可用的偏移量
polyphony=16
bend_up=200

<group>
group_label="~Conga Bright Low:tb_basstone"
group=5
off_by=5

<region> sample=samples/0001_tb_basstone_k57_1-6.flac lokey=57 hikey=57 pitch_keycenter=57 lovel=1 hivel=6 volume=-10 pan=-40 pitch_keytrack=0 loop_mode=one_shot
```

What legal group offsets look like (this snippet comes from a synthetic test instrument: group 0 has decay offset +53
and release offset +71, with base values 0, so that group's envelope stretches to 303 ms / 977 ms while other groups
are unaffected):

```sfz
<group>
group_label=~Test:g0
ampeg_delay=0
ampeg_attack=0
ampeg_decay=0.303
ampeg_sustain=100
ampeg_release=0.977
```

An instrument with envelope and filter (same file with parameters rewritten to attack=0.098s / decay=0.498s /
sustain=79% / release=0.352s, LPF 12.8 kHz, resonance 12.8 dB, key tracking 60 cents/key):

```sfz
<global>
// 26 个组的包络偏移字段越界（例：0/0/0/210），已按“未设置”忽略；Logic 12 会在 release 字段写常量 210，那不是可用的偏移量
polyphony=16
bend_up=200
amp_veltrack=75
amp_keytrack=0.5
ampeg_delay=0
ampeg_attack=0.098
ampeg_decay=0.498
ampeg_sustain=78.74
ampeg_release=0.352
fil_type=lpf_4p
cutoff=12800
resonance=12.8
fil_keytrack=60
```

Compatible with sfizz / Sforzando / ARIA-family players. `pitch_keytrack`, `loop_type`, `fil_keytrack` and similar are
extension opcodes that unsupporting players ignore (without error). `<control> default_path=` is deliberately not
written, to avoid a doubled path when combined with a directory-qualified `sample=`.

## 11. Validation

```bash
# Structural validation: sample existence, opcode spelling, key/velocity coverage, loop points, round-robin indices
python3 tools/validate_sfz.py "sfz_out/Conga_Bright_Performance/Conga_Bright_Performance.sfz" --audio

# Frame-by-frame verification after writing
./target/release/exs2sfz xxx.exs --verify

# Show encoding backends
./target/release/exs2sfz --backends

# Show block structure, envelope, filter, mod matrix of an exs
./target/release/exs2sfz --inspect xxx.exs
```

`--inspect` now prints (labels are Chinese):

```
--- 乐器级参数 ---
volume=-6 dB  pan=0  transpose=0  tune=0semi+0cent  polyphony=16  mono_legato=false
bend_up=200cent  bend_down=0cent  amp_veltrack=75%  amp_keytrack=0.5 dB/key
ENV1 (amp)   : delay=0.0000s attack=0.0984s hold=0.0000s decay=0.4982s sustain=78.7% ...
ENV2 (filter): ...
filter: lpf_4p cutoff=12800 Hz (raw 640‰) reso=12.8 dB keytrack=60 cent/key ...
--- 块类型 ---
type  7 (0x07):    20 个 /       960 字节  音色显示名（内容为空，已识别）
type 11 (0x0B):   549 个 /    672268 字节  bplist：macOS 文件书签（含采样真实路径）
书签路径: 548/548 个采样有 type 11 书签，例: "/Library/Application Support/.../Conga Bright_consolidated.caf"
```

`cargo test` covers 57 items: the 6 envelope curve calibration points, parameter decoding, blank mod slots, bplist
parsing and URL decoding, WAV / AIFF SSND offsets, out-of-range RIFF lengths, extensible sub-formats, A-law/µ-law
tables, 24-bit sign extension, bookmark fallback resolution, group offsets (including 210 out-of-range being ignored),
LPCM CAF at 8/16/24/32-bit with float/both endiannesses/deinterleaved, AAC decoding (including ESDS → ASC extraction
and priming trimming on a real Logic file), the memory gate (permits live as long as the data, `try_acquire` never
blocks, queued-thread counting), **`pakt` after `data` still yielding a frame count** (regression for the estimation
bug), progress slots and the stuck-state report, coarseTune at offset 80 vs tailTune at offset 79 not being confused,
and more.

### 11.1 Fault tolerance: one bad file must not sink the batch

When converting 892 instruments, "one instrument blows up and the whole night is wasted" costs far more than "skip that
one". Hence:

| Situation | Behavior |
| --- | --- |
| Sample missing / decode error | Recorded in that instrument's `missing`, other regions are still written |
| A panic during conversion | `catch_unwind` turns it into a failed item for that instrument; **the batch continues**, and it lands in the `--report` JSON |
| A sample panicked while decoding | The cache lock tolerates poisoning (`lock().unwrap_or_else(|e| e.into_inner())`), no cascading failures |
| EXS parses to 0 zones | Fails outright (`no zones / samples in EXS`) instead of writing an empty SFZ and pretending success |
| An instrument with 0 regions | One line with the reason right under the progress line, repeated in the summary — no need to open the report |

Progress output looks like this:

```
[230/892] Taiko Drums -> 0 regions, 0 采样, 0 KB, 0.06s, 缺失 1
    └ 没有可用区域，首个原因: zone 0: 找不到采样 "Taiko 01.caf"（EXS 记录路径: /Library/...）

================ 汇总 ================
音色: 890 个成功 / 2 个失败 / 0 个已存在跳过
0 区域的音色: 1 个
  - Taiko Drums：zone 0: 找不到采样 "Taiko 01.caf" ...
失败音色: 2 个
  - /path/Broken.exs：EXS 里没有任何 zone / sample（文件可能被截断或损坏）
```

### 11.2 When it looks stuck: progress probes and the memory gate

The most common problem in a run that takes tens of minutes is "the screen suddenly freezes". There are three reasons
for a freeze, and they used to be indistinguishable — now the tool tells you:

```
⏳ 22s 没有进展，仍在处理 1 个：
    · Chinese Kit　解码 1/1 Chinese Kit_consolidated.caf（源 7.5 MB，峰值约 63 MB）（本步 22.4s / 共 22.5s）
    诊断：2 个解码在等内存额度 —— 已用 340 MB / 预算 4096 MB。这是限流不是死锁，前面的音色编码完释放额度就会继续
```

Each instrument registers a **slot** and keeps updating the stage text while it converts (`解析 EXS` → `定位采样` →
`解码 1/1 xxx.caf` → `编码 128/536` → `写 SFZ`); when a background watchdog sees no stage advance for more than
`--stall-warn` seconds (default 15), it dumps the whole table together with **gate state** and **machine-wide CPU
usage**.

| What you see | Meaning | What to do |
| --- | --- | --- |
| `N 个解码在等内存额度` (N decodes waiting for memory budget) | normal throttling, not a deadlock | nothing; for more speed raise `--mem-mb` or lower `-j` |
| `CPU < 25%` and nothing waiting on budget | stuck on disk reads | check iCloud placeholder files, sleeping external drives, network volumes |
| `CPU > 85%` | decoding/encoding, normal for large files | let it run, or silence it with `--stall-warn 0` |

At the same time, the "one file kills the machine" path is closed off:

| Risk | Handling |
| --- | --- |
| Several GB of consolidated CAF decoded at once | before decoding, read only the header to estimate the peak (`desc` + `valid_frames` from `pakt`) and request a permit from `MemGate`; the total never exceeds `--mem-mb` (default 1/3 of physical RAM, 2048–16384) |
| A single file larger than the budget | allowed to run **alone** (waiting for in-flight decodes to finish), so it neither OOMs nor queues forever |
| During decoding, "raw bytes + decoded result" coexist | both are counted in the estimate, so the gate catches the real peak |
| A huge file squatting in the cache | single files larger than half the cache limit are not cached, so they do not eat other instruments' budget and force repeated decoding |
| Thousands of zones pointing at one missing file | resolution results are memoized per (exs directory + reference); fuzzy matching has a budget cap (at most 3000 edit-distance computations), so "one missing sample stalls for minutes" no longer happens |
| Stuck on a slow or network volume (unreadable and uninterruptible) | optional `--instrument-timeout <SEC>`: an instrument exceeding it is dropped, the rest continue, and the error states why — the batch is never held hostage |

#### Two accounting bugs (the 0.2.4 "CPU at 0%, five instruments frozen at once")

The symptom: halfway through a batch the machine-wide CPU dropped to 0%, five instruments sat at `decoding 12/12` or
`encoding 1703/1703` and did not move for a minute; only Ctrl-C helped. The cause was two independent accounting bugs
stacking up:

**① Permits returned too early.** The old code did `drop(permit)` as soon as `decode()` returned, but the `AudioData`
(1–2 GB for a consolidated file) was still referenced by slicing and by the whole encoding phase. The gate thought
memory was free and admitted the next batch, while actual residency was far beyond budget — macOS started swapping,
every thread waited on page-ins, CPU went to 0%. Now the permit lives on the same `Arc<Gated>` as the data: **as long
as one reference is alive, the memory stays accounted for**, and it is returned when the last reference disappears.
Accounting and real occupancy are strictly one-to-one.

**② The estimate confused bytes with frames.** `pakt` (the packet table) sitting after `data` is the normal layout
from Logic and ffmpeg; the old code `break`ed at `data`, never read `valid_frames`, and fell into the "guess from
compression ratio" fallback — which treated `data_len * 4` as a **frame count** and multiplied by `ch * 4` again, a net
32× overshoot. A 66 MB ALAC file was estimated at 2196 MB; the gate then believed "one instrument needs 2 GB", three of
them blew the budget, and everything else queued forever. Now the whole chunk chain is scanned before reading the
packet table, and the fallback errs on the **high** side (underestimating lets too much decoding through and pushes the
machine into swap, which is far slower than queueing).

**③ Never block on a rayon worker.** Waiting for a permit is a blocking call that can last tens of seconds. In the old
code all three levels ("instrument → file → ALAC group") were rayon `par_iter`s; once a worker blocks it cannot steal
work, so a few large files waiting simultaneously locked up the entire pool — even the threads that were decoding could
not get help. That is a real deadlock. Now the instrument and file levels use dedicated OS threads, and a thread
blocked on a condition variable consumes no CPU and affects nobody.

#### Memory no longer accumulates with file count (0.2.6)

The old flow was "decode every file into memory → slice everything → encode everything". One bass instrument with
3 files meant 11 GB; 6 instruments in flight easily reached 14 GB+, half the machine's RAM was occupied, and that in
turn slowed every disk and encoding operation.

It is now streaming per file:

1. read only the file header (`desc` + `pakt`) for length, channels, sample rate — milliseconds, never touching `data`;
2. use that length to fix each zone's range and output filename **up front**;
3. group by file: decode one file → cut all of its slices → encode and write → **immediately free that multi-GB
   buffer** → next.

Peak = the number of files being decoded concurrently (controlled by `--mem-mb`), not the sum of all files. Measured on
6 × 10-minute ALAC:

| | Peak RSS | Time |
| --- | --- | --- |
| Decode everything, then slice | 1018 MB | 2.10 s |
| Streaming per file | **542 MB** | **1.21 s** |

Recommended invocation for an overnight batch:

```bash
./target/release/exs2sfz "$HOME/Music/Logic Pro Library.bundle" -o sfz_out \
  --skip-existing --stall-warn 15 --instrument-timeout 600 2>&1 | tee run.log
```

If it ever "freezes for ages" again, `run.log` will say which instrument, whether it is decoding or encoding, and
whether it is waiting on memory or on disk.

## 12. Known limitations
- **All runtime messages are Chinese-only.** Progress lines, summaries, `--inspect` labels and the comments written into
  generated SFZ files have no English localization yet (there is no `--lang` flag). Everything shown in this README is
  verbatim output, so it can be matched against what you see on the terminal.
- **AAC support is LC only, mono/stereo**: symphonia's AAC decoder has no HE-AAC / SBR / multichannel support and reports
  "failed to create AAC decoder" when it hits one. Logic's compressed samples are LC, so the practical impact is small.
- **Multi-frame AAC packets in `.m4a` are unsupported** (symphonia reports `only 1 aac frame per adts packet is
  supported`). Such files only appear in Logic's demo project media, not in sample libraries; failing to convert demo
  song material is expected.
- **AIFF-C `ima4` (IMA 4:1 ADPCM) is unsupported**: the hand-written parser reports the compression type explicitly and
  falls back to symphonia; when neither can decode it, the error names the compression. Current Logic samples are PCM;
  an old library hitting this will fail loudly and honestly.
- **LFO and velocity curves are not written to SFZ** (see 7.4). This is a deliberate trade-off: EXS rates are private
  curve indices and a wrong guess makes vibrato absurd. `--inspect` prints the raw values; add `lfo01_*` manually if
  you need them.
- **Master volume is not written**: `<global> volume` is overridden by regions in SFZ, so writing it would shift levels.
  The value is recorded in an SFZ comment; adjust `volume` globally if needed.
- Group-level `cutoffOffset` / envelope offsets **are mapped**, but only values in −127..127 are accepted: Logic 12
  writes a constant 210 into the release field (identical across 26 groups, with attack/decay/sustain all 0), which is
  treated as "not set" and explained in an SFZ comment. Legal offsets go into the matching `<group>` section (see 7.3).
- Type 11 bookmarks only use `CFileRef_URL`; the volume UUID and inode inside `CFileRef_Bookmark_` are not parsed
  (the path is enough, and parsing the nested bookmark structure buys nothing).
- Text `.exs` is parsed on a best-effort basis; field coverage is incomplete.
- Reverse (`direction=reverse`) and alternating loops depend on player support.
- `--format copy` keeps the original format; if a player does not support CAF it cannot use the result (use the default
  `flac` in that case).
- If a zone gives no sample range and the file is shared by multiple zones, it is skipped with a warning, so that 12
  minutes of audio are not written out 500 times.
- **Multiple groups per key → round-robin** is a heuristic: one key/velocity covered by several groups is usually a
  sampling variant (in the test instrument 6 keys have `s1`/`s3` sets, 252 regions in total). For "multiple microphones
  layered" instruments, add `--no-round-robin`.
- Performance figures have not been verified on macOS hardware (all numbers here come from a 4-core Linux x86 box).
  `--backends` and `-q` let you reproduce them on your machine.
- The Logic 12 bundle layout is adapted from Apple's documentation and the measured directory structure; if your
  bundle lives somewhere unusual, point `--sample-root` at the bundle root.

## 13. Code structure

```
src/
├── main.rs            CLI (backend selection, macOS QoS, bundle default paths, inspect, watchdog)
├── exs/
│   ├── block.rs       block reader (both endiannesses, MacRoman names, skipping unknown blocks)
│   ├── parse.rs       binary parsing (instrument/zone/group/sample/params)
│   ├── params.rs      parameter ID → physical unit (envelope curve, filter, pitch bend, mod matrix, group offsets)
│   ├── bplist.rs      minimal bplist00 reader (type 11 bookmark → full sample path)
│   ├── text.rs        text format parsing
│   └── model.rs       container-independent data model
├── audio/
│   ├── caf.rs         CAF container (alac / aac / lpcm) + ESDS→ASC + priming trimming + size estimation
│   ├── wave.rs        WAV container (tolerant chunk lengths, extensible, out-of-range recovery)
│   ├── aiff.rs        AIFF/AIFF-C (SSND offset, sowt, 80-bit extended float sample rate)
│   ├── pcm.rs         interleaved PCM → i32 (bit depth/endianness/sign/A-law/µ-law in one place)
│   ├── decode.rs      unified decode entry (CAF/WAV/AIFF hand-written, everything else symphonia)
│   ├── memgate.rs     decode memory gate (files above the budget run alone)
│   ├── flac_sys.rs    dlopen libFLAC, in-process encoding (default backend)
│   ├── flac_cli.rs    flac subprocess + PCM pipe (secondary backend)
│   └── flac.rs        backend selection, built-in flacenc, STREAMINFO fixup, WAV writing
├── progress.rs        progress registry + stall watchdog (reports who, where, and CPU usage when stuck)
├── resolve.rs         sample index and six-stage matching (bookmark → exact → extensions → normalized → fuzzy)
├── sfz.rs             SFZ text generation (global/group/region sections)
└── convert.rs         pipeline: read header to fix ranges -> per-file decode/slice/encode/free -> SFZ
tools/validate_sfz.py  SFZ validation script (with opcode whitelist)
tests/pipeline.rs      end-to-end tests
```

> Detail: `flacenc` writes the last frame's block size into STREAMINFO's min block size, while libFLAC's convention for
> fixed-block streams is `min == max`. Some decoders (symphonia, some hardware) then try to parse the stream as
> variable-block and fail, so after encoding we always set `min` to `max` (`audio/flac.rs::normalize_streaminfo`).

## 14. License

MITNC-1.0, see [LICENSE](LICENSE).

```
Copyright (c) 2026 exs2sfz contributors
```

The SFZ files and FLAC audio you produce with this tool are your own content and are unaffected by the license of the
code; but **the licensing of the original samples and instrument libraries still follows their own end-user terms**,
especially Logic's factory content — converting for your own use is fine, check Apple's terms before redistributing.

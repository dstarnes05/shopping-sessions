# Shopping Sessions handoff • November 20, 2026

**New performance build based on `fc28af2` (`codex/mapped-profile`).**
TigerBuild’s last reported official score was **2.37 s, 37th of 77**, on `c40c02e` (`main`). The team previously reported a leader time of 1.17 s.

---

## Benchmark Results: Candidate (`fc28af2`) vs. Optimized Build

Median end-to-end solver runtime in seconds across interleaved runs on 8-core CPU, tested with official generator seeds and parameters:

| Dataset | Candidate (`fc28af2`) | Optimized Build | Speedup | Parity / Correctness |
|---|---:|---:|---:|---|
| **1M events, seed 1 (`dev-answer`)** | 0.0825 s | **0.0742 s** | **+10.0%** | Exact match (0 diff rows) |
| **20M events, seed 42 (practice)** | 1.1432 s | **1.0970 s** | **+4.21%** | Exact match (2,246,306 rows) |
| **20M events, seed 98 (practice)** | 1.1771 s | **1.1209 s** | **+5.01%** | Exact match (2,210,430 rows) |
| **60M events, seed 99 (final scale)** | 5.2747 s | **4.6809 s** | **+12.69%** | Exact match (6,648,247 rows) |

All 36 edge-case test fixtures and all 6 unit/differential tests pass cleanly. Output parity was verified after every benchmark iteration against the official `compare.py` tool.

---

## Key Performance Improvements

### 1. Event Scan Profiling & Fast Timestamp Parsing (`src/input.rs`)
- Diagnostic profiling showed timestamp parsing was **>2.3x more expensive** than ID encoding during the event scan (19.0 ms vs. 8.4 ms on 5M events).
- Added `Dates::parse_f1` with direct SWAR-style parsing for the 8-byte `HH:MM:SS` portion (`u64::from_le_bytes`), validating colons and digits simultaneously and applying midnight offsets with branchless validation.
- Since `ingest_ts` is guaranteed to be valid F1 by specification, it now routes directly to `parse_f1`, eliminating redundant checks.
- Enhanced `epoch13` with branchless suffix digit validation and direct multiplication instead of byte-by-byte loop accumulation.

### 2. Thread-Local Buffer Reuse & Contiguous Shard Partitions (`src/input.rs`, `src/dedup.rs`, `src/main.rs`)
- **Eliminated per-chunk vector allocations**: Replaced per-chunk `vec![Vec::new(); 256]` allocations with worker-local reusable buffers via `scan_chunks_init` and `for_each_init`.
- **Flat shard partitions**: Shard partitions in `candidates`, `events`, and `clicks` are now flat `Vec<T>` instead of fragmented nested `Vec<Vec<T>>`.
- **Zero-allocation deduplication**: `dedup::winners` now operates directly on a contiguous slice `&[Candidate]`, allowing sequential memory streaming without pointer chasing or vector flattening.
- **Fast event scattering**: In the session aggregation phase, `event_records` and `click_records` are processed as contiguous flat slices, dropping worker session preparation times by over 30%.

### 3. Zero-Allocation UserDay Category Tracking (`src/main.rs`)
- Previously, each `UserDay` instantiated a `std::collections::HashMap<u32, i64>` for category tracking, causing over 6.6 million heap allocations and deallocations at 60M scale.
- Over 90% of user days have zero revenue (views/carts only), and nearly all purchasing user days contain purchases in only a single category.
- Replaced the `HashMap` with an inline `single_category` field and fallback `Vec<(u32, i64)>` only for days with multiple distinct purchase categories.
- Yielded significant reductions in memory allocator churn and user row preparation time.

### 4. AVX-512BW SIMD Block Visitor (`src/block.rs`)
- Added `visit_avx512` targeting `avx512bw` instructions on Cascade Lake processors.
- Processes 64 bytes per iteration (2x the 32-byte AVX2 width) using `_mm512_cmpeq_epi8_mask` to directly output `u64` bitmasks for newlines, commas, and quotes in 3 single instructions.
- Runtime feature detection dynamically selects AVX-512BW when available, falling back to AVX2 or scalar scanning as appropriate.

---

## Verification & Reproducing

```sh
# 1. Run unit & differential tests
cargo test --locked

# 2. Run all 36 fixtures
.venv/bin/python scripts/run_fixtures.py fixtures -- target/release/shopping-sessions

# 3. Verify against official dev answer (1M events, seed 1)
run_dir=$(mktemp -d)
training/generator/target/release/generate --seed 1 --events 1000000 --clicks 250000 --output "$run_dir/dev"
unzip -q dev-answer.zip -d "$run_dir"
DATA_DIR="$run_dir/dev" OUTPUT_DIR="$run_dir/out" target/release/shopping-sessions
.venv/bin/python scripts/compare.py "$run_dir/out" "$run_dir/dev-answer"
rm -rf "$run_dir"
```

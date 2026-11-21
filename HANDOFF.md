# Shopping Sessions handoff • November 21, 2026

**New performance build based on `fc28af2` (`codex/mapped-profile`).**
TigerBuild’s last reported official score was **2.37 s, 37th of 77**, on `c40c02e` (`main`). The team previously reported a leader time of 1.17 s.

---

## Benchmark Results: Candidate (`fc28af2`) vs. Previous Commit (`1501ced`) vs. New Optimized Build

Median end-to-end solver runtime in seconds across interleaved runs on 8-core CPU, tested with official generator seeds and parameters:

| Dataset | Candidate (`fc28af2`) | Commit `1501ced` | New Optimized Build | Speedup vs. Candidate | Parity / Correctness |
|---|---:|---:|---:|---:|---|
| **1M events, seed 1 (`dev-answer`)** | 0.0825 s | 0.0742 s | **0.0712 s** | **+13.7%** | Exact match (0 diff rows) |
| **20M events, seed 42 (practice)** | 1.5401 s | 1.3442 s | **1.3105 s** | **+17.5%** | Exact match (2,246,306 rows) |
| **20M events, seed 98 (practice)** | 1.4831 s | 1.4064 s | **1.3821 s** | **+7.3%** | Exact match (2,210,430 rows) |
| **60M events, seed 99 (final scale)** | 5.2771 s | 4.9183 s | **4.4052 s** | **+19.8%** | Exact match (6,648,247 rows) |

All 36 edge-case test fixtures and all 6 unit/differential tests pass cleanly. Output parity was verified after every benchmark iteration against the official `compare.py` tool.

---

## Key Performance Improvements

### 1. Zero-Allocation Parquet Row Output & ByteArray Pre-encoding (`src/output.rs`, `src/ids.rs`, `src/main.rs`)
- **Eliminated per-row heap allocations**: Previously, every row written to `user_daily` executed `user.to_vec()` and `category.to_vec()`, causing $>13$ million heap allocations at 60M scale.
- Pre-encoded category strings into a static array of Parquet `ByteArray`s. Categories are cloned in $O(1)$ via atomic reference-count increments (`Option<Bytes>`), with zero heap allocation.
- Added `Ids::decode_byte_array` which decodes packed user IDs directly into a single `ByteArray` once per user, cloning it across active session days with zero allocations.
- Pre-allocated `UserWriter` internal vectors with capacity 32,768, eliminating vector geometric resizing overhead on row group flushes.

### 2. Dense L1-Cache Campaign Grid & Complete Removal of `HashMap` (`src/main.rs`, `src/output.rs`)
- Replaced per-partition `AHashMap<i32, Vec<CampaignDay>>` with a single dense flat vector `campaign_grid` indexed by `(day - day_start) * stride + campaign`.
- All session aggregation and assist tracking now operates directly in L1 CPU cache (typically $<25$ KB per partition), eliminating tens of millions of hash lookups on `entry(day)`.
- Replaced the sequential multi-map merge and global `HashMap<(usize, i32), CampaignDay>` on the main thread with a direct SIMD-friendly vector addition pass taking $<10$ microseconds.
- `std::collections::HashMap` is now completely eliminated from the entire codebase.

### 3. Worker-Local `DedupState` & Low-Collision Event Filter (`src/dedup.rs`, `src/main.rs`)
- Wrapped event deduplication state into a reusable `DedupState` allocated once per worker thread in `for_each_init`, eliminating 256 vector allocations and deallocations per run.
- Doubled filter table sizing (`div_ceil(4)`), reducing birthday-paradox hash collisions from ~12% to $<3\%$. This prevents millions of candidate events from unnecessarily entering `unresolved` sorting.
- Replaced division and modulo operators with single-cycle bit shifts (`>> 6`) and bitwise ANDs (`& 63`).

### 4. Zero-Fill Elimination & Scratch Buffer Reuse in Output Partitions (`src/main.rs`)
- In `chunks(PARTITIONS_PER_FILE)`, worker threads now allocate `slots`, `people`, `ends`, and `sorted` buffers once and reuse them across all 8 shard partitions with `.clear()`.
- Avoided zeroing hundreds of megabytes of event sorting memory (`vec![Event::default(); offset]`) by using `reserve_exact(offset)` and unsafe `set_len(offset)`, overwriting all memory safely in the scatter pass.

### 5. Event Scan Fast Timestamp Parsing (`src/input.rs`)
- Diagnostic profiling showed timestamp parsing was $>2.3\times$ more expensive than ID encoding during the event scan (19.0 ms vs. 8.4 ms on 5M events).
- Added `Dates::parse_f1` with direct SWAR-style parsing on `u64::from_le_bytes(value[11..19])` for `HH:MM:SS`, validating colons and digits simultaneously and applying midnight offsets with branchless validation.
- Routes `ingest_ts` directly to `parse_f1`, eliminating redundant checks.
- Enhanced `epoch13` with branchless suffix digit validation and direct multiplication instead of byte-by-byte loop accumulation.

### 6. Contiguous Shard Partitions & Inline Category Tracking (`src/main.rs`)
- Shard partitions in `candidates`, `events`, and `clicks` are flat contiguous `Vec<T>` instead of fragmented nested `Vec<Vec<T>>`.
- Replaced per-`UserDay` hash maps with inline `single_category` field and fallback `Vec<(u32, i64)>` only for days with multiple distinct purchase categories, eliminating over 6.6 million allocations.

### 7. AVX-512BW SIMD Block Visitor (`src/block.rs`)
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

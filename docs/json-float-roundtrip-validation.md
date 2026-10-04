# JSON f64 roundtrip precision fix and compatibility record

Date: 2026-10-04 (UTC). Local baseline: `15d92bfa62664ba50575352ff0d208d810958f8d`.
Scope: approved local parser-correctness follow-up, not Phase 4 or a server rerun.

## Real failure motivating the fix — dataset not accepted

The parent supplied the successful CI run `37121041321` and the subsequently approved server extraction/failed Validator evidence in `.work/actions/37121041321/server-evidence/validation-failure.json`. The worker read that local evidence only; no SSH/server access or writes were performed.

The old build extracted 818 of 852 planned patches (train/val/test 713/39/66), with 34 Image-nodata rejections. Independent Validator then failed at patch `f39ec852d4a6c09b12317208fed49e800f396647d473791383e5765a1b12c492`, reporting `delivered label class statistics mismatch`. The parent's read-only diagnosis found delivered Label pixels equal to the canonical cache window and actual/plan histogram `[19683,1177,241284]`. Valid count is 242461 of 262144 pixels:

- Exact integer-derived f64 and raw candidate decimal: `0.9249153137207031`, bits `4606506116069720064`.
- Persisted old plan decimal: `0.9249153137207032`, one ULP higher, bits `4606506116069720065`.
- Difference: `1.1102230246251565e-16`.

The default `serde_json` f64 parser moved the correctly serialized candidate by one ULP on loading it into the planner. Extraction persisted that altered ratio to Parquet; strict actual-pixel statistics validation correctly caught the discrepancy. **Full real dataset pixel/spatial validation remains FAILED, not completed.** The old server dataset and work artifacts remain frozen; these local tests do not change their acceptance status.

The parent subsequently supplied a read-only Python audit of all 852 frozen-plan rows against integer-derived ratios: **86 mismatches**, distributed as train 61, test 15, val 10. SQLite records 818 `COMPLETED` extraction tasks and 34 `SKIPPED`, with the Validator run `FAILED`. The physical dataset has 818 paired patch files, totaling approximately 1,515,435,117 bytes. These are parent-reported real evidence, not a new worker measurement or acceptance. The discrepancy is not confined to the first failing patch: neither revalidating the old dataset with the new parser nor patching one row is a migration. Preserve all failure data and require fresh planning/output after separately approved deployment.

## Minimal implementation

Enable `serde_json = { version = "1.0.151", features = ["float_roundtrip"] }` in `Cargo.toml`. The locked crate version, `Cargo.lock`, package version, and JSON schema versions remain unchanged. This adds no package/dependency installation or serialization-format redesign. `cargo tree --locked --offline -e features -i serde_json` confirms the feature on version 1.0.151.

No production Rust code was changed. In particular, Validator's manifest/task comparisons and integer-derived Label-ratio equality remain strict; no tolerance, rounding, epsilon, or histogram suppression was introduced. RGB aliases/unknown colors/alpha, bounded production IO, Image source pixels, split policy, CLI/Clap, logging, and tracing/OpenTelemetry remain unchanged.

## Regression evidence

### Numeric boundary tests (`tests/json_float_roundtrip.rs`)

- `real_patch_valid_ratio_survives_typed_and_value_json_records_bit_exactly`: reproduces the exact failing integer fraction in a typed JSON record and `Value`, verifies the emitted original decimal, and compares `to_bits()`. It also proves the already-rounded old decimal remains one ULP higher with the corrected parser; the fix is not a historical-data repair.
- `every_512_squared_patch_ratio_roundtrips_without_accumulating_records`: sweeps every `k / 262144` for k=0..262144 (262145 values), serialization followed by typed f64 `from_str`/`from_slice`/`from_reader`, `Value` `from_str`/`from_slice`, and `from_value`. All comparisons use exact bits. Only one scalar JSON representation is processed at a time; memory does not grow with the number of cases.
- `finite_json_floats_roundtrip_across_sign_geospatial_scale_and_exponent`: signed zero, positive/negative geospatial magnitudes, 0.1, the one-ULP delta, negative real ratio, tiny/large exponents, positive/negative minimum normal/subnormal and maximum finite values, plus a deterministic 4096-pattern finite-bit sweep.

Before enabling the feature, all three tests failed (exit 101), including the real ratio's one-ULP drift, a sweep failure at `0.009014129638671875`, and incorrect parsing of `1.1102230246251565e-16`. After enabling it, all three pass in debug and release.

### Actual pipeline boundary test (`tests/discover_cli/float_roundtrip.rs`)

`real_valid_count_roundtrips_from_512_patch_scan_to_plan_manifest_and_strict_validator` generates three separate 512×512 Image/Label scenes, all using the real histogram and all eight source RGB colors. Labels are generated row-by-row. The requested three-class business template is used with temporary fixture paths, 4096 units, 512 m guard, and the existing positive split ratios. Three separated scenes preserve the current configuration/planner requirement for three positive splits and spatial assignment groups; zero-ratio/single-split support was not added.

The test verifies:

- `dry-run` creates no delivered Image patches.
- Raw candidate JSON has the original decimal; typed `CandidateRecord` and `Value` preserve ratio bits, valid count, and canonical histogram.
- Frozen raw plan JSON, typed `ExtractionTask`, and Parquet f64 fields preserve the same bits and canonical integer statistics.
- Exactly one patch is delivered per train/val/test, with each actual Label pixel and actual histogram checked against independent canonical expectations.
- `extract`, standalone `validate-base`, full `run` with registered output recovery, and subsequent validation succeed; frozen plan bytes stay unchanged.
- Genuine synthetic manifest ratio tampering by one ULP, histogram tampering, and delivered Label pixel tampering all still fail with nonzero Validator status. Only this newly generated three-patch fixture is manipulated by negative tests; its originals are restored and a final Validator succeeds. No historical or server dataset is edited.

Before the feature change, the pipeline test failed on the exact typed candidate ratio bits (exit 101). Afterward it passes in debug and release. Existing multi-split, alias mapping, unknown-color, threshold, geometry/guard, recovery, and output/statistics tamper tests also remain in the passing full suite.

## Identity and compatibility audit

| Boundary | Effect and safety |
|---|---|
| TOML configuration and `config_hash` (`src/config.rs`) | Configuration parsing still uses TOML. `ContentPolicy` JSON serialization is unchanged; `float_roundtrip` corrects JSON deserialization, not serialization. Hash format/schema remain unchanged. Golden legacy hash and the three-class template hash are identical before/after. |
| Source fingerprints (`src/config.rs`, `src/discovery.rs`) | Path/stat/checksum inputs and algorithms are unchanged; numeric JSON decoding is not part of these fingerprint digests. Source Image metadata is still read from GDAL. |
| Candidate/unit/plan JSON (`src/candidate_scan.rs`, `src/split_plan.rs`) | Persisted f64 ratios and geometry now load faithfully. Fresh frozen plan bytes can differ from old plans whose fields were reserialized after inaccurate parsing. Plan file SHA-256 continues to bind actual bytes; corrected geometry may also affect boundary decisions where prior parsing moved coordinates. Split algorithm and geometry tolerances were not changed. |
| Label cache stamps (`src/label_cache.rs`) | Configuration/source identities and comparisons are unchanged. Serialized GeoTransform now reloads faithfully for comparison with GDAL metadata. Existing malformed/incompatible stamps are not granted new exemptions. |
| Manifest/Validator/stats (`src/manifest.rs`, `src/validator.rs`, `src/plan_stats.rs`) | Ratios reach binary Parquet without candidate-parser drift. Typed and `Value` JSON readers share the corrected parser. All count, ratio, file-hash, source, pixel, and spatial checks retain their existing behavior. |
| Checkpoint/persistent state (`src/recovery.rs`, `src/state_store.rs`) | Checkpoint context still binds configuration hash, source fingerprints, plan/rejection SHA-256, and exact work/output roots. Context fields are integer/string/path identities, not pixel ratios. No marker/state version or adoption rule changed. The parser fix alone does not identify or invalidate every previously rounded numeric record by its unchanged configuration hash. |

**Migration for an affected run is a fresh execution, not recovery repair.** Preserve old work, plan, stats, Parquet, registered output/checkpoint, and evidence unchanged. After separate publication/deployment/rerun approval, choose new, non-overlapping `work.root` and `output.root`, rescan/replan with the fixed binary, extract, and independently validate. Do not rewrite old numeric fields or hashes, mix a new plan with an old registered output, or assume a matching configuration hash makes an older plan accurate. An old plan spelling `0.9249153137207032` remains wrong for this histogram and strict Validator should still reject it; the 86 audited mismatches cannot be repaired by merely revalidating the old dataset with a new parser or patching the first failing row. There is no automatic adoption, migration, or rewriting feature in this change.

## Commands and actual outcomes

Verbose local logs are under `/tmp/uhr-float-roundtrip-*.log`.

| Command | Actual outcome | Log suffix |
|---|---|---|
| `cargo test --test json_float_roundtrip --locked --offline` before feature | Expected regression failure: exit 101, 0 passed/3 failed | `before-tests.log` |
| `cargo test --test discover_cli --locked --offline real_valid_count_roundtrips` before feature | Expected regression failure: exit 101, exact candidate ratio differs by one ULP | `before-pipeline.log` |
| `cargo test --test json_float_roundtrip --locked --offline` after feature | Pass: 3 tests, including all 262145 ratios | `numeric-tests.log` |
| `cargo test --test discover_cli --locked --offline real_valid_count_roundtrips` after feature | Pass: real-count pipeline and negative integrity checks | `pipeline-tests.log` |
| `cargo fmt --all` | Pass; format applied | No output |
| `cargo fmt --all -- --check` | Pass | `fmt.log` |
| `cargo clippy --all-targets --locked --offline -- -D warnings` | Pass; no warnings | `clippy.log` |
| `cargo test --all-targets --locked --offline` | Pass: 107 tests (43 library, 3 Clap, 53 CLI/GDAL, 3 numeric, 3 OTLP, 2 examples) | `full-tests.log` |
| `cargo build --release --locked --offline --bin uhr-preprocessor --examples` | Pass | `release-build.log` |
| `cargo test --release --test json_float_roundtrip --locked --offline` | Pass: 3 tests | `release-numeric-tests.log` |
| `cargo test --release --test discover_cli --locked --offline real_valid_count_roundtrips` | Pass: pipeline/integrity test | `release-pipeline-tests.log` |
| `target/release/uhr-preprocessor check-config --config examples/fixture.toml` | Pass; legacy hash `0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37` unchanged | `legacy-check.log` |
| `target/release/uhr-preprocessor check-config --config examples/gfice-three-class.toml` | Pass; hash `1db5c0fff0c036d7e5cf162fd33e7d2d437311b09cb7b9826e8e66ad7867fb0a` unchanged | `alias-check.log` |
| `cargo tree --locked --offline -e features -i serde_json` | Pass; confirms version 1.0.151 and float_roundtrip | `feature-tree.log` |
| `git diff --check` | Pass | No output |
| `git diff --cached --name-only` | Empty; no staged files | No output |

The before-feature failures are deliberately retained evidence of the bug, not waived final checks. All final checks pass; all three OTLP tests passed locally without loopback failures. `Cargo.lock` has no changes and all Cargo checks used `--locked --offline`. No dependency installation, SSH/server operations, staging, commit, or push occurred.

## Parent review

The parent reviewed the dependency feature and new regression tests, confirmed that `src/validator.rs` is unchanged, and re-ran `cargo test --test json_float_roundtrip --locked --offline`, `cargo test --test discover_cli --locked --offline real_valid_count_roundtrips`, `cargo fmt --all -- --check`, and `git diff --check`; all passed. The full 107-test, Clippy, and release evidence above was also inspected. No additional subagent or server operation was performed during this review.

## Limits, TODOs, and next step

- **TODO:** approved publication and new 22.04/24.04 Actions/ABI/runtime gates. The prior CI result for the old build is not acceptance of this fix; this worker did not execute a new Ubuntu 22.04 compatibility build.
- **TODO:** separately approved deployment and fresh-work/fresh-output real-data rerun, including complete independent pixel/spatial validation. The frozen real dataset remains unaccepted after its failed Validator; synthetic and release regression success must not be substituted for real acceptance.
- No throughput/RSS acceptance was added. Numeric sweep memory is bounded by construction, but no process-resource benchmark was performed.
- Existing real production-scale, Phase 2/3/4, and first-version DoD TODOs remain in force. Next step is parent review and approved publication/CI only; server deployment/rerun requires its own approval.

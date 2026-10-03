# P1.1/P1.3 extension: exact RGB aliases per canonical class

Date: 2026-10-03. Baseline: `4f083a8370275c22ff3904737855df9bf351f205`.

## Delivered contract and scope

- Retain `Class.rgb: [u8; 3]` as the primary metadata/display and accepted input color. Add optional `rgb_aliases: Vec<[u8; 3]>`, defaulting to empty and omitted from serialization when empty.
- Validate primary and alias colors in one global uniqueness set. Duplicate aliases, aliases equal to their own primary, alias/primary conflicts in either class order, and cross-class alias conflicts fail. IDs/names remain unique and IDs consecutive from zero; malformed or out-of-range triples fail parsing.
- Sort aliases before policy hashing, lookup construction, and metadata publication. Alias ordering has no semantic effect; additions, removals, edits, and class reassignment change content identity. The existing content-policy/schema versions remain unchanged because this is an optional, backward-compatible field; the class serialization itself carries the new policy content.
- Extend only the label-cache lookup construction. Ordinary RGB/RGBA row decoding and Adam7 pass-row decoding are unchanged: exact lookup, alpha ignored, bounded rows/windows, and unknown-color rejection. No image pixels, split algorithm, extraction/telemetry strategy, or dependencies changed. This is not Phase 4.

### Business policy

`examples/gfice-three-class.toml` supplies the requested eight-color mapping:

| Input RGB | Source meaning | Canonical output |
|---|---|---|
| `[0, 0, 0]` | land | land `0` |
| `[0, 255, 0]` | water | water `1` |
| `[0, 255, 255]` | shore_ice | ice `2` (primary/display) |
| `[0, 0, 255]` | other_ice | ice `2` (alias) |
| `[255, 255, 255]` | snow_covered_ice | ice `2` (alias) |
| `[255, 0, 255]` | stream_ice | ice `2` (alias) |
| `[255, 255, 0]` | ice_in_river | ice `2` (alias) |
| `[255, 0, 0]` | ice_outside_river | ice `2` (alias) |

The template selects `valid_classes = ["water", "ice"]`, `min_valid_ratio = 0.25`, `max_nodata_ratio = 0.1`, 512×512 patches/strides, 4096×4096 spatial units, a 512 m guard, 80/10/10 ratios, seed 7, and augmentation `none`. Generic input directories must be replaced with verified, aligned pairs; choose an appropriate metric planning CRS for geographic/mixed-CRS sources. The template's configuration check is not an input-raster or business-split acceptance.

## Identity and downstream audit

- `src/config.rs`: normalized class serialization participates in `ContentPolicy` SHA-256. The empty field is skipped, preserving old policy bytes. Before editing, the legacy example returned hash `0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37`; a golden regression and the final release CLI return the same hash.
- `src/label_cache.rs`: the only production RGB lookup now chains each primary with its aliases. Cache stamps and `verified_cache_path` already compare the full configuration hash, so incompatible mappings are stale and require rebuilding.
- `src/candidate_scan.rs`: reads canonical IDs only. Histogram size is canonical class count; valid IDs resolve canonical names, so alias pixels are combined automatically without extra statistics aggregation.
- `src/split_plan.rs`, `src/extraction.rs`, `src/validator.rs`, `src/plan_stats.rs`: existing scan/plan/dataset/manifest policy-hash checks propagate alias identity. No parallel RGB lookup or alias-ID system exists downstream. Validator still independently reopens patches and compares source Image/cache Label windows, histograms, and spatial isolation. Tests also independently assert expected canonical values from the eight source colors.
- `src/extraction.rs`: `classes.json` serializes the normalized `config.classes`, including nonempty aliases. Manifest and plan histograms remain three-element canonical arrays, and manifest policy hashes remain the same loaded content hash.
- `src/recovery.rs`, `src/state_store.rs`: existing configuration identity isolates checkpoint reuse and persistent contexts. Reordered aliases safely reuse registered output; reassigning an alias cannot reuse an incompatible frozen plan or validate the old delivered dataset.

## Test evidence

Added three configuration unit tests:

1. `rgb_aliases_preserve_legacy_serialization_and_policy_hash`: omitted/empty aliases, old class JSON shape, frozen pre-change hash.
2. `rgb_aliases_normalize_order_and_change_content_identity`: normalized serialization/hash, additions/removals/edits/reassignment.
3. `rgb_aliases_reject_duplicates_conflicts_and_malformed_triples`: own primary, both alias/primary directions, repeated/cross-class aliases, invalid channel ranges/lengths.

Added three source-named CLI integration tests in `tests/discover_cli/rgb_aliases.rs`:

1. `prepare_labels_maps_all_eight_rgb_colors_in_plain_and_adam7_rgb_and_rgba`: ordinary RGB/RGBA and Adam7 RGB/RGBA all produce the same UInt8 pixels/GeoTIFF bytes, dtype, CRS, and transform. Alpha independently varies among 0/1/254/255. Removing red's alias reports the exact unknown RGB and count (`[255, 0, 0]: 8`) in every variant, preserves prior cache and stamp, and leaves no temporary TIFF.
2. `rgb_aliases_merge_histograms_at_threshold_equality_through_dry_run_and_run`: 64×64 fixture, 8×8 patches/32×32 spatial units. Each candidate has histogram `[48, 2, 14]`, valid count 16, and ratio exactly 0.25, accepted at equality. Dry-run sees 64 candidates and aggregate histogram `[3072, 128, 896]`, does not create Image patches, and plans all three nonempty splits. Full `run` plus standalone `validate-base` pass. Published class metadata, stats, Parquet histogram/ratio fields, and every delivered Label pixel are checked against canonical expectations.
3. `rgb_alias_order_reuses_cache_and_plan_but_mapping_edits_reject_stale_artifacts`: reordered aliases preserve hash/cache/stamp/frozen tasks and support registered extraction recovery plus Validator. Moving red from ice to land changes the hash; verified-cache, plan, extract, and Validator reject stale policy. Label preparation rebuilds the stamp and verifies every changed pixel.

Updated `prepare_labels_uses_uint16_for_class_256` to exercise both a primary RGB and an alias mapping to ID 256. Original one-color mappings, alpha-only behavior, spatial leakage, recovery, nodata/masks, mixed bands, and bounded-memory regressions continue in the full suite.

The two new 16×16 Adam7 PNGs have a reproducible Python-standard-library generator: `python3 tests/fixtures/generate_rgb_aliases.py`. Test fixtures may construct tiny complete buffers; production decoders were not changed and do not construct full-image buffers.

## Commands and actual results

All commands were local/offline; no package installation, SSH, server access, deployment, staging, commit, or push was performed. Verbose outputs are in temporary logs, not versioned runtime artifacts.

| Command | Actual result | Log |
|---|---|---|
| `cargo run --locked --offline -- check-config --config examples/fixture.toml` (before edits) | Pass; captured legacy hash above | `/tmp/uhr-rgb-alias-baseline.log` |
| `python3 tests/fixtures/generate_rgb_aliases.py` | Pass; generated tiny Adam7 RGB/RGBA fixtures | No output |
| `cargo test --lib --locked --offline rgb_aliases` | Pass; 3 new configuration tests | `/tmp/uhr-rgb-alias-config-tests.log` |
| `cargo test --test discover_cli --locked --offline rgb_aliases` | Pass; 3 new integrated mapping/pipeline/reuse tests | `/tmp/uhr-rgb-alias-integration-tests.log` |
| `cargo fmt --all` | Pass; formatting applied | No output |
| `cargo fmt --all -- --check` | Pass | `/tmp/uhr-rgb-alias-fmt.log` |
| `cargo clippy --all-targets --locked --offline -- -D warnings` | Pass; no warnings | `/tmp/uhr-rgb-alias-clippy.log` |
| `cargo test --all-targets --locked --offline` | Pass; 103 tests: 43 library, 3 Clap, 52 CLI/GDAL, 3 OTLP, 1 pressure example, 1 profile example | `/tmp/uhr-rgb-alias-full-tests.log` |
| `cargo build --release --locked --offline --bin uhr-preprocessor --examples` | Pass | `/tmp/uhr-rgb-alias-release-build.log` |
| `target/release/uhr-preprocessor check-config --config examples/gfice-three-class.toml` | Pass; 3 classes, hash `1db5c0fff0c036d7e5cf162fd33e7d2d437311b09cb7b9826e8e66ad7867fb0a` | `/tmp/uhr-rgb-alias-template-check.log` |
| `target/release/uhr-preprocessor check-config --config examples/fixture.toml` | Pass; unchanged legacy hash | `/tmp/uhr-rgb-alias-legacy-check.log` |
| `git diff --check` | Pass | No output |
| Direct terminal-output macro search in `src/` and `tests/` | No prohibited matches | No output |
| `git diff --cached --name-only` | Empty; no staged files | No output |

All three OTLP/HTTP tests passed in the current environment. There were no network/loopback restrictions or failed checks to waive in this run; OTLP fixtures only used their existing local test receivers. No remote collector was contacted.

## Parent review and Ubuntu 22.04 compatibility gate

The parent reviewed the production diff and downstream RGB consumers, and re-ran all six new RGB-alias unit/integration tests plus fmt and diff checks locally; all passed. No additional reviewer subagent was launched.

The parent then used the pre-existing Ubuntu 22.04 rootfs and Rust toolchain with bubblewrap (offline; no dependency installation) to run `/tmp/uhr-jammy/build.sh` against the changed checkout. Log: `/tmp/uhr-rgb-alias-jammy-validation.log`. Actual results: GDAL 3.4.1; all 103 tests including OTLP passed; Clippy `-D warnings`, release build, ELF ABI check, and the mixed 3/4/5-band 170-patch dry-run/extract/Validator/recovery smoke passed. This supplements, rather than substitutes for, the synthetic eight-color mapping tests executed in that same environment.

Server-compatible candidate: `target/ubuntu-22.04/release/uhr-preprocessor`, 23,782,736 bytes, SHA-256 `88cb5fe9b03c0e7b5a8c93d9b0896e5cc0a4de3d0f7a4390fc079a1b0ade9e1e`; dynamic GDAL `libgdal.so.30`, SQLite `libsqlite3.so.0`, maximum required glibc 2.35, no RPATH/RUNPATH. Version remains 0.1.0, so the artifact digest and source diff distinguish it from the existing deployment.

A read-only SSH preflight confirmed the target server is x86_64/glibc 2.35/GDAL 3.4.1, has approximately 144 GiB free, and `/home/lhx/uhr-tests/gfice-2pair-01` does not exist. No server writes, upload, installed-binary replacement, or production-data processing were performed. Uploading the candidate as an independent test binary requires user approval; full extraction remains a separate approval gate.

## Limits and next step

- Tests use synthetic rasters, not production data. **TODO:** real eight-color dataset pixel/alignment/CRS compatibility, actual 512 m guarded split feasibility, and production-scale RSS/throughput acceptance. No new large-image memory claim is made.
- Prior P2.4/P3 real-data and Phase 4/first-version DoD TODOs remain unchanged; this extension does not satisfy those phase exits.
- Public Rust callers constructing `Class` literals must initialize the new field (typically `rgb_aliases: vec![]`); no existing repository literals required migration. Existing TOML and no-alias JSON remain unchanged.
- Parent code review and Ubuntu 22.04 compatibility checks passed as recorded above; this was not a separate independent-reviewer run. Next step: obtain user approval to upload an independent test binary and execute the previously approved two-pair dry-run using the confirmed three-class policy and an appropriate metric planning CRS. Remote operations remain the parent/user's responsibility.

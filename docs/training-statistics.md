# Training image statistics

## Purpose and statistical population

Dataset generation writes `metadata/training_stats.json` alongside the existing manifest and business statistics. This is dataset content metadata, not a runtime metric. `metadata/stats.json` references the file, and SQLite records its path and SHA-256 as an extraction artifact. `run.json` and OpenTelemetry retain their existing provenance and runtime-measurement roles.

Only successfully delivered Train base patches contribute. Val/Test, image-nodata rejections, and synthetic samples do not contribute. Each included image pixel has equal weight; patch means and standard deviations are not averaged with equal patch weights. All label classes, including background, contribute at valid image pixels. `valid_classes` still controls patch selection and does not select normalization pixels.

A common validity mask excludes a pixel from every band and the training class histogram when any image band has nodata, an invalid GDAL mask, NaN, or infinity. Int64/UInt64 nodata comparisons use the original integer type. Dataset-level `NODATA_VALUES` tuples are preserved in output TIFF metadata so GDAL derives the same tuple mask on readback; extraction and Validator check this metadata. Legitimate zero values remain included. Infinity is additionally excluded from statistics without changing the existing image-nodata patch-acceptance rule. Consequently, the statistics excluded-pixel count is not necessarily the image-nodata count.

Statistics describe the values stored in the TIFF, not scaled reflectance or normalized values. The generator neither divides by a dtype maximum nor applies GDAL scale/offset. It does not change image or label pixels. Training code must use the same value domain, exclude or separately fill invalid pixels, and reuse the Train parameters for Val/Test.

## Channel layout declaration

Without a declaration, `per_scene` contains statistics for each scene that delivered Train patches, and `global_train` is null. Scenes that delivered no Train patches are absent from `per_scene`. Equal band counts do not establish equal spectral meaning.

To also calculate one dataset-wide training population, explicitly declare the shared ordered layout:

```toml
[training_statistics]
band_names = ["red", "green", "blue", "nir"]
```

The example names are illustrative and must be replaced with verified source channel names and order. Names must be nonempty, unique, and have no leading or trailing whitespace. Discovery rejects any scene whose band count differs from the declaration, before label preparation. The declaration is the operator's assertion that channel meanings and raw-value units are compatible; the program cannot infer sensor or spectral compatibility. Per-scene dtype metadata remains available. Mixed 3/4/5-band datasets can still be generated without a shared declaration.

The declaration participates in the content-policy hash, including channel order. Omitting the section or using an empty section preserves the pre-existing policy hash. Adding, renaming, or reordering declared channels requires a matching cache/scan/plan context; incompatible registered output/checkpoint contexts are not adopted. There is no channel reordering, selection, or resampling feature in this change.

## Output schema

The training statistics schema is version 1. Top-level fields are:

| Field | Meaning |
| --- | --- |
| `schema_version`, `algorithm_version` | Output contract and deterministic accumulation algorithm |
| `config_hash`, `plan_sha256` | Content policy and frozen task-file identity |
| `scope` | `completed_train_base_patches` |
| `value_domain`, `scale_offset_applied` | Stored raw values; scale/offset not applied |
| `std_ddof` | `0`, population rather than sample standard deviation |
| `band_index_base` | `1`, matching GDAL band order |
| `pixel_policy`, `class_policy` | Common valid-image mask and all canonical label classes |
| `precision` | Float64 accumulation and large-integer precision limitation |
| `band_names` | Declared ordered channel names, or null |
| `global_train` | Merged Train population for an explicitly declared layout, or null |
| `global_unavailable_reason` | Explanation when no layout was declared |
| `per_scene` | Scene ID to Train-population statistics |

Each population records `patch_count`, `valid_pixel_count`, `excluded_pixel_count`, `class_histogram`, `class_ratio`, and an ordered `bands` array. Class arrays use the canonical class-ID order from `metadata/classes.json`. Per-scene populations additionally record their source fingerprint and ordered band dtypes. Class frequencies use the common valid image pixels and can differ from existing label-only frequencies in `stats.json`.

Each band records `index`, `count`, `mean`, `std`, `min`, `max`, `constant`, and `normalization_available`. Every band in a population has the same count because the validity mask is common. Constant populations retain their real mean/min/max and `std = 0`; `constant` is true and `normalization_available` is false. For an empty population, count is zero and mean/std/min/max/constant are null; class ratios are also null. No epsilon, NaN, or invented fallback statistics are serialized. A dataset can still be delivered with no usable normalization pixels; the false availability flag must be honored by the training consumer.

For a band with `normalization_available = true`, use `(raw - mean) / std`. Constant channels and empty populations require an explicit training-side policy. If a training loader first applies an affine value transform, transform the mean and standard deviation into that same domain before normalizing. Class histograms are provided without automatically choosing a loss-weight formula.

Accumulation and reported extrema use `f64`. Int64/UInt64 values outside ±2^53 may lose integer precision in statistics; extrema are therefore not guaranteed exact integers in that range. The original integer output pixels and integer nodata comparisons remain unchanged. Non-finite arithmetic or count overflow fails extraction instead of publishing misleading statistics.

## Execution, memory, and recovery

Welford accumulation processes actual output values in each patch's fixed pixel order. Chan merging combines patch moments in immutable plan order. Both per-scene and global populations merge individual patch summaries; the global result is not assembled by merging arbitrary worker or scene aggregates. Thus worker count, chunk boundaries, and completion order do not change the result.

Extraction uses the existing typed output-readback buffers for statistics. Only the current patch retains a validity mask, and only small per-band/class summaries enter the bounded result queue. The extraction admission estimate includes the additional mask workspace, queued summaries, per-scene/global accumulators, and report workspace. This remains an admission estimate, not a hard process-RSS bound. Metadata scales with scenes, bands, and classes rather than the number of pixel windows.

A retry retains only its successful result. When an existing pair fails recovery verification, its partial statistics are reset before regeneration. Registered valid pairs are verified and counted again when rebuilding the aggregate, without rewriting their pixels. There is no saved global sum to increment across restarts, so repeated recovery does not double-count patches. Normal extraction publication remains transactional at the dataset-directory level.

`dry-run` does not read image pixels and records training statistics as `not_computed`. The independent Validator rebuilds the mask from delivered Train images, observes their typed pixel buffers and delivered labels, and recomputes the report in the same fixed order. Every serialized field must match; there is no new tolerance or weakening of existing pixel, histogram, ratio, source, or spatial checks.

Existing registered outputs without the statistics file fail the new validation contract until an `extract` recovery pass verifies their pairs and rebuilds metadata. Unregistered outputs remain protected from adoption. This compatibility path does not repair numerically incorrect old frozen plans: affected historical runs must stay preserved and use fresh work/output roots as described in [JSON precision compatibility](json-float-roundtrip-validation.md).

## Unlabelled pretraining

The image-only workflow writes the same training-statistics schema and uses the same moments, raw-value domain, common valid-pixel policy, and channel-layout declaration. Its population is completed pretraining base patches, with `scope=completed_pretrain_base_patches`. Per-scene source fingerprints, dtype lists, counts, and band statistics use the same fields. A shared layout permits `global_train`; the default remains per-scene statistics.

For this workflow, `class_policy=not_applicable_unlabelled`, and population class histograms and ratios are null. Manifest label-only and unperformed spatial-allocation fields are also null. The single-split report retains the common patch/pixel/base/augmentation counts and nodata-distribution fields. See [unlabelled pretraining](unlabelled-pretraining.md) for the `pretrain-2` Manifest, commands, and registered-output metadata upgrade. The [statistics alignment validation](pretrain-statistics-alignment.md) records exact cross-workflow tests and independent full-pixel checks on the 123-scene server dataset.

## Validation record

Local validation on 2026-10-20 used system GDAL 3.8.4. No production data, remote deployment, dependency changes, or Git commits were involved.

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --all-targets --locked --offline -- -D warnings` | Passed |
| `cargo test --all-targets --locked --offline` | Passed: 117 tests, comprising 47 library, 3 Clap, 59 CLI/GDAL, 3 numeric, 3 OTLP, and 2 example tests |
| `cargo test --test discover_cli --locked --offline training_statistics` | Passed: 6 targeted integration tests |
| `cargo build --release --locked --offline --bin uhr-preprocessor --examples` | Passed |
| `cargo test --release --test discover_cli --locked --offline training_statistics` | Passed: the same 6 integration tests |
| `/usr/bin/python3 -s scripts/smoke_binary.py "$PWD/target/release/uhr-preprocessor"` | Passed: 170 patches, mixed 3/4/5 bands, dry-run/extraction/Validator/recovery, constant-band statistics, and unchanged statistics after recovery |
| `target/release/uhr-preprocessor check-config --config examples/fixture.toml` | Passed; legacy policy hash remains `0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37` |
| `target/release/uhr-preprocessor check-config --config examples/gfice-three-class.toml` | Passed; policy hash remains `1db5c0fff0c036d7e5cf162fd33e7d2d437311b09cb7b9826e8e66ad7867fb0a` |
| `git diff --check` | Passed |

New unit coverage checks unequal sample counts, population variance, min/max, masked background frequencies, legitimate zero, constant/empty populations, non-finite values, arithmetic overflow, and layout configuration identity. The Float32 integration fixture uses all-band nodata rules, NaN, infinity, an explicit dataset mask, non-identity GDAL scale/offset, and an entirely rejected Train patch. Independently calculated expected Train moments match generated statistics. One-, two-, and four-worker output statistics are byte-identical; removing metadata and recovering preserves valid image mtimes and rebuilds identical statistics. Changes to mean by one ULP, standard deviation, or count fail validation. Two-scene tests verify weighted global mean/variance, and fresh-path regeneration after changing only Val/Test pixels leaves all fitted Train parameters unchanged. Existing SIGKILL and corrupted-pair recovery comparisons include the new metadata file. A tuple-mask regression first failed at Validator because output TIFFs lost dataset-level `NODATA_VALUES`; preserving and checking that metadata makes generation and recovery pass with the expected valid/excluded counts.

TODO: production-scale RSS/throughput and checksum costs with this added computation, real sensor/channel-layout confirmation, Ubuntu 22.04/GDAL 3.4 compatibility and remote CI/runtime gates, and real-data regeneration followed by complete independent validation. The local runtime smoke used an installed development environment, not a new runtime-only container. This extension does not complete Phase 2/3 real-data exits, Phase 4, or the PRD's full first-version definition of done.

# UHR-PreProcessor

An offline CLI for converting multispectral GeoTIFF images and aligned RGB PNG labels into spatially isolated semantic-segmentation datasets, with a separate image-only pretraining workflow.

## Features

- Exact RGB-to-class mapping, including multiple input RGB aliases per canonical class, with georeferenced UInt8/UInt16 label caches. Unknown colors are rejected; alpha is ignored.
- Deterministic train/validation/test allocation by spatial units and overlapping scene groups, with full-patch footprint and guard-distance checks.
- Window-based extraction preserving each image's band order, data types, pixel values, and georeferencing. Label coverage and image nodata thresholds filter patches.
- Parallel extraction with bounded queues and byte-weighted memory admission; SQLite-backed execution state, retries, and checkpoint recovery.
- Dry-run estimates, Parquet manifests, JSON metadata, and independent validation against source pixels and cross-split spatial isolation.
- Pixel-weighted per-band training mean/std/min/max and masked class frequencies, with deterministic parallel/recovery aggregation.

Current support is limited to non-overlapping patch grids with partial edges discarded and `augmentation.mode = "none"`. Split ratios are targets, not guaranteed patch proportions. Extraction fails if any required split has no usable patches after spatial guarding. Spatial validation currently supports at most 250,000 delivered patches.

For unlabelled imagery, use the independent `plan-pretrain`, `pretrain`, and `validate-pretrain` commands with the [image-only configuration](examples/unlabelled-pretrain.toml). They preserve all source bands and native pixel geometry, ignore accompanying `_mask.tif` labels, and produce a single `pretrain` set with per-patch GSD, spatial extents, and raw-value per-scene mean/std/min/max. The common Manifest columns and statistics conventions match the labelled workflow; label-only fields are null. See [unlabelled pretraining](docs/unlabelled-pretraining.md) for filtering, recovery, and output contracts.

## Build

Requires a Rust toolchain supporting edition 2024, `pkg-config`, and GDAL/SQLite development libraries. On Ubuntu:

```sh
sudo apt-get install pkg-config libgdal-dev gdal-bin libsqlite3-dev
cargo build --release --locked --bin uhr-preprocessor
```

The executable is `target/release/uhr-preprocessor`. Examples below use this path; an installed binary can be invoked as `uhr-preprocessor`.

For distribution-specific binaries and runtime dependencies, see [binary installation](docs/binary-distribution.md). Binaries must match the target system's GDAL ABI.

## Configure

Pair images and labels by filename stem, for example `images/scene_01.tif` and `labels/scene_01.png`. Labels must already be pixel-aligned with their images and have matching dimensions; dimension checks do not establish registration accuracy.

Create `config.toml` using the following illustrative policy. Replace the class mapping, paths, and thresholds with values appropriate for your dataset. Relative paths resolve from the configuration file's directory; input directories must exist, and input, output, and work paths must not overlap.

```toml
[input]
images_dir = "images"
labels_dir = "labels"
fingerprint_mode = "metadata" # Use "checksum" for source-content SHA-256 checks.

[classes]
valid_classes = ["building"]
mapping = [
  { id = 0, name = "background", rgb = [0, 0, 0] },
  { id = 1, name = "building", rgb = [255, 0, 0] },
]

[patch]
width = 512
height = 512
stride_x = 512
stride_y = 512
min_valid_ratio = 0.25

[spatial]
mode = "spatial_unit"
unit_width = 4096
unit_height = 4096
# planning_crs = "EPSG:32633" # Set an appropriate metric CRS when required.

[split]
train_ratio = 0.8
val_ratio = 0.1
test_ratio = 0.1
seed = 7
guard_distance = { value = 512.0, unit = "meters" }

[image_filter]
max_nodata_ratio = 0.1

[augmentation]
mode = "none"

[output]
root = "dataset"

[work]
root = ".work"
```

Class IDs must be consecutive from zero and names must be unique. Each class's `rgb` is its canonical metadata/display color and an accepted input color. Optional `rgb_aliases` accepts additional exact input colors for that same class ID; it defaults to an empty list. All primary and alias RGB triples must be globally unique, including within a class: repeated aliases, aliases equal to their own primary, and cross-class conflicts are errors. Unknown RGB values still fail, even in transparent pixels; alpha remains ignored.

For example, merge the eight source colors into land `0`, water `1`, and ice `2`:

```toml
[classes]
valid_classes = ["water", "ice"]
mapping = [
  { id = 0, name = "land", rgb = [0, 0, 0] },
  { id = 1, name = "water", rgb = [0, 255, 0] },
  { id = 2, name = "ice", rgb = [0, 255, 255], rgb_aliases = [[0, 0, 255], [255, 255, 255], [255, 0, 255], [255, 255, 0], [255, 0, 0]] },
]
```

Here cyan (`shore_ice`) is ice's display color; blue (`other_ice`), white (`snow_covered_ice`), magenta (`stream_ice`), yellow (`ice_in_river`), and red (`ice_outside_river`) all produce class ID `2`. Output labels, histograms, and ratios contain only the three canonical classes, not separate alias classes. `classes.json` retains the normalized input aliases as mapping metadata. [examples/gfice-three-class.toml](examples/gfice-three-class.toml) supplies the full business policy template; replace its generic paths with verified aligned inputs and select an appropriate metric planning CRS if necessary. A successful `check-config` does not verify those inputs' raster alignment or suitability for the requested spatial split.

Alias order is normalized and does not change the policy hash. Adding, removing, editing, or reassigning an alias changes the hash and prevents incompatible cache/plan/output reuse. Omitting aliases or specifying `rgb_aliases = []` preserves the legacy serialization and policy hash.

`valid_classes` selects the canonical classes counted toward `min_valid_ratio`, including all their aliases. Patch strides must equal patch dimensions, and spatial-unit dimensions must be multiples of patch dimensions.

By default (`mode = "spatial_unit"`) each spatial unit is an assignment atom, but all units of scenes whose footprints overlap form one indivisible atom. Multi-temporal stacks of the same area therefore collapse into a single atom and cannot be split. For those inputs, use the opt-in geographic block mode:

```toml
[spatial]
mode = "geographic_block"
unit_width = 1024        # Units remain the indivisible allocation granularity.
unit_height = 1024
block_width_m = 5000.0   # Required in this mode, finite and > 0; rejected otherwise.
block_height_m = 5000.0
planning_crs = "+proj=aeqd +lat_0=40.8 +lon_0=108 +datum=WGS84 +units=m +no_defs"
```

The planning-CRS plane is divided into an origin-anchored grid of half-open blocks `[k*w, (k+1)*w)`. Each unit is placed in the block containing the centre of its planning-footprint bounding box, and an atom is all units from all scenes in one block, so co-located units from different dates share a split. Because each scene has its own unit grid, a date's unit may still fall in a neighbouring block. Any of its patches that overlap or come within the guard distance of other-split units are rejected. Scene overlap groups are ignored when forming atoms but are still reported as `scene_group_id`. The usual ordered sweep over atoms, ratio targeting, full-footprint guard filtering and `validate-base` leakage checks are unchanged. Units that straddle a block edge go entirely to one block, and patches near other-split units are rejected by the guard. `plan.json` and `split.json` assignments carry a `block_id`; the Manifest is unchanged. Use blocks well above the unit footprint plus the guard distance, and at least three non-empty blocks are required. Changing the mode or block size changes the policy hash, so `scan` must be rerun.

When inputs share a metric projected CRS, it can be used directly for planning. Geographic or mixed-CRS inputs require an appropriate metric `spatial.planning_crs`. Only planning footprints are transformed; source images are not resampled. Pixel-based guards (`unit = "pixels"`) require a shared native metric CRS.

The default fingerprint checks canonical paths, sizes, and modification times, including TIFF `.msk`/`.aux.xml` sidecars. `fingerprint_mode = "checksum"` additionally hashes source contents at the cost of extra sequential I/O. Caches, plans, and registered outputs cannot be reused across fingerprint modes.

## Run

Check the configuration, preview the dataset, then execute and validate the full pipeline:

```sh
target/release/uhr-preprocessor check-config --config config.toml
target/release/uhr-preprocessor dry-run --config config.toml
target/release/uhr-preprocessor run --config config.toml
```

`dry-run` prepares label caches and a frozen plan without extracting image patches. Its report is written to `work.root/metadata/stats.json`, including split/class distributions, rejection counts, empty required splits, and uncompressed pixel-storage estimates. Image nodata is not checked at this stage, so final patch counts may be lower.

For step-by-step execution, use the commands below in order. Every command requires `--config`; it may appear before or after the command.

| Command | Function |
| --- | --- |
| `check-config` | Validate configuration and report its content-policy hash. |
| `discover` | Inspect image/label pairs and write `work.root/scenes.json`. |
| `prepare-labels` | Convert RGB labels into class-index GeoTIFF caches. |
| `scan` | Read label windows and write candidates and spatial-unit summaries. |
| `plan` | Freeze split assignments and guard-filtered extraction tasks. |
| `extract` | Read accepted image windows and publish the dataset. |
| `validate-base` | Re-read delivered patches to verify pixels, metadata, file completeness, and spatial isolation. |
| `stats` | Validate the dataset and report its statistics. |

`run` executes `discover` → `prepare-labels` → `scan` → `plan` → `extract` → `validate-base`. `validate` is equivalent to `validate-base` in the supported base-only mode. After standalone `extract`, run `validate-base` explicitly.

```sh
target/release/uhr-preprocessor --help
target/release/uhr-preprocessor extract --help
target/release/uhr-preprocessor --version
```

Help and version requests do not load configuration. Exit codes are `0` for success, `1` for configuration or execution failure, and `2` for argument errors.

## Outputs

Under `output.root`:

- `train/`, `val/`, `test/`: paired GeoTIFF patches in `images/` and `labels/` subdirectories.
- `metadata/manifest.parquet`: patch identity, source, split, geometry, per-patch ground sampling distances (`gsd_x_m`, `gsd_y_m`), class histogram, status, and output paths. Image-nodata rejections have no output paths but retain GSD.
- Other files in `metadata/`: `dataset.json` (dataset definition), `classes.json` (class mapping), `split.json` (split policy), `stats.json` (statistics), `training_stats.json` (training normalization statistics), and `run.json` (run provenance).

Use `metadata/stats.json` for machine-readable statistics. `run.json` contains provenance, not runtime metrics. The work directory retains caches, candidates, frozen plans, and `state.sqlite`.

## Manifest Ground Sampling Distance

Every base-patch row contains required `Float64` columns `gsd_x_m` and `gsd_y_m`, in metres per pixel along the raster column and row directions. Each value is the ellipsoidal geodesic distance between points half a pixel to either side of the patch's geometric center, using the full source GeoTransform, the source CRS's geographic coordinates, and its own ellipsoid. Geographic inputs are evaluated at each patch's latitude; projected inputs include projection scale and unit conversion. These are local sampling distances on the reference ellipsoid, without terrain-height correction. Image pixels, source CRS, patch selection, split assignments, and configuration hashes remain unchanged.

The Parquet Arrow schema metadata records `uhr.manifest.schema_version = "2"`, `uhr.gsd.method = "ellipsoidal_geodesic_at_patch_center"`, algorithm version `1`, units, axis definitions, and center/endpoint conventions. `validate-base` recomputes completed-patch GSD from the delivered TIFF's transform and dimensions after checking its CRS against the source. Nodata-rejected rows are checked against their source windows. Non-finite, non-positive, or incorrect distances fail validation.

Older manifests without these columns or method metadata fail schema validation. With the original configuration, unchanged sources, frozen plan, work directory, and adjacent registration files, rerun `extract` followed by `validate-base` to rebuild metadata; valid TIFF pairs are verified and reused without rewriting. Unregistered outputs are not adopted. See [GSD definitions and validation](docs/manifest-gsd.md) for the calculation, comparison tolerance, and test results.

## Training Normalization Statistics

Supervised generation always writes `metadata/training_stats.json`. It fits per-band mean, population standard deviation (`ddof = 0`), min/max, valid/excluded pixel counts, and class frequencies using only completed Train base patches. Val/Test, rejected patches, and synthetic samples do not contribute. All label classes, including background, contribute at valid image pixels; `valid_classes` does not restrict normalization pixels.

Statistics use stored raw values, without dividing by 255/65535 or applying GDAL scale/offset. A pixel is excluded from every band and the training class histogram if any image band has nodata, an invalid mask, NaN, or infinity. Zero is valid unless declared nodata or masked. Constant bands retain `std = 0` and `normalization_available = false`; empty populations have null mean/std/min/max, not invented defaults. Accumulation uses `f64`; Int64/UInt64 values outside ±2^53 can lose integer precision in statistics, but delivered pixels remain unchanged.

By default, statistics appear under `per_scene`; `global_train` is null because channel meanings cannot be inferred from band count. To also fit a dataset-wide training normalization, explicitly assert one shared ordered channel layout:

```toml
[training_statistics]
band_names = ["red", "green", "blue", "nir"] # Replace with verified source channel names/order.
```

Names must be nonempty and unique. Every input scene must have that number of bands; matching names are the operator's assertion of compatible channel semantics and raw-value units, not an automatic sensor check. Do not use one declaration to combine incompatible sensors or 3/4/5-band inputs. The declaration participates in the content-policy hash; omitting the section preserves existing policy hashes. Adding it requires preparing a matching plan and using non-conflicting output/recovery paths.

For each band in `global_train.bands`, use `(raw - mean) / std` only when `normalization_available` is true, and apply the same training parameters to Val/Test. Handle invalid pixels separately; if training first rescales values, transform mean/std into the same value domain. Class frequencies are provided rather than prescribing a loss-weight formula.

`dry-run` marks training statistics as not computed because it does not read image pixels. `validate-base` independently recomputes statistics from delivered Train patches. Existing registered outputs without the new file require an `extract` recovery pass to rebuild metadata before validation; valid patch pairs are verified and reused. This is not a repair for old numerically incorrect frozen plans: the JSON precision compatibility requirements below still apply. See [training statistics and validation](docs/training-statistics.md) for the schema and checks.

## Performance and Recovery

Optional configuration sections (values below are defaults):

```toml
[performance]
workers = 1              # 1–256
memory_budget = 1024     # MiB; admission budget, not a hard process-RSS limit
gdal_cache_mb = 64       # MiB
manifest_buffer_mb = 16  # MiB
queue_capacity = 2       # 1–64 per worker, per direction

[execution]
max_retries = 2          # 0–8 retries after the initial attempt
retry_delay_ms = 25      # 0–60000
```

Performance and retry settings do not change the content-policy hash. Change `workers` to enable parallel extraction; output records remain deterministically ordered. Retryable patch I/O failures are retried; policy, source, and integrity conflicts are fatal. Normal failures do not publish a partial dataset.

For a new extraction, `output.root` must not exist. After an interrupted process, rerun `extract` or `run` with the same configuration and sources. Registered checkpoints are verified: valid patch pairs are reused, and missing or corrupt pairs are regenerated. Source/plan conflicts and unregistered existing outputs are rejected. Preserve the work directory and adjacent recovery files; do not manually repurpose them.

**JSON float precision compatibility:** JSON parsing now preserves serialized `f64` bits for strict ratio and geometry validation. Earlier builds could round a correct candidate ratio by one ULP when loading it into a frozen plan (for example, `242461 / 262144` became `0.9249153137207032` instead of `0.9249153137207031`). The parser fix does not repair digits already written in old plans, manifests, or statistics, and Validator equality remains strict. For a run affected by this error, preserve its work directory, registered output/checkpoint, and evidence unchanged; use separate, fresh `work.root` and `output.root` paths to rescan, replan, extract, and validate with the fixed build. Do not edit hashes, plans, ratios, or statistics to make an old dataset pass, or point recovery at a new plan and old output. Configuration/source hash formats are unchanged, so unchanged hashes alone do not establish that an older plan is numerically correct. See the [precision-fix validation and compatibility record](docs/json-float-roundtrip-validation.md).

## Logging and Telemetry

Command results and logs use `tracing` on stderr (INFO by default). Adjust verbosity with `RUST_LOG`; log filtering does not affect dataset contents.

```sh
RUST_LOG=debug target/release/uhr-preprocessor run --config config.toml
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
  target/release/uhr-preprocessor run --config config.toml
```

OpenTelemetry traces and metrics are exported over OTLP/HTTP when an endpoint is configured; otherwise no collector is contacted. Telemetry failures do not change the business exit code. Set `OTEL_SDK_DISABLED=true` to disable telemetry.

## License

[GNU GPL v3.0 or later](LICENSE) (`GPL-3.0-or-later`).

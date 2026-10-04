# UHR-PreProcessor

An offline CLI for converting multispectral GeoTIFF images and aligned RGB PNG labels into spatially isolated semantic-segmentation datasets.

## Features

- Exact RGB-to-class mapping, including multiple input RGB aliases per canonical class, with georeferenced UInt8/UInt16 label caches. Unknown colors are rejected; alpha is ignored.
- Deterministic train/validation/test allocation by spatial units and overlapping scene groups, with full-patch footprint and guard-distance checks.
- Window-based extraction preserving each image's band order, data types, pixel values, and georeferencing. Label coverage and image nodata thresholds filter patches.
- Parallel extraction with bounded queues and byte-weighted memory admission; SQLite-backed execution state, retries, and checkpoint recovery.
- Dry-run estimates, Parquet manifests, JSON metadata, and independent validation against source pixels and cross-split spatial isolation.

Current support is limited to non-overlapping patch grids with partial edges discarded and `augmentation.mode = "none"`. Split ratios are targets, not guaranteed patch proportions. Extraction fails if any required split has no usable patches after spatial guarding. Spatial validation currently supports at most 250,000 delivered patches.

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
- `metadata/manifest.parquet`: patch identity, source, split, geometry, class histogram, status, and output paths. Image-nodata rejections have no output paths.
- Other files in `metadata/`: `dataset.json` (dataset definition), `classes.json` (class mapping), `split.json` (split policy), `stats.json` (statistics), and `run.json` (run provenance).

Use `metadata/stats.json` for machine-readable statistics. `run.json` contains provenance, not runtime metrics. The work directory retains caches, candidates, frozen plans, and `state.sqlite`.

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

CREATE TABLE datasets (
    dataset_id TEXT PRIMARY KEY,
    config_hash TEXT NOT NULL,
    source_fingerprints_json TEXT NOT NULL CHECK(json_valid(source_fingerprints_json))
) STRICT;
CREATE TABLE runs (
    run_id TEXT PRIMARY KEY,
    command TEXT NOT NULL,
    config_path TEXT NOT NULL,
    config_hash TEXT NOT NULL,
    images_dir TEXT NOT NULL,
    labels_dir TEXT NOT NULL,
    output_root TEXT NOT NULL,
    dataset_id TEXT REFERENCES datasets(dataset_id),
    status TEXT NOT NULL CHECK(status IN ('RUNNING','COMPLETED','FAILED'))
) STRICT;
CREATE TABLE errors (
    error_id INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    stage TEXT NOT NULL,
    error_code TEXT NOT NULL,
    message TEXT NOT NULL
) STRICT;
CREATE TABLE stages (
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    stage TEXT NOT NULL,
    summary_json TEXT NOT NULL CHECK(json_valid(summary_json)),
    PRIMARY KEY(run_id, stage)
) STRICT;
CREATE TABLE artifacts (
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    dataset_id TEXT NOT NULL REFERENCES datasets(dataset_id),
    name TEXT NOT NULL,
    path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
    PRIMARY KEY(run_id, name)
) STRICT;
CREATE TABLE scenes (
    dataset_id TEXT NOT NULL REFERENCES datasets(dataset_id),
    scene_id TEXT NOT NULL,
    source_fingerprint TEXT NOT NULL,
    metadata_json TEXT NOT NULL CHECK(json_valid(metadata_json)),
    PRIMARY KEY(dataset_id, scene_id)
) STRICT;
CREATE TABLE label_cache (
    dataset_id TEXT NOT NULL,
    scene_id TEXT NOT NULL,
    path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    stamp_json TEXT NOT NULL CHECK(json_valid(stamp_json)),
    PRIMARY KEY(dataset_id, scene_id),
    FOREIGN KEY(dataset_id, scene_id) REFERENCES scenes(dataset_id, scene_id)
) STRICT;
CREATE TABLE spatial_units (
    dataset_id TEXT NOT NULL,
    spatial_unit_id TEXT NOT NULL,
    scene_id TEXT NOT NULL,
    record_json TEXT NOT NULL CHECK(json_valid(record_json)),
    PRIMARY KEY(dataset_id, spatial_unit_id),
    FOREIGN KEY(dataset_id, scene_id) REFERENCES scenes(dataset_id, scene_id)
) STRICT;
CREATE TABLE candidates (
    dataset_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    scene_id TEXT NOT NULL,
    spatial_unit_id TEXT NOT NULL,
    record_json TEXT NOT NULL CHECK(json_valid(record_json)),
    PRIMARY KEY(dataset_id, candidate_id),
    FOREIGN KEY(dataset_id, scene_id) REFERENCES scenes(dataset_id, scene_id),
    FOREIGN KEY(dataset_id, spatial_unit_id) REFERENCES spatial_units(dataset_id, spatial_unit_id)
) STRICT;
CREATE TABLE split_assignment (
    dataset_id TEXT NOT NULL,
    spatial_unit_id TEXT NOT NULL,
    split TEXT NOT NULL CHECK(split IN ('train','val','test')),
    PRIMARY KEY(dataset_id, spatial_unit_id),
    UNIQUE(dataset_id, spatial_unit_id, split),
    FOREIGN KEY(dataset_id, spatial_unit_id) REFERENCES spatial_units(dataset_id, spatial_unit_id)
) STRICT;
CREATE TABLE extraction_tasks (
    dataset_id TEXT NOT NULL,
    patch_id TEXT NOT NULL,
    scene_id TEXT NOT NULL,
    spatial_unit_id TEXT NOT NULL,
    split TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'PLANNED' CHECK(status IN ('PLANNED','RUNNING','COMPLETED','FAILED','SKIPPED')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    record_json TEXT NOT NULL CHECK(json_valid(record_json)),
    PRIMARY KEY(dataset_id, patch_id),
    FOREIGN KEY(dataset_id, scene_id) REFERENCES scenes(dataset_id, scene_id),
    FOREIGN KEY(dataset_id, spatial_unit_id, split) REFERENCES split_assignment(dataset_id, spatial_unit_id, split)
) STRICT;

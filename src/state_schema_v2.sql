CREATE TABLE task_runs (
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    dataset_id TEXT NOT NULL,
    patch_id TEXT NOT NULL,
    scene_id TEXT NOT NULL,
    record_json TEXT NOT NULL CHECK(json_valid(record_json)),
    status TEXT NOT NULL DEFAULT 'PLANNED' CHECK(status IN ('PLANNED','RUNNING','COMPLETED','FAILED','SKIPPED')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    last_error TEXT,
    PRIMARY KEY(run_id, patch_id),
    FOREIGN KEY(dataset_id,scene_id) REFERENCES scenes(dataset_id,scene_id)
) STRICT;
CREATE TABLE task_attempts (
    run_id TEXT NOT NULL,
    patch_id TEXT NOT NULL,
    attempt INTEGER NOT NULL CHECK(attempt > 0),
    status TEXT NOT NULL CHECK(status IN ('RUNNING','COMPLETED','FAILED','SKIPPED')),
    error_code TEXT,
    message TEXT,
    PRIMARY KEY(run_id, patch_id, attempt),
    FOREIGN KEY(run_id,patch_id) REFERENCES task_runs(run_id,patch_id)
) STRICT;

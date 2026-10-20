//! Real SIGKILL gates and separately modelled persistent crash windows.
use super::{Fixture, recovery_tasks};
use gdal::{Dataset, DatasetOptions, GdalOpenFlags, raster::Buffer};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uhr_preprocessor::split_plan::ExtractionTask;

const STABLE_METADATA: [&str; 6] = [
    "manifest.parquet",
    "dataset.json",
    "classes.json",
    "split.json",
    "stats.json",
    "training_stats.json",
];

fn success(fixture: &Fixture, command: &str) {
    let output = fixture.run(command);
    assert!(
        output.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

fn fixture(size: usize, checksum: bool) -> Fixture {
    let fixture = Fixture::with_size(size);
    let policy = fixture.configure_small_patches();
    if checksum {
        fs::write(
            fixture.0.join("config.toml"),
            policy.replace("[input]", "[input]\nfingerprint_mode = 'checksum'"),
        )
        .unwrap();
    }
    fixture.write_label_with_size(size as u32, &[255, 0, 0].repeat(size * size));
    // Allocate uncompressed strips: an in-place sample edit preserves stat size.
    let mut image = update(&fixture.0.join("images/scene.tif"));
    for band in 1..=3 {
        image
            .rasterband(band)
            .unwrap()
            .fill(band as f64, None)
            .unwrap();
    }
    image.flush_cache().unwrap();
    drop(image);
    for command in ["scan", "plan", "extract", "validate-base"] {
        success(&fixture, command);
    }
    fixture
}

fn update(path: &Path) -> Dataset {
    Dataset::open_ex(
        path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap()
}

fn sha(path: &Path) -> String {
    let mut file = fs::File::open(path).unwrap();
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let length = file.read(&mut buffer).unwrap();
        if length == 0 {
            break;
        }
        digest.update(&buffer[..length]);
    }
    format!("{:x}", digest.finalize())
}

fn tree(root: &Path) -> BTreeMap<PathBuf, String> {
    fn visit(root: &Path, at: &Path, result: &mut BTreeMap<PathBuf, String>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, result);
            } else {
                result.insert(path.strip_prefix(root).unwrap().to_owned(), sha(&path));
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

fn golden(fixture: &Fixture) -> BTreeMap<PathBuf, String> {
    let mut result = tree(&fixture.0.join("output"));
    // run.json is process provenance, not deterministic dataset content.
    result.remove(Path::new("metadata/run.json"));
    result
}

fn checkpoint(fixture: &Fixture) -> PathBuf {
    fixture.0.join(".output.extract-checkpoint")
}

fn db(fixture: &Fixture) -> Connection {
    let connection = Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    connection.busy_timeout(Duration::from_secs(2)).unwrap();
    connection
}

fn last_extract(connection: &Connection) -> String {
    connection
        .query_row(
            "SELECT run_id FROM runs WHERE command='extract' ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn check_state(fixture: &Fixture, failed: &[String], total: usize) -> String {
    let connection = db(fixture);
    assert_eq!(
        connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(
        connection
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
    );
    for table in ["runs", "task_runs", "task_attempts", "extraction_tasks"] {
        assert_eq!(
            connection
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE status='RUNNING'"),
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0,
            "stale RUNNING in {table}"
        );
    }
    for run in failed {
        assert_eq!(
            connection
                .query_row("SELECT status FROM runs WHERE run_id=?1", [run], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "FAILED"
        );
        assert_eq!(
            connection.query_row("SELECT count(*) FROM errors WHERE run_id=?1 AND error_code='PROCESS_INTERRUPTED'", [run], |row| row.get::<_, i64>(0)).unwrap(),
            1
        );
    }
    let run = last_extract(&connection);
    assert_eq!(
        connection
            .query_row("SELECT status FROM runs WHERE run_id=?1", [&run], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "COMPLETED"
    );
    assert_eq!(
        connection.query_row("SELECT count(*) FROM task_runs WHERE run_id=?1 AND status IN ('COMPLETED','SKIPPED')", [&run], |row| row.get::<_, i64>(0)).unwrap(),
        total as i64
    );
    run
}

fn set_time(path: &Path, when: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(when))
        .unwrap();
}

fn sentinel() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(42)
}

fn pair_paths(task: &ExtractionTask) -> [&str; 2] {
    [&task.output_image_path, &task.output_label_path]
}

// Optional evidence export only for the test runner; never consumed by the CLI.
fn evidence(name: &str, value: serde_json::Value) {
    if let Some(directory) = std::env::var_os("UHR_RECOVERY_TEST_EVIDENCE_DIR") {
        let directory = PathBuf::from(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("{name}.json")),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }
}

struct KillGuard(Child);
impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn kill_at(fixture: &Fixture, minimum: usize, total: usize) -> (String, Vec<ExtractionTask>) {
    let mut child = KillGuard(
        Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
            .args(["extract", "--config"])
            .arg(fixture.0.join("config.toml"))
            .env("OTEL_SDK_DISABLED", "true")
            .env("RUST_LOG", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let connection = db(fixture);
    let deadline = Instant::now() + Duration::from_secs(30);
    let run = loop {
        let found: Option<(String, i64)> = connection.query_row(
            "SELECT r.run_id,(SELECT count(*) FROM task_runs t WHERE t.run_id=r.run_id AND t.status='COMPLETED') FROM runs r WHERE r.command='extract' AND r.status='RUNNING' ORDER BY r.rowid DESC LIMIT 1",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().unwrap();
        if let Some((run, completed)) = found
            && completed >= minimum as i64
        {
            child.0.kill().unwrap();
            assert_eq!(child.0.wait().unwrap().signal(), Some(9));
            break run;
        }
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "extract finished before SIGKILL gate {minimum}/{total}"
        );
        assert!(
            Instant::now() < deadline,
            "SIGKILL gate timed out at {minimum}/{total}"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    let records: Vec<ExtractionTask> = connection
        .prepare("SELECT record_json FROM task_runs WHERE run_id=?1 AND status='COMPLETED' ORDER BY patch_id").unwrap()
        .query_map([&run], |row| row.get::<_, String>(0)).unwrap()
        .map(|record| serde_json::from_str(&record.unwrap()).unwrap()).collect();
    assert!(
        records.len() >= minimum && records.len() < total,
        "not a partial run: {}/{total}",
        records.len()
    );
    assert!(checkpoint(fixture).is_dir());
    assert!(!fixture.0.join("output").exists());
    (run, records)
}

#[test]
fn repeated_sigkill_at_early_middle_late_progress_preserves_every_valid_pair_across_workers() {
    let fixture = fixture(256, true);
    let expected = golden(&fixture);
    let frozen_plan = sha(&fixture.0.join(".work/extraction_plan.jsonl"));
    let total = recovery_tasks(&fixture).len();
    assert!(total > 500);
    fs::remove_dir_all(fixture.0.join("output")).unwrap();
    let policy = fs::read_to_string(fixture.0.join("config.toml")).unwrap();
    let mut preserved = BTreeMap::new();
    let mut runs = Vec::new();
    let mut gates = Vec::new();
    for (minimum, workers) in [(1, 1), (total / 3, 4), (total * 2 / 3, 2)] {
        fs::write(
            fixture.0.join("config.toml"),
            format!("{policy}\n[performance]\nworkers={workers}\n"),
        )
        .unwrap();
        let (run, records) = kill_at(&fixture, minimum, total);
        let root = checkpoint(&fixture);
        for (path, hash) in &preserved {
            assert_eq!(&sha(&root.join(path)), hash);
            assert_eq!(
                fs::metadata(root.join(path)).unwrap().modified().unwrap(),
                sentinel()
            );
        }
        for task in &records {
            for path in pair_paths(task) {
                let path = PathBuf::from(path);
                let hash = sha(&root.join(&path));
                assert_eq!(expected[&path], hash);
                set_time(&root.join(&path), sentinel());
                preserved.insert(path, hash);
            }
        }
        gates.push(json!({"requested_completed":minimum,"observed_completed":records.len(),"total":total,"workers":workers,"signal":9}));
        runs.push(run);
    }
    fs::write(
        fixture.0.join("config.toml"),
        format!("{policy}\n[performance]\nworkers=4\n"),
    )
    .unwrap();
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    for path in preserved.keys() {
        assert_eq!(
            fs::metadata(fixture.0.join("output").join(path))
                .unwrap()
                .modified()
                .unwrap(),
            sentinel()
        );
    }
    assert_eq!(golden(&fixture), expected);
    assert_eq!(
        sha(&fixture.0.join(".work/extraction_plan.jsonl")),
        frozen_plan
    );
    assert!(!checkpoint(&fixture).exists());
    check_state(&fixture, &runs, total);
    evidence(
        "repeated-sigkill",
        json!({"schema_version":1,"kind":"actual_process_sigkill","gates":gates,"final_workers":4,"fingerprint_mode":"checksum","bands":3,"dtype":"UInt16","preserved_files":preserved.len(),"golden_files":expected.len(),"stable_metadata":STABLE_METADATA,"validator_passed":true,"golden_hashes_equal":true,"plan_unchanged":true,"sqlite_integrity":"ok","stale_running":0}),
    );
}

#[derive(Clone, Copy, Debug)]
enum Window {
    BeforeFirstAttempt,
    HalfPublishedPair,
    PairPublishedBeforeDbCommit,
    FailedAndPending,
    CorruptPixelsAndGeoreference,
    PartialManifest,
    DatasetPublishedBeforeRunCommit,
}

fn model_window(window: Window) {
    let fixture = fixture(64, false);
    let expected = golden(&fixture);
    let plan = sha(&fixture.0.join(".work/extraction_plan.jsonl"));
    let tasks = recovery_tasks(&fixture);
    let connection = db(&fixture);
    let old_run = last_extract(&connection);
    let root = if matches!(window, Window::DatasetPublishedBeforeRunCommit) {
        fixture.0.join("output")
    } else {
        fs::rename(fixture.0.join("output"), checkpoint(&fixture)).unwrap();
        checkpoint(&fixture)
    };
    for task in &tasks {
        for path in pair_paths(task) {
            set_time(&root.join(path), sentinel());
        }
    }
    let mut damaged = Vec::new();
    let transaction = connection.unchecked_transaction().unwrap();
    transaction
        .execute(
            "UPDATE runs SET status='RUNNING' WHERE run_id=?1",
            [&old_run],
        )
        .unwrap();
    // No extraction stage/artifact snapshot has been committed in these windows.
    transaction
        .execute(
            "DELETE FROM stages WHERE run_id=?1 AND stage='extract'",
            [&old_run],
        )
        .unwrap();
    transaction
        .execute("DELETE FROM artifacts WHERE run_id=?1", [&old_run])
        .unwrap();
    match window {
        Window::BeforeFirstAttempt => {
            transaction
                .execute("DELETE FROM task_attempts WHERE run_id=?1", [&old_run])
                .unwrap();
            transaction
                .execute(
                    "UPDATE task_runs SET status='PLANNED',attempts=0 WHERE run_id=?1",
                    [&old_run],
                )
                .unwrap();
            transaction
                .execute(
                    "UPDATE extraction_tasks SET status='PLANNED',attempts=0",
                    [],
                )
                .unwrap();
            for task in &tasks {
                for path in pair_paths(task) {
                    fs::remove_file(root.join(path)).unwrap();
                }
            }
            damaged.extend(0..tasks.len());
        }
        Window::HalfPublishedPair | Window::PairPublishedBeforeDbCommit => {
            for table in ["task_runs", "task_attempts"] {
                transaction
                    .execute(
                        &format!(
                            "UPDATE {table} SET status='RUNNING' WHERE run_id=?1 AND patch_id=?2"
                        ),
                        params![old_run, tasks[0].patch_id],
                    )
                    .unwrap();
            }
            transaction
                .execute(
                    "UPDATE extraction_tasks SET status='RUNNING' WHERE patch_id=?1",
                    [&tasks[0].patch_id],
                )
                .unwrap();
            if matches!(window, Window::HalfPublishedPair) {
                fs::remove_file(root.join(&tasks[0].output_label_path)).unwrap();
                damaged.push(0);
                let path = root.join(&tasks[0].output_label_path);
                let name = path.file_name().unwrap().to_string_lossy();
                fs::write(
                    path.with_file_name(format!(".{name}.tmp.tif")),
                    b"partial TIFF",
                )
                .unwrap();
            }
        }
        Window::FailedAndPending => {
            transaction.execute("UPDATE task_runs SET status='FAILED',last_error='PATCH_IO_FAILED' WHERE run_id=?1 AND patch_id=?2", params![old_run,tasks[0].patch_id]).unwrap();
            transaction.execute("UPDATE task_attempts SET status='FAILED',error_code='PATCH_IO_FAILED' WHERE run_id=?1 AND patch_id=?2", params![old_run,tasks[0].patch_id]).unwrap();
            transaction
                .execute(
                    "DELETE FROM task_attempts WHERE run_id=?1 AND patch_id=?2",
                    params![old_run, tasks[1].patch_id],
                )
                .unwrap();
            transaction.execute("UPDATE task_runs SET status='PLANNED',attempts=0 WHERE run_id=?1 AND patch_id=?2", params![old_run,tasks[1].patch_id]).unwrap();
            for task in &tasks[..2] {
                for path in pair_paths(task) {
                    fs::remove_file(root.join(path)).unwrap();
                }
            }
            damaged.extend([0, 1]);
        }
        Window::CorruptPixelsAndGeoreference => {
            let mut image = update(&root.join(&tasks[0].output_image_path));
            image
                .rasterband(2)
                .unwrap()
                .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![999u16]))
                .unwrap();
            image.flush_cache().unwrap();
            drop(image);
            let mut label = update(&root.join(&tasks[1].output_label_path));
            label
                .rasterband(1)
                .unwrap()
                .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![0u8]))
                .unwrap();
            label.flush_cache().unwrap();
            drop(label);
            let mut image = update(&root.join(&tasks[2].output_image_path));
            let mut transform = image.geo_transform().unwrap();
            transform[0] += 1.0;
            image.set_geo_transform(&transform).unwrap();
            image.flush_cache().unwrap();
            drop(image);
            damaged.extend([0, 1, 2]);
        }
        Window::PartialManifest => {
            fs::write(
                root.join("metadata/manifest.parquet"),
                b"partial manifest footer",
            )
            .unwrap();
            fs::write(root.join("metadata/stats.json"), b"{\"schema_version\":").unwrap();
        }
        Window::DatasetPublishedBeforeRunCommit => {}
    }
    // Keep the summary table coherent with each modelled per-run task state.
    transaction.execute("UPDATE extraction_tasks SET status=(SELECT status FROM task_runs WHERE run_id=?1 AND patch_id=extraction_tasks.patch_id),attempts=(SELECT attempts FROM task_runs WHERE run_id=?1 AND patch_id=extraction_tasks.patch_id)", [&old_run]).unwrap();
    transaction.commit().unwrap();
    drop(connection);
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    for (index, task) in tasks.iter().enumerate() {
        for path in pair_paths(task) {
            let when = fs::metadata(fixture.0.join("output").join(path))
                .unwrap()
                .modified()
                .unwrap();
            if damaged.contains(&index) {
                assert_ne!(when, sentinel());
            } else {
                assert_eq!(when, sentinel(), "rewritten valid file: {path}");
            }
        }
    }
    assert_eq!(golden(&fixture), expected);
    assert_eq!(sha(&fixture.0.join(".work/extraction_plan.jsonl")), plan);
    assert!(!checkpoint(&fixture).exists());
    check_state(&fixture, &[old_run], tasks.len());
    evidence(
        &format!("window-{window:?}"),
        json!({"schema_version":1,"kind":"modelled_persistent_window","window":format!("{window:?}"),"tasks":tasks.len(),"repaired_pairs":damaged.len(),"preserved_pairs":tasks.len()-damaged.len(),"golden_files":expected.len(),"validator_passed":true,"golden_hashes_equal":true,"plan_unchanged":true,"sqlite_integrity":"ok","stale_running":0}),
    );
}

#[test]
fn resumes_before_first_attempt() {
    model_window(Window::BeforeFirstAttempt);
}
#[test]
fn repairs_half_published_pair_and_partial_temporary_label() {
    model_window(Window::HalfPublishedPair);
}
#[test]
fn reuses_file_pair_published_before_database_commit() {
    model_window(Window::PairPublishedBeforeDbCommit);
}
#[test]
fn retries_failed_and_pending_tasks_after_interruption() {
    model_window(Window::FailedAndPending);
}
#[test]
fn repairs_readable_image_label_pixels_and_georeference() {
    model_window(Window::CorruptPixelsAndGeoreference);
}
#[test]
fn rebuilds_partial_manifest_and_statistics_without_rewriting_pairs() {
    model_window(Window::PartialManifest);
}
#[test]
fn reuses_published_dataset_before_run_commit() {
    model_window(Window::DatasetPublishedBeforeRunCommit);
}

#[test]
fn recovered_nodata_skip_removes_orphan_pairs_and_preserves_delivered_pairs() {
    let fixture = Fixture::with_size(64);
    fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let mut image = update(&fixture.0.join("images/scene.tif"));
    for index in 1..=3 {
        let mut band = image.rasterband(index).unwrap();
        band.fill(index as f64, None).unwrap();
        band.set_no_data_value(Some(0.0)).unwrap();
        band.write((0, 0), (8, 8), &mut Buffer::new((8, 8), vec![0u16; 64]))
            .unwrap();
    }
    image.flush_cache().unwrap();
    drop(image);
    for command in ["scan", "plan", "extract", "validate-base"] {
        success(&fixture, command);
    }
    let tasks = recovery_tasks(&fixture);
    assert_eq!((tasks[0].pixel_x, tasks[0].pixel_y), (0, 0));
    let expected = golden(&fixture);
    let connection = db(&fixture);
    let old_run = last_extract(&connection);
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM task_runs WHERE run_id=?1 AND status='SKIPPED'",
                [&old_run],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    connection
        .execute(
            "UPDATE runs SET status='RUNNING' WHERE run_id=?1",
            [&old_run],
        )
        .unwrap();
    fs::rename(fixture.0.join("output"), checkpoint(&fixture)).unwrap();
    let root = checkpoint(&fixture);
    for task in &tasks[1..] {
        for path in pair_paths(task) {
            set_time(&root.join(path), sentinel());
        }
    }
    let mut orphans = Vec::new();
    for path in pair_paths(&tasks[0]) {
        let path = root.join(path);
        let name = path.file_name().unwrap().to_string_lossy();
        for orphan in [
            path.clone(),
            path.with_file_name(format!(".{name}.tmp.tif")),
            path.with_file_name(format!("{name}.aux.xml")),
        ] {
            fs::write(&orphan, b"interrupted orphan").unwrap();
            orphans.push(orphan.strip_prefix(&root).unwrap().to_owned());
        }
    }
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    let output = fixture.0.join("output");
    for path in orphans {
        assert!(!output.join(path).exists());
    }
    for task in &tasks[1..] {
        for path in pair_paths(task) {
            assert_eq!(
                fs::metadata(output.join(path)).unwrap().modified().unwrap(),
                sentinel()
            );
        }
    }
    assert_eq!(golden(&fixture), expected);
    let run = check_state(&fixture, &[old_run], tasks.len());
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM task_runs WHERE run_id=?1 AND status='SKIPPED'",
                [&run],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    evidence(
        "nodata-skip",
        json!({"schema_version":1,"kind":"modelled_persistent_window","tasks":tasks.len(),"skipped":1,"orphan_files_removed":6,"preserved_pairs":tasks.len()-1,"golden_hashes_equal":true,"validator_passed":true,"sqlite_integrity":"ok","stale_running":0}),
    );
}

#[test]
fn actual_sigkill_checkpoint_rejects_changed_policy_and_same_stat_source_then_resumes_original() {
    let fixture = fixture(256, true);
    let expected = golden(&fixture);
    let total = recovery_tasks(&fixture).len();
    fs::remove_dir_all(fixture.0.join("output")).unwrap();
    let (old_run, _) = kill_at(&fixture, 1, total);
    let root = checkpoint(&fixture);
    let saved = tree(&root);
    let marker = fixture.0.join(".output.extract-context.json");
    let context = sha(&marker);
    let config_path = fixture.0.join("config.toml");
    let policy = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, policy.replace("[split]", "[split]\nseed=19")).unwrap();
    success(&fixture, "dry-run");
    let result = fixture.run("extract");
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("RECOVERY_CONTEXT_MISMATCH"));
    assert_eq!(tree(&root), saved);
    assert_eq!(sha(&marker), context);
    fs::write(&config_path, policy).unwrap();
    success(&fixture, "dry-run");
    let source = fixture.0.join("images/scene.tif");
    let original = fs::read(&source).unwrap();
    let original_stat = fs::metadata(&source).unwrap();
    let mut image = update(&source);
    image
        .rasterband(1)
        .unwrap()
        .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![9u16]))
        .unwrap();
    image.flush_cache().unwrap();
    drop(image);
    set_time(&source, original_stat.modified().unwrap());
    assert_eq!(fs::metadata(&source).unwrap().len(), original_stat.len());
    assert_eq!(
        fs::metadata(&source).unwrap().modified().unwrap(),
        original_stat.modified().unwrap()
    );
    let result = fixture.run("extract");
    assert_eq!(result.status.code(), Some(1));
    let logs = String::from_utf8_lossy(&result.stderr);
    assert!(
        logs.contains("state context does not match stage config/sources"),
        "{logs}"
    );
    assert_eq!(tree(&root), saved);
    success(&fixture, "dry-run");
    let result = fixture.run("extract");
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("RECOVERY_CONTEXT_MISMATCH"));
    assert_eq!(tree(&root), saved);
    assert_eq!(sha(&marker), context);
    assert!(!fixture.0.join("output").exists());
    fs::write(&source, original).unwrap();
    set_time(&source, original_stat.modified().unwrap());
    success(&fixture, "dry-run");
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    assert_eq!(golden(&fixture), expected);
    check_state(&fixture, &[old_run], total);
    evidence(
        "sigkill-context-mismatch",
        json!({"schema_version":1,"kind":"actual_process_sigkill_then_source_policy_changes","fingerprint_mode":"checksum","policy_replanned_rejected":true,"same_size_mtime_source_rejected":true,"new_source_plan_rejected_by_context":true,"checkpoint_hashes_unchanged_on_rejection":true,"original_inputs_restored_resume_passed":true,"golden_hashes_equal":true,"validator_passed":true}),
    );
}

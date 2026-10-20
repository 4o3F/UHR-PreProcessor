//! Versioned metadata ledger and task execution/recovery audit.
use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader, Read},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{
    candidate_scan::{CandidateRecord, ScanSummary, UnitRecord},
    config::LoadedConfig,
    discovery::SceneCatalogue,
    label_cache::verified_cache_path,
    split_plan::{ExtractionTask, PlanSummary},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const APPLICATION_ID: i64 = 0x55485250;
const SCHEMA_VERSION: i64 = 2;
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

pub struct StateStore {
    connection: Connection,
}

impl StateStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let application: i64 =
            connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let tables: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if application == 0 && version == 0 && tables == 0 {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Recheck under the write lock: concurrent first opens must not both initialize.
            let current: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if current == 0 {
                tx.execute_batch(include_str!("state_schema.sql"))?;
                tx.execute_batch(include_str!("state_schema_v2.sql"))?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        let application: i64 =
            connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if application != APPLICATION_ID || !matches!(version, 1 | SCHEMA_VERSION) {
            return Err(format!("unsupported state database application/schema {application}/{version}; expected {APPLICATION_ID}/{SCHEMA_VERSION}").into());
        }
        connection.pragma_update(None, "foreign_keys", true)?;
        if version == 1 {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? == 1 {
                tx.execute_batch(include_str!("state_schema_v2.sql"))?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "cache_size", -2048)?;
        connection.pragma_update(None, "temp_store", "FILE")?;
        Ok(Self { connection })
    }

    /// Register this run's frozen tasks without requiring a preceding scan in
    /// private benchmark directories. Historical task runs remain independent.
    pub fn task_ledger(&mut self, run_id: &str, config: &LoadedConfig) -> Result<TaskLedger> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let dataset: String = tx.query_row(
            "SELECT dataset_id FROM runs WHERE run_id=?1 AND status='RUNNING'",
            [run_id],
            |r| r.get(0),
        )?;
        let plan = plan_artifacts(&tx, run_id, &dataset, config)?;
        let count = stream::<ExtractionTask>(
            &config.work_root.join("extraction_plan.jsonl"),
            |task| {
                let record = serde_json::to_string(&task)?;
                immutable(
                    &tx,
                    "extraction_tasks",
                    "patch_id",
                    &dataset,
                    &task.patch_id,
                    &record,
                    || Ok(()),
                )?;
                tx.execute("INSERT INTO task_runs(run_id,dataset_id,patch_id,scene_id,record_json) VALUES(?1,?2,?3,?4,?5)",params![run_id,dataset,task.patch_id,task.scene_id,record])?;
                Ok(())
            },
        )?;
        if count != plan.task_count {
            return Err("task run count differs from frozen plan".into());
        }
        tx.commit()?;
        Ok(TaskLedger {
            store: Arc::new(Mutex::new(Self::open(
                &config.work_root.join("state.sqlite"),
            )?)),
            run_id: run_id.to_owned(),
        })
    }

    /// Caller must hold the work-directory process lock. A previous RUNNING
    /// process can no longer be alive; retain its successful attempt history.
    pub fn reconcile_interrupted(&mut self) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO errors(run_id,stage,error_code,message) SELECT run_id,'recovery','PROCESS_INTERRUPTED','previous process exited before run finalization' FROM runs WHERE status='RUNNING'",[])?;
        tx.execute(
            "UPDATE extraction_tasks SET status='FAILED' WHERE status='RUNNING'",
            [],
        )?;
        tx.execute("UPDATE task_attempts SET status='FAILED',error_code='PROCESS_INTERRUPTED',message='previous process exited before attempt finalization' WHERE status='RUNNING'",[])?;
        tx.execute("UPDATE task_runs SET status='FAILED',last_error='PROCESS_INTERRUPTED' WHERE status='RUNNING'",[])?;
        let count = tx.execute("UPDATE runs SET status='FAILED' WHERE status='RUNNING'", [])?;
        tx.commit()?;
        if count > 0 {
            tracing::warn!(
                error_code = "PROCESS_INTERRUPTED",
                runs = count,
                "reconciled interrupted run states; files require verification before reuse"
            );
        }
        Ok(())
    }

    pub fn begin_run(
        &self,
        run_id: &str,
        command: &str,
        config: &LoadedConfig,
        config_path: &Path,
    ) -> Result<()> {
        self.connection.execute("INSERT INTO runs(run_id,command,config_path,config_hash,images_dir,labels_dir,output_root,status) VALUES(?1,?2,?3,?4,?5,?6,?7,'RUNNING')",params![run_id,command,text_path(&fs::canonicalize(config_path)?)?,config.config_hash,text_path(&config.images_dir)?,text_path(&config.labels_dir)?,text_path(&config.output_root)?])?;
        Ok(())
    }

    pub fn finish_run(
        &mut self,
        run_id: &str,
        stage: &str,
        result: &std::result::Result<(), String>,
    ) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Err(message) = result {
            tx.execute(
                "INSERT INTO errors(run_id,stage,error_code,message) VALUES(?1,?2,?3,?4)",
                params![
                    run_id,
                    stage,
                    format!("{}_FAILED", stage.replace('-', "_").to_uppercase()),
                    message
                ],
            )?;
        }
        let changed = tx.execute(
            "UPDATE runs SET status=?1 WHERE run_id=?2 AND status='RUNNING'",
            params![
                if result.is_ok() {
                    "COMPLETED"
                } else {
                    "FAILED"
                },
                run_id
            ],
        )?;
        if changed != 1 {
            return Err("run is missing or already finished".into());
        }
        tx.commit()?;
        Ok(())
    }

    pub fn catalogue(&mut self, run_id: &str, catalogue: &SceneCatalogue) -> Result<String> {
        let sources: Vec<_> = catalogue
            .scenes
            .iter()
            .map(|s| (&s.scene_id, &s.source_fingerprint))
            .collect();
        let sources = serde_json::to_string(&sources)?;
        let mut hash = Sha256::new();
        hash.update(b"uhr-state-dataset-v1\0");
        hash.update(catalogue.config_hash.as_bytes());
        hash.update(sources.as_bytes());
        let dataset = format!("{:x}", hash.finalize());
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO datasets VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
            params![dataset, catalogue.config_hash, sources],
        )?;
        for scene in &catalogue.scenes {
            tx.execute("INSERT INTO scenes VALUES(?1,?2,?3,?4) ON CONFLICT(dataset_id,scene_id) DO UPDATE SET metadata_json=excluded.metadata_json",params![dataset,scene.scene_id,scene.source_fingerprint,serde_json::to_string(scene)?])?;
        }
        if tx.execute(
            "UPDATE runs SET dataset_id=?1 WHERE run_id=?2 AND config_hash=?3 AND status='RUNNING'",
            params![dataset, run_id, catalogue.config_hash],
        )? != 1
        {
            return Err("catalogue does not match active run policy".into());
        }
        tx.commit()?;
        Ok(dataset)
    }

    pub fn record_stage<T: Serialize>(
        &mut self,
        run_id: &str,
        stage: &str,
        config: &LoadedConfig,
        catalogue: &SceneCatalogue,
        summary: &T,
    ) -> Result<()> {
        for scene in &catalogue.scenes {
            if config
                .source_fingerprint(&scene.image.path, &scene.label.path)
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.into() })?
                != scene.source_fingerprint
            {
                return Err(
                    format!("source changed before state snapshot: {}", scene.scene_id).into(),
                );
            }
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let dataset: String = tx.query_row(
            "SELECT dataset_id FROM runs WHERE run_id=?1 AND status='RUNNING'",
            [run_id],
            |r| r.get(0),
        )?;
        let dataset = dataset.as_str();
        if matches!(stage, "prepare-labels" | "scan" | "plan") {
            import_cache(&tx, run_id, dataset, config, catalogue)?;
        }
        match stage {
            "discover" => {
                artifact(
                    &tx,
                    run_id,
                    dataset,
                    "scenes",
                    &config.work_root.join("scenes.json"),
                    None,
                )?;
            }
            "prepare-labels" => {}
            "scan" => {
                import_scan(&tx, run_id, dataset, config)?;
            }
            "plan" => {
                import_scan(&tx, run_id, dataset, config)?;
                import_plan(&tx, run_id, dataset, config)?;
            }
            "extract" => {
                // Extraction also supports an already frozen plan in a fresh work
                // directory (for example a private pressure-test subset).
                plan_artifacts(&tx, run_id, dataset, config)?;
                for name in [
                    "manifest.parquet",
                    "dataset.json",
                    "classes.json",
                    "split.json",
                    "stats.json",
                    "training_stats.json",
                    "run.json",
                ] {
                    artifact(
                        &tx,
                        run_id,
                        dataset,
                        name,
                        &config.output_root.join("metadata").join(name),
                        None,
                    )?;
                }
            }
            "validate-base" => {}
            "dry-run" => {
                artifact(
                    &tx,
                    run_id,
                    dataset,
                    "plan_stats",
                    &config.work_root.join("metadata/stats.json"),
                    None,
                )?;
            }
            _ => return Err(format!("unknown state stage {stage}").into()),
        }
        tx.execute("INSERT INTO stages VALUES(?1,?2,?3) ON CONFLICT(run_id,stage) DO UPDATE SET summary_json=excluded.summary_json",params![run_id,stage,serde_json::to_string(summary)?])?;
        tx.commit()?;
        tracing::info!(stage, dataset_id = dataset, "stage state persisted");
        Ok(())
    }
}

#[derive(Clone)]
pub struct TaskLedger {
    store: Arc<Mutex<StateStore>>,
    run_id: String,
}

impl TaskLedger {
    pub fn begin_attempt(&self, patch: &str, attempt: u32) -> std::result::Result<(), String> {
        let mut store = self.store.lock().map_err(|_| "task state mutex poisoned")?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let changed=tx.execute("UPDATE task_runs SET status='RUNNING',attempts=?1,last_error=NULL WHERE run_id=?2 AND patch_id=?3 AND attempts=?1-1 AND status IN ('PLANNED','FAILED')",params![attempt,self.run_id,patch]).map_err(|e|e.to_string())?;
        if changed != 1 {
            return Err("invalid task attempt transition".into());
        }
        tx.execute(
            "INSERT INTO task_attempts(run_id,patch_id,attempt,status) VALUES(?1,?2,?3,'RUNNING')",
            params![self.run_id, patch, attempt],
        )
        .map_err(|e| e.to_string())?;
        sync_task(&tx, &self.run_id, patch).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn finish_attempt(
        &self,
        patch: &str,
        attempt: u32,
        outcome: std::result::Result<bool, (&str, &str)>,
    ) -> std::result::Result<(), String> {
        let (status, code, message) = match outcome {
            Ok(false) => ("COMPLETED", None, None),
            Ok(true) => ("SKIPPED", None, None),
            Err((code, message)) => ("FAILED", Some(code), Some(message)),
        };
        let mut store = self.store.lock().map_err(|_| "task state mutex poisoned")?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let changed=tx.execute("UPDATE task_runs SET status=?1,last_error=?2 WHERE run_id=?3 AND patch_id=?4 AND status='RUNNING' AND attempts=?5",params![status,message,self.run_id,patch,attempt]).map_err(|e|e.to_string())?;
        if changed != 1 {
            return Err("invalid task completion transition".into());
        }
        if tx.execute("UPDATE task_attempts SET status=?1,error_code=?2,message=?3 WHERE run_id=?4 AND patch_id=?5 AND attempt=?6 AND status='RUNNING'",params![status,code,message,self.run_id,patch,attempt]).map_err(|e|e.to_string())? !=1 {
            return Err("missing active task attempt".into());
        }
        sync_task(&tx, &self.run_id, patch).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// A failed dataset is discarded after workers join. Do not leave success
    /// states referring to pairs removed with that temporary dataset.
    pub fn abort(&self, message: &str) -> std::result::Result<(), String> {
        let mut store = self.store.lock().map_err(|_| "task state mutex poisoned")?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.execute("UPDATE task_runs SET status='FAILED',last_error=?1 WHERE run_id=?2 AND status IN ('COMPLETED','RUNNING')",params![format!("DATASET_ABORTED: {message}"),self.run_id]).map_err(|e|e.to_string())?;
        tx.execute("UPDATE task_attempts SET status='FAILED',error_code='DATASET_ABORTED',message=?1 WHERE run_id=?2 AND status='RUNNING'",params![message,self.run_id]).map_err(|e|e.to_string())?;
        tx.execute("UPDATE extraction_tasks SET status=(SELECT r.status FROM task_runs r WHERE r.run_id=?1 AND r.dataset_id=extraction_tasks.dataset_id AND r.patch_id=extraction_tasks.patch_id),attempts=(SELECT r.attempts FROM task_runs r WHERE r.run_id=?1 AND r.dataset_id=extraction_tasks.dataset_id AND r.patch_id=extraction_tasks.patch_id) WHERE EXISTS(SELECT 1 FROM task_runs r WHERE r.run_id=?1 AND r.dataset_id=extraction_tasks.dataset_id AND r.patch_id=extraction_tasks.patch_id AND r.attempts>0)",[&self.run_id]).map_err(|e|e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }
}

fn sync_task(tx: &Transaction<'_>, run: &str, patch: &str) -> Result<()> {
    tx.execute("UPDATE extraction_tasks SET status=(SELECT status FROM task_runs WHERE run_id=?1 AND patch_id=?2),attempts=(SELECT attempts FROM task_runs WHERE run_id=?1 AND patch_id=?2) WHERE patch_id=?2 AND dataset_id=(SELECT dataset_id FROM task_runs WHERE run_id=?1 AND patch_id=?2)",params![run,patch])?;
    Ok(())
}

fn import_cache(
    tx: &Transaction<'_>,
    run_id: &str,
    dataset: &str,
    config: &LoadedConfig,
    catalogue: &SceneCatalogue,
) -> Result<()> {
    for scene in &catalogue.scenes {
        let path = verified_cache_path(config, scene)
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.into() })?;
        let stamp = config
            .work_root
            .join("labels")
            .join(format!("{}.class.json", scene.scene_id));
        let stamp_json: serde_json::Value = read_json(&stamp)?;
        let sha = artifact(
            tx,
            run_id,
            dataset,
            &format!("label:{}", scene.scene_id),
            &path,
            None,
        )?;
        artifact(
            tx,
            run_id,
            dataset,
            &format!("label-stamp:{}", scene.scene_id),
            &stamp,
            None,
        )?;
        tx.execute("INSERT INTO label_cache VALUES(?1,?2,?3,?4,?5) ON CONFLICT(dataset_id,scene_id) DO UPDATE SET path=excluded.path,sha256=excluded.sha256,stamp_json=excluded.stamp_json",params![dataset,scene.scene_id,text_path(&path)?,sha,serde_json::to_string(&stamp_json)?])?;
    }
    Ok(())
}

fn import_scan(
    tx: &Transaction<'_>,
    run: &str,
    dataset: &str,
    config: &LoadedConfig,
) -> Result<()> {
    let summary: ScanSummary = read_json(&config.work_root.join("scan.json"))?;
    verify_context(
        tx,
        dataset,
        &summary.config_hash,
        &summary.source_fingerprints,
    )?;
    artifact(
        tx,
        run,
        dataset,
        "scan",
        &config.work_root.join("scan.json"),
        None,
    )?;
    let units = config.work_root.join("spatial_units.jsonl");
    let candidates = config.work_root.join("candidates.jsonl");
    artifact(
        tx,
        run,
        dataset,
        "spatial_units",
        &units,
        Some(&summary.units_sha256),
    )?;
    artifact(
        tx,
        run,
        dataset,
        "candidates",
        &candidates,
        Some(&summary.candidates_sha256),
    )?;
    let unit_count = stream::<UnitRecord>(&units, |row| {
        immutable(
            tx,
            "spatial_units",
            "spatial_unit_id",
            dataset,
            &row.spatial_unit_id,
            &serde_json::to_string(&row)?,
            || {
                tx.execute(
                    "INSERT INTO spatial_units VALUES(?1,?2,?3,?4)",
                    params![
                        dataset,
                        row.spatial_unit_id,
                        row.scene_id,
                        serde_json::to_string(&row)?
                    ],
                )?;
                Ok(())
            },
        )
    })?;
    let count = stream::<CandidateRecord>(&candidates, |row| {
        immutable(
            tx,
            "candidates",
            "candidate_id",
            dataset,
            &row.candidate_id,
            &serde_json::to_string(&row)?,
            || {
                tx.execute(
                    "INSERT INTO candidates VALUES(?1,?2,?3,?4,?5)",
                    params![
                        dataset,
                        row.candidate_id,
                        row.scene_id,
                        row.spatial_unit_id,
                        serde_json::to_string(&row)?
                    ],
                )?;
                Ok(())
            },
        )
    })?;
    if stored_count(tx, "candidates", dataset)? != count
        || stored_count(tx, "spatial_units", dataset)? != unit_count
        || summary.schema_version != 1
        || count != summary.candidate_count
        || unit_count != summary.unit_count as u64
    {
        return Err("scan schema or row counts do not match".into());
    }
    Ok(())
}

fn import_plan(
    tx: &Transaction<'_>,
    run: &str,
    dataset: &str,
    config: &LoadedConfig,
) -> Result<()> {
    let plan = plan_artifacts(tx, run, dataset, config)?;
    let scan: ScanSummary = read_json(&config.work_root.join("scan.json"))?;
    if plan.scan_candidates_sha256 != scan.candidates_sha256
        || plan.scan_units_sha256 != scan.units_sha256
    {
        return Err("plan does not reference the current scan".into());
    }
    import_tasks(tx, dataset, config, &plan)
}

fn plan_artifacts(
    tx: &Transaction<'_>,
    run: &str,
    dataset: &str,
    config: &LoadedConfig,
) -> Result<PlanSummary> {
    let plan: PlanSummary = read_json(&config.work_root.join("plan.json"))?;
    verify_context(tx, dataset, &plan.config_hash, &plan.source_fingerprints)?;
    if plan.schema_version != 1 || plan.algorithm_version != 1 {
        return Err("unsupported plan schema/algorithm".into());
    }
    artifact(
        tx,
        run,
        dataset,
        "plan",
        &config.work_root.join("plan.json"),
        None,
    )?;
    artifact(
        tx,
        run,
        dataset,
        "extraction_plan",
        &config.work_root.join("extraction_plan.jsonl"),
        Some(&plan.plan_sha256),
    )?;
    artifact(
        tx,
        run,
        dataset,
        "plan_rejections",
        &config.work_root.join("plan_rejections.jsonl"),
        Some(&plan.rejections_sha256),
    )?;
    Ok(plan)
}

fn import_tasks(
    tx: &Transaction<'_>,
    dataset: &str,
    config: &LoadedConfig,
    plan: &PlanSummary,
) -> Result<()> {
    for row in &plan.assignments {
        let split = serde_json::to_value(row.split)?
            .as_str()
            .ok_or("invalid split")?
            .to_owned();
        tx.execute(
            "INSERT INTO split_assignment VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
            params![dataset, row.spatial_unit_id, split],
        )?;
        let saved: String = tx.query_row(
            "SELECT split FROM split_assignment WHERE dataset_id=?1 AND spatial_unit_id=?2",
            params![dataset, row.spatial_unit_id],
            |r| r.get(0),
        )?;
        if saved != split {
            return Err("immutable split assignment changed".into());
        }
    }
    let mut splits = [0u64; 3];
    let count = stream::<ExtractionTask>(&config.work_root.join("extraction_plan.jsonl"), |row| {
        let split = serde_json::to_value(row.split)?
            .as_str()
            .ok_or("invalid split")?
            .to_owned();
        splits[match row.split {
            crate::split_plan::Split::Train => 0,
            crate::split_plan::Split::Val => 1,
            crate::split_plan::Split::Test => 2,
        }] += 1;
        immutable(
            tx,
            "extraction_tasks",
            "patch_id",
            dataset,
            &row.patch_id,
            &serde_json::to_string(&row)?,
            || {
                tx.execute("INSERT INTO extraction_tasks(dataset_id,patch_id,scene_id,spatial_unit_id,split,record_json) VALUES(?1,?2,?3,?4,?5,?6)",params![dataset,row.patch_id,row.scene_id,row.spatial_unit_id,split,serde_json::to_string(&row)?])?;
                Ok(())
            },
        )
    })?;
    if stored_count(tx, "extraction_tasks", dataset)? != count
        || stored_count(tx, "split_assignment", dataset)? != plan.assignments.len() as u64
        || count != plan.task_count
        || splits != plan.split_counts
    {
        return Err("plan row counts differ from summary".into());
    }
    Ok(())
}

fn stored_count(tx: &Transaction<'_>, table: &str, dataset: &str) -> Result<u64> {
    let count: i64 = tx.query_row(
        &format!("SELECT count(*) FROM {table} WHERE dataset_id=?1"),
        [dataset],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(count)?)
}

fn immutable(
    tx: &Transaction<'_>,
    table: &str,
    key: &str,
    dataset: &str,
    id: &str,
    json: &str,
    insert: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // table/key come only from the fixed importers above, never from config or data.
    let saved: Option<String> = tx
        .query_row(
            &format!("SELECT record_json FROM {table} WHERE dataset_id=?1 AND {key}=?2"),
            params![dataset, id],
            |r| r.get(0),
        )
        .optional()?;
    match saved {
        Some(saved) if saved != json => {
            Err(format!("immutable {table} record changed: {id}").into())
        }
        Some(_) => Ok(()),
        None => insert(),
    }
}

fn verify_context(
    tx: &Transaction<'_>,
    dataset: &str,
    hash: &str,
    sources: &[(String, String)],
) -> Result<()> {
    let expected: (String, String) = tx.query_row(
        "SELECT config_hash,source_fingerprints_json FROM datasets WHERE dataset_id=?1",
        [dataset],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if expected.0 != hash || expected.1 != serde_json::to_string(sources)? {
        return Err("state context does not match stage config/sources".into());
    }
    Ok(())
}

fn artifact(
    tx: &Transaction<'_>,
    run: &str,
    dataset: &str,
    name: &str,
    path: &Path,
    expected: Option<&str>,
) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let before = file.metadata()?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        size += n as u64;
    }
    let after = file.metadata()?;
    if size != before.len()
        || after.len() != before.len()
        || after.modified()? != before.modified()?
    {
        return Err("artifact changed during hashing".into());
    }
    let sha = format!("{:x}", hash.finalize());
    if expected.is_some_and(|v| v != sha) {
        return Err(format!("artifact hash mismatch: {}", path.display()).into());
    }
    tx.execute("INSERT INTO artifacts VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(run_id,name) DO UPDATE SET path=excluded.path,sha256=excluded.sha256,size_bytes=excluded.size_bytes",params![run,dataset,name,text_path(&fs::canonicalize(path)?)?,sha,i64::try_from(size)?])?;
    Ok(sha)
}

fn text_path(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "state path is not UTF-8".into())
}
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(BufReader::new(fs::File::open(
        path,
    )?))?)
}
fn stream<T: DeserializeOwned>(
    path: &Path,
    mut consume: impl FnMut(T) -> Result<()>,
) -> Result<u64> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    let mut row = Vec::new();
    let mut count = 0u64;
    loop {
        row.clear();
        let n = reader
            .by_ref()
            .take((MAX_RECORD_BYTES + 1) as u64)
            .read_until(b'\n', &mut row)?;
        if n == 0 {
            break;
        }
        if n > MAX_RECORD_BYTES {
            return Err("state JSONL record exceeds 16 MiB limit".into());
        }
        consume(serde_json::from_slice(&row)?)?;
        count += 1;
    }
    Ok(count)
}

//! Owned checkpoint directories and process-scoped filesystem locks.
use crate::{config::LoadedConfig, split_plan::PlanSummary};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// The file stays on disk: removing it would allow another process to lock a
/// different inode. The OS releases the lock even after SIGKILL.
pub struct ProcessLock {
    _file: fs::File,
}
impl ProcessLock {
    pub fn acquire(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        regular_or_missing(path)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("open process lock {}: {e}", path.display()))?;
        file.try_lock()
            .map_err(|e| format!("WORKSPACE_LOCKED: {}: {e}", path.display()))?;
        Ok(Self { _file: file })
    }
    pub fn workspace(config: &LoadedConfig) -> Result<Self, String> {
        Self::acquire(&config.work_root.join(".uhr.lock"))
    }
    pub fn output(config: &LoadedConfig) -> Result<Self, String> {
        let name = config
            .output_root
            .file_name()
            .ok_or("output has no name")?
            .to_string_lossy();
        Self::acquire(
            &config
                .output_root
                .with_file_name(format!(".{name}.uhr.lock")),
        )
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Context {
    schema_version: u32,
    config_hash: String,
    plan_sha256: String,
    rejections_sha256: String,
    source_fingerprints: Vec<(String, String)>,
    output_root: PathBuf,
    work_root: PathBuf,
}

pub(crate) struct Checkpoint {
    pub root: PathBuf,
    marker: PathBuf,
}
impl Checkpoint {
    /// Only called after current config, plan hashes and source fingerprints
    /// have been verified, and while both CLI process locks are held.
    pub fn prepare(config: &LoadedConfig, plan: &PlanSummary) -> Result<Self, String> {
        let root = sibling(&config.output_root, "checkpoint")?;
        let marker = sibling(&config.output_root, "context.json")?;
        let context = Context {
            schema_version: 1,
            config_hash: config.config_hash.clone(),
            plan_sha256: plan.plan_sha256.clone(),
            rejections_sha256: plan.rejections_sha256.clone(),
            source_fingerprints: plan.source_fingerprints.clone(),
            output_root: config.output_root.clone(),
            work_root: config.work_root.clone(),
        };
        regular_or_missing(&marker)?;
        if marker.exists() {
            if fs::metadata(&marker).map_err(|e| e.to_string())?.len() > 16 * 1024 * 1024 {
                return Err("checkpoint context is too large".into());
            }
            let stored: Context =
                serde_json::from_slice(&fs::read(&marker).map_err(|e| e.to_string())?)
                    .map_err(|e| format!("read checkpoint context: {e}"))?;
            if stored != context {
                return Err("RECOVERY_CONTEXT_MISMATCH: config, sources, plan or destination changed; refusing checkpoint reuse".into());
            }
        } else {
            if root.exists() || config.output_root.exists() {
                return Err(
                    "unregistered output/checkpoint already exists; refusing to overwrite".into(),
                );
            }
            let temp = sibling(&config.output_root, "context.tmp")?;
            regular_or_missing(&temp)?;
            let mut file = fs::File::create(&temp).map_err(|e| e.to_string())?;
            serde_json::to_writer(&mut file, &context).map_err(|e| e.to_string())?;
            file.write_all(b"\n").map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            drop(file);
            fs::rename(&temp, &marker).map_err(|e| e.to_string())?;
        }
        if root.exists() && config.output_root.exists() {
            return Err(
                "both checkpoint and published dataset exist; refusing ambiguous recovery".into(),
            );
        }
        if config.output_root.exists() {
            check_tree(&config.output_root, 0)?;
            fs::rename(&config.output_root, &root)
                .map_err(|e| format!("stage published dataset for verification: {e}"))?;
        } else if root.exists() {
            check_tree(&root, 0)?;
        } else {
            fs::create_dir(&root).map_err(|e| format!("create checkpoint: {e}"))?;
        }
        Ok(Self { root, marker })
    }
    pub fn discard(&self) {
        // Retain the context if cleanup fails; never leave an unowned directory.
        if fs::remove_dir_all(&self.root).is_ok() {
            let _ = fs::remove_file(&self.marker);
        }
    }
}

fn sibling(output: &Path, suffix: &str) -> Result<PathBuf, String> {
    let name = output
        .file_name()
        .ok_or("output has no name")?
        .to_str()
        .ok_or("output name is not UTF-8")?;
    Ok(output.with_file_name(format!(".{name}.extract-{suffix}")))
}
fn regular_or_missing(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => Err(format!("unsafe non-regular file: {}", path.display())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
fn check_tree(path: &Path, depth: usize) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !m.is_dir() || depth > 3 {
        return Err(format!("unsafe recovery directory: {}", path.display()));
    }
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            let name = entry.file_name();
            let allowed = match depth {
                0 => ["metadata", "train", "val", "test"].contains(&name.to_str().unwrap_or("")),
                1 => ["images", "labels"].contains(&name.to_str().unwrap_or("")),
                _ => false,
            };
            if !allowed {
                return Err(format!(
                    "unexpected recovery directory: {}",
                    entry.path().display()
                ));
            }
            check_tree(&entry.path(), depth + 1)?;
        } else if !kind.is_file() {
            return Err(format!("unsafe recovery entry: {}", entry.path().display()));
        }
    }
    Ok(())
}

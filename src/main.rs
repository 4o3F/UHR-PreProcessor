use std::{
    fs,
    io::Write,
    path::PathBuf,
    process,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use clap::{Parser, Subcommand};

use uhr_preprocessor::{
    candidate_scan::scan, config::LoadedConfig, discovery::discover,
    extraction::extract_with_state, label_cache::prepare_labels, logging, split_plan::plan,
    state_store::StateStore, validator::validate_base,
};

#[derive(Parser)]
#[command(
    version,
    about = "Prepare spatially isolated remote-sensing segmentation datasets"
)]
struct Cli {
    /// Path to the TOML configuration file (required for all commands).
    // Clap forbids required global arguments; the non-optional field enforces
    // presence when Clap converts the parsed matches into Cli.
    #[arg(long, global = true, required = false, value_name = "FILE")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Freeze image-only pretraining windows without reading image pixels.
    PlanPretrain,
    /// Extract or recover an image-only pretraining dataset.
    Pretrain,
    /// Independently validate image-only pretraining pixels and metadata.
    ValidatePretrain,
    /// Validate configuration and print its content hash.
    CheckConfig,
    /// Inspect image/label pairs and publish the scene catalogue.
    Discover,
    /// Convert RGB labels into georeferenced class-index caches.
    PrepareLabels,
    /// Scan label windows and aggregate spatial units.
    Scan,
    /// Freeze deterministic splits and guard-filtered extraction tasks.
    Plan,
    /// Prepare labels and a frozen dataset plan, without writing image patches.
    DryRun,
    /// Extract image/label windows from the frozen plan.
    Extract,
    /// Verify delivered base patches and cross-split spatial isolation.
    ValidateBase,
    /// Validate the final dataset in the supported base-only mode.
    Validate,
    /// Validate the dataset and print its statistics.
    Stats,
    /// Run the complete serial base-data pipeline.
    Run,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::PlanPretrain => "plan-pretrain",
            Self::Pretrain => "pretrain",
            Self::ValidatePretrain => "validate-pretrain",
            Self::CheckConfig => "check-config",
            Self::Discover => "discover",
            Self::PrepareLabels => "prepare-labels",
            Self::Scan => "scan",
            Self::Plan => "plan",
            Self::DryRun => "dry-run",
            Self::Extract => "extract",
            Self::ValidateBase => "validate-base",
            Self::Validate => "validate",
            Self::Stats => "stats",
            Self::Run => "run",
        }
    }
}

fn main() -> process::ExitCode {
    let cli = Cli::parse();
    let command = cli.command.name();
    let (telemetry, warnings) = logging::init();
    let run_id = format!(
        "{}-{}",
        process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let span = tracing::error_span!("run", %run_id, command, worker_id = "main");
    let success = span.in_scope(|| {
        let started = Instant::now();
        for (error_code, error) in warnings {
            tracing::warn!(stage = "telemetry", error_code, %error, "telemetry configuration fallback");
        }
        tracing::info!(stage = "cli", "command started");
        let result = run(cli, &run_id);
        logging::command_metrics(command, if result.is_ok() { "success" } else { "error" },
            started.elapsed().as_secs_f64());
        match result {
            Ok(()) => {
                tracing::info!(stage = "cli", elapsed_ms = started.elapsed().as_millis() as u64, "command completed");
                true
            }
            Err(message) => {
                tracing::error!(stage = "cli", error_code = "COMMAND_FAILED", error = %message, "command failed");
                false
            }
        }
    });
    // Closing the root span before shutdown lets the SDK export the complete trace.
    drop(span);
    telemetry.shutdown();
    if success {
        process::ExitCode::SUCCESS
    } else {
        process::ExitCode::FAILURE
    }
}

fn run(
    Cli {
        config: path,
        command,
    }: Cli,
    run_id: &str,
) -> Result<(), String> {
    let pretrain_action = match command {
        Command::PlanPretrain => Some(uhr_preprocessor::pretrain::Action::Plan),
        Command::Pretrain => Some(uhr_preprocessor::pretrain::Action::Extract),
        Command::ValidatePretrain => Some(uhr_preprocessor::pretrain::Action::Validate),
        _ => None,
    };
    if let Some(action) = pretrain_action {
        return uhr_preprocessor::pretrain::run(&path, action);
    }
    let config = logging::stage("config", "CONFIG_FAILED", || {
        LoadedConfig::load(&path).map_err(|e| e.to_string())
    })?;
    tracing::debug!(stage = "config", config_hash = %config.config_hash, "configuration loaded");
    if matches!(command, Command::CheckConfig) {
        tracing::info!(stage="check-config", config_hash=%config.config_hash, classes=config.classes.len(), "configuration validated");
        return Ok(());
    }
    let _workspace_lock = logging::stage("workspace-lock", "WORKSPACE_LOCKED", || {
        uhr_preprocessor::recovery::ProcessLock::workspace(&config)
    })?;
    let _output_lock = logging::stage("output-lock", "OUTPUT_LOCKED", || {
        uhr_preprocessor::recovery::ProcessLock::output(&config)
    })?;
    let mut store = logging::stage("state-open", "STATE_OPEN_FAILED", || {
        StateStore::open(&config.work_root.join("state.sqlite")).map_err(|e| e.to_string())
    })?;
    store.reconcile_interrupted().map_err(|e| e.to_string())?;
    store
        .begin_run(run_id, command.name(), &config, &path)
        .map_err(|e| e.to_string())?;
    let mut last_stage = "discover";
    let result = (|| {
        let catalogue = discover(&config)?;
        last_stage = "state-catalogue";
        store
            .catalogue(run_id, &catalogue)
            .map_err(|e| e.to_string())?;
        let mut state = RunState {
            store: &mut store,
            run_id,
            catalogue: &catalogue,
            config: &config,
            current_stage: command.name(),
        };
        let result = execute(command, &mut state);
        last_stage = state.current_stage;
        result
    })();
    if let Err(error) = store.finish_run(run_id, last_stage, &result) {
        tracing::error!(error_code="STATE_FINALIZE_FAILED",%error,"could not persist command outcome");
        if result.is_ok() {
            return Err(error.to_string());
        }
    }
    result
}

struct RunState<'a> {
    store: &'a mut StateStore,
    run_id: &'a str,
    catalogue: &'a uhr_preprocessor::discovery::SceneCatalogue,
    config: &'a LoadedConfig,
    current_stage: &'static str,
}

impl RunState<'_> {
    fn record<T: serde::Serialize>(
        &mut self,
        stage: &'static str,
        summary: &T,
    ) -> Result<(), String> {
        self.current_stage = "state-snapshot";
        logging::stage("state-snapshot", "STATE_SNAPSHOT_FAILED", || {
            self.store
                .record_stage(self.run_id, stage, self.config, self.catalogue, summary)
                .map_err(|e| e.to_string())
        })
    }
}

fn execute(command: Command, state: &mut RunState<'_>) -> Result<(), String> {
    let config = state.config;
    let stage = command.name();
    state.current_stage = stage;
    match command {
        Command::PlanPretrain | Command::Pretrain | Command::ValidatePretrain => {
            Err("pretraining command must use the image-only workflow".into())
        }
        Command::CheckConfig => {
            tracing::info!(stage, config_hash = %config.config_hash, classes = config.classes.len(),
                "configuration validated");
            Ok(())
        }
        Command::Discover => {
            let catalogue = state.catalogue;
            let destination = publish_catalogue(config, catalogue)?;
            state.record(stage, catalogue)?;
            tracing::info!(stage, scenes = catalogue.scenes.len(), catalogue = %destination.display(),
                "catalogue published");
            Ok(())
        }
        Command::PrepareLabels => {
            let result = prepare_labels(config)?;
            state.record(
                stage,
                &serde_json::json!({"written":result.written,"reused":result.reused}),
            )?;
            tracing::info!(
                stage,
                labels_written = result.written,
                labels_reused = result.reused,
                "labels prepared"
            );
            Ok(())
        }
        Command::Scan => {
            let result = scan(config)?;
            state.record(stage, &result)?;
            tracing::info!(
                stage,
                candidates = result.candidate_count,
                accepted = result.accepted_candidate_count,
                spatial_units = result.unit_count,
                "candidate scan completed"
            );
            Ok(())
        }
        Command::Plan => {
            let result = plan(config)?;
            state.record(stage, &result)?;
            tracing::info!(stage, planned = result.task_count, rejected = result.rejected_count,
                split_counts = ?result.split_counts, "extraction plan frozen");
            Ok(())
        }
        Command::Extract => {
            state.current_stage = "state-tasks";
            let ledger = logging::stage("state-tasks", "STATE_TASKS_FAILED", || {
                state
                    .store
                    .task_ledger(state.run_id, config)
                    .map_err(|e| e.to_string())
            })?;
            state.current_stage = stage;
            let result = extract_with_state(config, Some(&ledger))?;
            state.record(stage, &result)?;
            tracing::info!(stage, completed = result.completed_count,
                rejected_nodata = result.rejected_nodata_count, dataset = %config.output_root.display(),
                "dataset extracted");
            Ok(())
        }
        Command::ValidateBase | Command::Validate => {
            let result = validate_base(config)?;
            state.record("validate-base", &result)?;
            tracing::info!(
                stage,
                validated = result.completed_count,
                rejected_nodata = result.rejected_nodata_count,
                checked_cross_split_pairs = result.checked_cross_split_pairs,
                "dataset validated"
            );
            Ok(())
        }
        Command::Stats => {
            let validation = validate_base(config)?;
            state.record("validate-base", &validation)?;
            state.current_stage = stage;
            let stats = logging::stage("stats", "STATS_FAILED", || {
                let bytes = fs::read(config.output_root.join("metadata/stats.json"))
                    .map_err(|e| format!("read validated stats: {e}"))?;
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .map_err(|e| format!("parse validated stats: {e}"))
            })?;
            tracing::info!(stage, dataset = %config.output_root.display(), stats = %stats,
                "dataset statistics");
            Ok(())
        }
        Command::Run => {
            for command in [
                Command::Discover,
                Command::PrepareLabels,
                Command::Scan,
                Command::Plan,
                Command::Extract,
                Command::ValidateBase,
            ] {
                execute(command, state)?;
            }
            tracing::info!(stage, dataset = %config.output_root.display(),
                "dataset pipeline completed");
            Ok(())
        }
        Command::DryRun => {
            for command in [Command::Discover, Command::PrepareLabels, Command::Scan] {
                execute(command, state)?;
            }
            state.current_stage = "plan";
            let plan = uhr_preprocessor::split_plan::plan_for_dry_run(config)?;
            state.record("plan", &plan)?;
            state.current_stage = "plan-statistics";
            let report = uhr_preprocessor::plan_stats::summarize(config)?;
            state.record("dry-run", &report)?;
            tracing::info!(stage,candidates=report["candidate_count"].as_u64(),planned=report["planned_count"].as_u64(),
                statistics=%config.work_root.join("metadata/stats.json").display(),"dataset dry run planned");
            Ok(())
        }
    }
}

fn publish_catalogue(
    config: &LoadedConfig,
    catalogue: &uhr_preprocessor::discovery::SceneCatalogue,
) -> Result<std::path::PathBuf, String> {
    logging::stage("publish-catalogue", "CATALOGUE_PUBLICATION_FAILED", || {
        fs::create_dir_all(&config.work_root)
            .map_err(|e| format!("create work directory {}: {e}", config.work_root.display()))?;
        let destination = config.work_root.join("scenes.json");
        let temporary = config
            .work_root
            .join(format!(".scenes.json.tmp-{}", process::id()));
        let mut file = fs::File::create(&temporary)
            .map_err(|e| format!("create {}: {e}", temporary.display()))?;
        serde_json::to_writer_pretty(&mut file, catalogue)
            .map_err(|e| format!("serialize catalogue: {e}"))?;
        file.write_all(b"\n")
            .map_err(|e| format!("write catalogue: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync catalogue: {e}"))?;
        fs::rename(&temporary, &destination)
            .map_err(|e| format!("publish {}: {e}", destination.display()))?;
        Ok(destination)
    })
}

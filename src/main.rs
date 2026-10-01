use std::{
    fs,
    io::Write,
    path::PathBuf,
    process,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use clap::{Parser, Subcommand};

use uhr_preprocessor::{
    candidate_scan::scan, config::LoadedConfig, discovery::discover, extraction::extract,
    label_cache::prepare_labels, logging, split_plan::plan, validator::validate_base,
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
            Self::CheckConfig => "check-config",
            Self::Discover => "discover",
            Self::PrepareLabels => "prepare-labels",
            Self::Scan => "scan",
            Self::Plan => "plan",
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
        let result = run(cli);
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
) -> Result<(), String> {
    let config = logging::stage("config", "CONFIG_FAILED", || {
        LoadedConfig::load(path).map_err(|e| e.to_string())
    })?;
    tracing::debug!(stage = "config", config_hash = %config.config_hash, "configuration loaded");
    let stage = command.name();
    match command {
        Command::CheckConfig => {
            tracing::info!(stage, config_hash = %config.config_hash, classes = config.classes.len(),
                "configuration validated");
            Ok(())
        }
        Command::Discover => {
            let catalogue = discover(&config)?;
            let destination = publish_catalogue(&config, &catalogue)?;
            tracing::info!(stage, scenes = catalogue.scenes.len(), catalogue = %destination.display(),
                "catalogue published");
            Ok(())
        }
        Command::PrepareLabels => {
            let result = prepare_labels(&config)?;
            tracing::info!(
                stage,
                labels_written = result.written,
                labels_reused = result.reused,
                "labels prepared"
            );
            Ok(())
        }
        Command::Scan => {
            let result = scan(&config)?;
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
            let result = plan(&config)?;
            tracing::info!(stage, planned = result.task_count, rejected = result.rejected_count,
                split_counts = ?result.split_counts, "extraction plan frozen");
            Ok(())
        }
        Command::Extract => {
            let result = extract(&config)?;
            tracing::info!(stage, completed = result.completed_count,
                rejected_nodata = result.rejected_nodata_count, dataset = %config.output_root.display(),
                "dataset extracted");
            Ok(())
        }
        Command::ValidateBase | Command::Validate => {
            let result = validate_base(&config)?;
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
            validate_base(&config)?;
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
            let catalogue = discover(&config)?;
            publish_catalogue(&config, &catalogue)?;
            prepare_labels(&config)?;
            scan(&config)?;
            plan(&config)?;
            extract(&config)?;
            let result = validate_base(&config)?;
            tracing::info!(stage, validated = result.completed_count, dataset = %config.output_root.display(),
                "dataset pipeline completed");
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

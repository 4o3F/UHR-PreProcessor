//! Linux pressure runner: SDK metrics plus external GNU time, no run.json rewrites.
use clap::Parser;
use opentelemetry_proto::tonic::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    common::v1::any_value::Value as Attribute,
    metrics::v1::{metric::Data, number_data_point::Value as Number},
};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use uhr_preprocessor::{
    config::LoadedConfig,
    logging,
    split_plan::{ExtractionTask, PlanSummary, RejectionRecord, Split},
};

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut input = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[derive(Parser)]
struct Cli {
    /// An explicit policy with prepared labels and a complete frozen base plan.
    #[arg(long)]
    config: PathBuf,
    /// Measure scan (including label preparation) and planning before extraction.
    #[arg(long)]
    prepare: bool,
    #[arg(long)]
    report_dir: PathBuf,
    #[arg(long, value_delimiter = ',', default_value = "1,2,4")]
    workers: Vec<usize>,
    /// Zero executes the complete plan; positive values select evenly within splits.
    #[arg(long, value_delimiter = ',', default_value = "64,256,1024")]
    task_counts: Vec<u64>,
    #[arg(long, default_value_t = 64)]
    rss_tolerance_mb: u64,
    /// Allowed peak RSS growth between smallest/largest selected plans at fixed workers.
    #[arg(long, default_value_t = 64)]
    rss_growth_tolerance_mb: u64,
}

fn index(split: Split) -> usize {
    match split {
        Split::Train => 0,
        Split::Val => 1,
        Split::Test => 2,
    }
}

fn subset(base: &Path, work: &Path, requested: u64) -> Result<PlanSummary, String> {
    let mut plan: PlanSummary =
        serde_json::from_slice(&fs::read(base.join("plan.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if plan.schema_version != 1
        || plan.algorithm_version != 1
        || file_sha256(&base.join("extraction_plan.jsonl"))? != plan.plan_sha256
        || file_sha256(&base.join("plan_rejections.jsonl"))? != plan.rejections_sha256
    {
        return Err("base plan schema or record hashes do not match".into());
    }
    let count = if requested == 0 {
        plan.task_count
    } else {
        requested
    };
    if count > plan.task_count
        || count < plan.split_counts.iter().filter(|n| **n > 0).count() as u64
    {
        return Err(
            "requested subset cannot cover each populated split or exceeds the base plan".into(),
        );
    }
    fs::create_dir(work).map_err(|e| e.to_string())?;
    symlink(base.join("labels"), work.join("labels")).map_err(|e| e.to_string())?;
    let mut quotas = plan.split_counts.map(|n| {
        if n == 0 {
            0
        } else {
            (count as u128 * n as u128 / plan.task_count as u128) as u64
        }
        .max(u64::from(n > 0))
        .min(n)
    });
    while quotas.iter().sum::<u64>() > count {
        let i = (0..3)
            .filter(|i| quotas[*i] > 1)
            .max_by_key(|i| quotas[*i])
            .ok_or("subset quota overflow")?;
        quotas[i] -= 1;
    }
    while quotas.iter().sum::<u64>() < count {
        let i = (0..3)
            .filter(|i| quotas[*i] < plan.split_counts[*i])
            .max_by_key(|i| plan.split_counts[*i] - quotas[*i])
            .ok_or("subset quota deficit")?;
        quotas[i] += 1;
    }
    let mut seen = [0u64; 3];
    let mut selected = [0u64; 3];
    let mut tasks =
        fs::File::create(work.join("extraction_plan.jsonl")).map_err(|e| e.to_string())?;
    fs::copy(
        base.join("plan_rejections.jsonl"),
        work.join("plan_rejections.jsonl"),
    )
    .map_err(|e| e.to_string())?;
    let mut rejected = fs::OpenOptions::new()
        .append(true)
        .open(work.join("plan_rejections.jsonl"))
        .map_err(|e| e.to_string())?;
    let source = fs::File::open(base.join("extraction_plan.jsonl")).map_err(|e| e.to_string())?;
    for line in BufReader::new(source).lines() {
        let line = line.map_err(|e| e.to_string())?;
        let task: ExtractionTask = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        let i = index(task.split);
        let before = seen[i] as u128 * quotas[i] as u128 / plan.split_counts[i] as u128;
        seen[i] += 1;
        let after = seen[i] as u128 * quotas[i] as u128 / plan.split_counts[i] as u128;
        if after > before {
            writeln!(tasks, "{line}").map_err(|e| e.to_string())?;
            selected[i] += 1;
        } else {
            let row = RejectionRecord {
                candidate_id: task.patch_id,
                scene_id: task.scene_id,
                split: Some(task.split),
                reason: "BENCHMARK_NOT_SELECTED".into(),
            };
            serde_json::to_writer(&mut rejected, &row).map_err(|e| e.to_string())?;
            writeln!(rejected).map_err(|e| e.to_string())?;
            plan.rejected_count += 1;
        }
    }
    if seen != plan.split_counts || selected != quotas {
        return Err("base plan row counts differ from summary".into());
    }
    tasks.sync_all().map_err(|e| e.to_string())?;
    rejected.sync_all().map_err(|e| e.to_string())?;
    plan.task_count = count;
    plan.split_counts = selected;
    plan.plan_sha256 = file_sha256(&work.join("extraction_plan.jsonl"))?;
    plan.rejections_sha256 = file_sha256(&work.join("plan_rejections.jsonl"))?;
    fs::write(
        work.join("plan.json"),
        serde_json::to_vec_pretty(&plan).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(plan)
}

fn attrs(values: &[opentelemetry_proto::tonic::common::v1::KeyValue]) -> Value {
    Value::Object(
        values
            .iter()
            .map(|a| {
                (
                    a.key.clone(),
                    match a.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(Attribute::StringValue(s)) => json!(s),
                        Some(Attribute::IntValue(n)) => json!(n),
                        Some(Attribute::DoubleValue(n)) => json!(n),
                        Some(Attribute::BoolValue(n)) => json!(n),
                        _ => Value::Null,
                    },
                )
            })
            .collect(),
    )
}
fn number(value: &Option<Number>) -> Value {
    match value {
        Some(Number::AsInt(n)) => json!(n),
        Some(Number::AsDouble(n)) => json!(n),
        None => Value::Null,
    }
}
fn metrics(bytes: &[u8]) -> Result<BTreeMap<String, Value>, String> {
    let request = ExportMetricsServiceRequest::decode(bytes).map_err(|e| e.to_string())?;
    let mut result = BTreeMap::new();
    for metric in request
        .resource_metrics
        .into_iter()
        .flat_map(|r| r.scope_metrics)
        .flat_map(|s| s.metrics)
    {
        let points: Vec<Value> = match metric.data {
            Some(Data::Histogram(h)) => h
                .data_points
                .iter()
                .map(|p| {
                    json!({"attributes":attrs(&p.attributes),
                "count":p.count,"sum":p.sum,"min":p.min,"max":p.max})
                })
                .collect(),
            Some(Data::Gauge(g)) => g
                .data_points
                .iter()
                .map(|p| json!({"attributes":attrs(&p.attributes),"value":number(&p.value)}))
                .collect(),
            Some(Data::Sum(s)) => s
                .data_points
                .iter()
                .map(|p| json!({"attributes":attrs(&p.attributes),"value":number(&p.value)}))
                .collect(),
            _ => return Err(format!("unsupported SDK metric type: {}", metric.name)),
        };
        result.insert(metric.name, json!(points));
    }
    Ok(result)
}

fn measure(binary: &Path, config: &Path, command: &str, dir: &Path) -> Result<Value, String> {
    let stdout =
        fs::File::create(dir.join(format!("{command}.stdout"))).map_err(|e| e.to_string())?;
    let stderr = fs::File::create(dir.join(format!("{command}.log"))).map_err(|e| e.to_string())?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let endpoint = format!(
        "http://{}/v1/metrics",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let receiver = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut last = None;
        while !stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(|e| e.to_string())?;
            let mut input = BufReader::new(&mut stream);
            let mut header = String::new();
            input.read_line(&mut header).map_err(|e| e.to_string())?;
            if !header.starts_with("POST /v1/metrics ") {
                return Err("unexpected OTLP path".into());
            }
            let mut length = None;
            loop {
                header.clear();
                if input.read_line(&mut header).map_err(|e| e.to_string())? == 0 {
                    return Err("truncated HTTP header".into());
                }
                if header == "\r\n" {
                    break;
                }
                if let Some((key, value)) = header.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().map_err(|e| e.to_string())?);
                }
            }
            let length = length
                .filter(|n| *n <= 4 * 1024 * 1024)
                .ok_or("missing or oversized OTLP payload")?;
            let mut body = vec![0; length];
            input.read_exact(&mut body).map_err(|e| e.to_string())?;
            drop(input);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
            last = Some(body);
        }
        last.ok_or_else(|| "no SDK metrics received".into())
    });
    let resource = dir.join(format!("{command}.resource.json"));
    let output = Command::new("/usr/bin/time")
        .args(["-f", "{\"wall_seconds\":%e,\"user_seconds\":%U,\"system_seconds\":%S,\"cpu_percent\":\"%P\",\"peak_rss_kib\":%M,\"input_blocks\":%I,\"output_blocks\":%O,\"exit_code\":%x}", "-o"])
        .arg(&resource).arg(binary).arg(command).arg("--config").arg(config)
        .env("OTEL_SDK_DISABLED", "false").env("OTEL_TRACES_EXPORTER", "none").env("OTEL_METRICS_EXPORTER", "otlp")
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT").env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", endpoint)
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS").env_remove("OTEL_EXPORTER_OTLP_METRICS_HEADERS")
        .env("OTEL_METRIC_EXPORT_INTERVAL", "600000").env("OTEL_EXPORTER_OTLP_TIMEOUT", "5000")
        .env("NO_PROXY", "127.0.0.1,localhost").env("no_proxy", "127.0.0.1,localhost")
        .env("RUST_LOG", "info").env("GDAL_NUM_THREADS", "1")
        .stdout(stdout).stderr(stderr).status();
    done.store(true, Ordering::SeqCst);
    let received = receiver.join().map_err(|_| "OTLP receiver panicked")?;
    let status = output.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!(
            "{command} failed: inspect {}",
            dir.join(format!("{command}.log")).display()
        ));
    }
    let bytes = received?;
    fs::write(dir.join(format!("{command}.otlp.pb")), &bytes).map_err(|e| e.to_string())?;
    let usage: Value = serde_json::from_slice(&fs::read(resource).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let sdk = metrics(&bytes)?;
    let duration = sdk
        .get("uhr.stage.duration_seconds")
        .and_then(|v| v.as_array())
        .and_then(|points| {
            points.iter().find(|p| {
                p["attributes"]["stage"] == command && p["attributes"]["outcome"] == "success"
            })
        })
        .and_then(|p| p["sum"].as_f64())
        .filter(|v| *v > 0.0);
    let total = |name: &str, stage: Option<&str>, outcome: Option<&str>| -> f64 {
        sdk.get(name)
            .and_then(|v| v.as_array())
            .map(|ps| {
                ps.iter()
                    .filter(|p| {
                        stage.is_none_or(|s| p["attributes"]["stage"] == s)
                            && outcome.is_none_or(|s| p["attributes"]["outcome"] == s)
                    })
                    .filter_map(|p| p["value"].as_f64())
                    .sum()
            })
            .unwrap_or(0.0)
    };
    let rate = |v: f64| duration.map(|d| v / d);
    let benchmark = json!({
        "candidate_scan_patches_per_second":if command=="scan" {rate(total("uhr.work.items",Some("scan"),None))}else{None},
        "image_extraction_patches_per_second":if command=="extract" {rate(total("uhr.work.items",Some("extract"),Some("COMPLETED")))}else{None},
        "decoded_read_mib_per_second":rate(total("uhr.raster.decoded_read_bytes",None,None)/1048576.0),
        "decoded_write_mib_per_second":rate(total("uhr.raster.decoded_write_bytes",None,None)/1048576.0),
        "gdal_read_errors":total("uhr.gdal.read_errors",None,None),
        "rejected_counts":sdk.get("uhr.rejections"),
        "augmentation_samples_per_second":Value::Null,
        "io_basis":"SDK decoded RasterIO buffer bytes, including repeat reads and dtype conversion; not compressed bytes or device bandwidth",
        "augmentation_scope":"not implemented until Phase 4"});
    Ok(json!({"resource":usage,"sdk_metrics":sdk,"benchmark":benchmark}))
}

fn dataset_digest(root: &Path) -> Result<(String, u64), String> {
    fn visit(path: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
        for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                visit(&entry.path(), files)?;
            } else if entry.file_name() != "run.json" {
                files.push(entry.path());
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    visit(root, &mut files)?;
    files.sort();
    let mut digest = Sha256::new();
    let mut bytes = 0;
    for path in files {
        let relative = path
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy();
        digest.update((relative.len() as u64).to_le_bytes());
        digest.update(relative.as_bytes());
        digest.update(file_sha256(&path)?.as_bytes());
        bytes += path.metadata().map_err(|e| e.to_string())?.len();
    }
    Ok((format!("{digest:x}", digest = digest.finalize()), bytes))
}

fn point<'a>(
    measurement: &'a Value,
    metric: &str,
    attribute: Option<(&str, &str)>,
) -> Result<&'a Value, String> {
    measurement["sdk_metrics"][metric]
        .as_array()
        .and_then(|points| {
            points
                .iter()
                .find(|p| attribute.is_none_or(|(key, value)| p["attributes"][key] == value))
        })
        .ok_or_else(|| format!("missing SDK metric {metric}"))
}

fn source_storage(path: &Path) -> Result<Value, String> {
    let canonical = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let mount = Command::new("findmnt")
        .args([
            "-T",
            canonical.to_str().ok_or("non-UTF8 source path")?,
            "-o",
            "SOURCE,FSTYPE,OPTIONS",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(json!({"path":canonical,"mount":String::from_utf8_lossy(&mount.stdout)}))
}

fn save_report(dir: &Path, report: &Value) -> Result<(), String> {
    fs::write(
        dir.join("pressure.json"),
        serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn run(cli: Cli) -> Result<(), String> {
    if cli.workers.is_empty() || cli.workers.iter().any(|n| !(1..=256).contains(n)) {
        return Err("workers must be in 1..=256".into());
    }
    if cli.task_counts.is_empty() {
        return Err("task counts must not be empty".into());
    }
    if cli.report_dir.exists() {
        return Err("report directory already exists".into());
    }
    let config = LoadedConfig::load(&cli.config).map_err(|e| e.to_string())?;
    let binary = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .and_then(Path::parent)
        .ok_or("cannot locate binary")?
        .join("uhr-preprocessor");
    if !binary.is_file() {
        return Err("build the CLI in the same Cargo profile first".into());
    }
    let mut policy: toml::Value =
        toml::from_str(&fs::read_to_string(&cli.config).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    policy["input"]["images_dir"] = config.images_dir.display().to_string().into();
    policy["input"]["labels_dir"] = config.labels_dir.display().to_string().into();
    fs::create_dir_all(&cli.report_dir).map_err(|e| e.to_string())?;
    let report_dir = fs::canonicalize(&cli.report_dir).map_err(|e| e.to_string())?;
    let catalogue = uhr_preprocessor::discovery::discover(&config)?;
    let storage: Vec<_> = catalogue
        .scenes
        .iter()
        .map(|scene| {
            Ok(
                json!({"scene_id":scene.scene_id,"image":source_storage(&scene.image.path)?,
            "label":source_storage(&scene.label.path)?}),
            )
        })
        .collect::<Result<_, String>>()?;
    let mut report = json!({"schema_version":1,"method":"evenly subsampled frozen plan; excluded rows become BENCHMARK_NOT_SELECTED",
        "configuration":cli.config,"config_hash":config.config_hash,"memory_budget_bytes":config.memory_budget_bytes,
        "cli_sha256":file_sha256(&binary)?,"software_version":env!("CARGO_PKG_VERSION"),
        "rss_tolerance_mb":cli.rss_tolerance_mb,"rss_growth_tolerance_mb":cli.rss_growth_tolerance_mb,
        "scenes":catalogue.scenes,"gdal_version":gdal::version::version_info("RELEASE_NAME"),
        "cpu":fs::read_to_string("/proc/cpuinfo").unwrap_or_default(),"meminfo":fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        "kernel":Command::new("uname").arg("-sr").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
        "source_storage":storage,"output_storage":source_storage(&report_dir)?,
        "acceptance":"in progress","measurements":[]});
    save_report(&report_dir, &report)?;
    if cli.prepare {
        let dir = report_dir.join("preparation");
        fs::create_dir(&dir).map_err(|e| e.to_string())?;
        tracing::info!("pressure label preparation and full scan started");
        let scan = measure(&binary, &cli.config, "scan", &dir)?;
        report["preparation"] = json!({"scan":scan});
        save_report(&report_dir, &report)?;
        let plan = measure(&binary, &cli.config, "plan", &dir)?;
        report["preparation"]["plan"] = plan;
    }
    save_report(&report_dir, &report)?;
    let mut write_report = |row: Value| -> Result<(), String> {
        report["measurements"]
            .as_array_mut()
            .ok_or("invalid report")?
            .push(row);
        save_report(&report_dir, &report)
    };
    let base_plan: PlanSummary = serde_json::from_slice(
        &fs::read(config.work_root.join("plan.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let mut peaks = BTreeMap::<usize, Vec<(u64, u64)>>::new();
    for requested in &cli.task_counts {
        let scale = report_dir.join(format!("tasks-{requested}"));
        fs::create_dir(&scale).map_err(|e| e.to_string())?;
        let work = scale.join("work");
        let plan = subset(&config.work_root, &work, *requested)?;
        let mut reference = None;
        for workers in &cli.workers {
            let dir = scale.join(format!("workers-{workers}"));
            fs::create_dir(&dir).map_err(|e| e.to_string())?;
            let output = dir.join("dataset");
            let cfg_path = dir.join("config.toml");
            policy["output"]["root"] = output.display().to_string().into();
            policy["work"] = toml::Value::Table(toml::map::Map::from_iter([(
                "root".into(),
                work.display().to_string().into(),
            )]));
            policy["performance"] = toml::Value::Table(toml::map::Map::from_iter([
                ("workers".into(), (*workers as i64).into()),
                (
                    "memory_budget".into(),
                    ((config.memory_budget_bytes / 1048576) as i64).into(),
                ),
                (
                    "gdal_cache_mb".into(),
                    ((config.gdal_cache_bytes / 1048576) as i64).into(),
                ),
                (
                    "manifest_buffer_mb".into(),
                    ((config.manifest_buffer_bytes / 1048576) as i64).into(),
                ),
                (
                    "queue_capacity".into(),
                    (config.queue_capacity as i64).into(),
                ),
            ]));
            fs::write(
                &cfg_path,
                toml::to_string_pretty(&policy).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            tracing::info!(
                tasks = plan.task_count,
                workers,
                "pressure extraction started"
            );
            let extraction = measure(&binary, &cfg_path, "extract", &dir)?;
            let validation = measure(&binary, &cfg_path, "validate-base", &dir)?;
            let (digest, output_bytes) = dataset_digest(&output)?;
            let identical = reference
                .as_ref()
                .is_none_or(|expected| expected == &digest);
            if reference.is_none() {
                reference = Some(digest.clone());
            }
            let stats: Value = serde_json::from_slice(
                &fs::read(output.join("metadata/stats.json")).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let seconds = point(
                &extraction,
                "uhr.stage.duration_seconds",
                Some(("stage", "extract")),
            )?["sum"]
                .as_f64()
                .ok_or("invalid SDK duration")?;
            let peak = extraction["resource"]["peak_rss_kib"]
                .as_u64()
                .ok_or("invalid RSS")?;
            let validation_peak = validation["resource"]["peak_rss_kib"]
                .as_u64()
                .ok_or("invalid validation RSS")?;
            let rss_bound = (config.memory_budget_bytes as u64 / 1024)
                .checked_add(
                    cli.rss_tolerance_mb
                        .checked_mul(1024)
                        .ok_or("RSS tolerance overflow")?,
                )
                .ok_or("RSS bound overflow")?;
            let capacity = point(&extraction, "uhr.pipeline.capacity_bytes", None)?["value"]
                .as_u64()
                .ok_or("missing capacity")?;
            let max_bytes = point(&extraction, "uhr.pipeline.admitted_bytes", None)?["max"]
                .as_f64()
                .ok_or("missing byte maximum")?;
            let max_chunks = point(&extraction, "uhr.pipeline.admitted_chunks", None)?["max"]
                .as_f64()
                .ok_or("missing chunk maximum")?;
            let row_limit = point(&extraction, "uhr.manifest.row_limit", None)?["value"]
                .as_u64()
                .ok_or("missing row limit")?;
            let bounded = max_bytes <= capacity as f64
                && max_chunks <= (*workers * (config.queue_capacity + 1)) as f64
                && point(&extraction, "uhr.manifest.sampled_rows", None)?["max"]
                    .as_f64()
                    .ok_or("missing row maximum")?
                    <= row_limit as f64
                && point(&extraction, "uhr.manifest.sampled_bytes", None)?["max"]
                    .as_f64()
                    .ok_or("missing writer maximum")?
                    <= config.manifest_buffer_bytes as f64;
            let zero = [
                "uhr.pipeline.inflight_bytes",
                "uhr.pipeline.outstanding_chunks",
                "uhr.manifest.buffered_rows",
                "uhr.manifest.buffered_bytes",
            ]
            .iter()
            .all(|n| point(&extraction, n, None).is_ok_and(|p| p["value"] == 0));
            let passed = identical
                && bounded
                && zero
                && peak <= rss_bound
                && validation_peak <= rss_bound
                && seconds > 0.0;
            write_report(
                json!({"planned_tasks":plan.task_count,"base_tasks":base_plan.task_count,"workers":workers,
                "plan_sha256":plan.plan_sha256,"base_plan_sha256":base_plan.plan_sha256,"dataset_digest_excluding_run_json":digest,
                "identical_across_workers":identical,"controlled_buffers_bounded":bounded,"exit_gauges_zero":zero,
                "max_outstanding_capacity_fraction":max_chunks/(*workers*(config.queue_capacity+1)) as f64,
                "max_inflight_byte_capacity_fraction":max_bytes/capacity as f64,
                "utilization_basis":"admitted chunks include queued, executing and completed-but-uncollected work; these fractions are not individual FIFO queue lengths",
                "rss_bound_kib":rss_bound,"extraction_patches_per_second":stats["completed_count"].as_f64().ok_or("invalid count")?/seconds,
                "output_mb_per_second":output_bytes as f64/1048576.0/seconds,"output_bytes":output_bytes,"stats":stats,
                "extract":extraction,"validate_base":validation,"passed":passed}),
            )?;
            peaks
                .entry(*workers)
                .or_default()
                .push((plan.task_count, peak));
            if !passed {
                return Err(format!(
                    "pressure acceptance failed: inspect {}",
                    report_dir.join("pressure.json").display()
                ));
            }
            fs::remove_dir_all(&output).map_err(|e| e.to_string())?;
            tracing::info!(
                tasks = plan.task_count,
                workers,
                peak_rss_kib = peak,
                "pressure run verified"
            );
        }
    }
    let growth: Vec<_> = peaks.iter_mut().map(|(workers,values)| {
        values.sort(); let delta = values.last().unwrap().1.saturating_sub(values.first().unwrap().1);
        json!({"workers":workers,"smallest_tasks":values.first().unwrap().0,"largest_tasks":values.last().unwrap().0,
            "peak_growth_kib":delta,"passed":delta<=cli.rss_growth_tolerance_mb.saturating_mul(1024)})
    }).collect();
    let passed = growth.iter().all(|v| v["passed"] == true);
    report["rss_growth"] = json!(growth);
    report["acceptance"] = json!(if passed {
        "passed"
    } else {
        "failed RSS growth"
    });
    fs::write(
        report_dir.join("pressure.json"),
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if !passed {
        return Err("RSS growth exceeded declared tolerance".into());
    }
    tracing::info!(report=%report_dir.join("pressure.json").display(),"pressure acceptance passed");
    Ok(())
}

fn main() -> process::ExitCode {
    let cli = Cli::parse();
    let report_existed = cli.report_dir.exists();
    let report_path = cli.report_dir.join("pressure.json");
    let (telemetry, _) = logging::init();
    let result = logging::stage("pressure", "PRESSURE_FAILED", || run(cli));
    if !report_existed
        && let Err(error) = &result
        && let Ok(bytes) = fs::read(&report_path)
        && let Ok(mut report) = serde_json::from_slice::<Value>(&bytes)
    {
        report["acceptance"] = json!("failed");
        report["error"] = json!(error);
        if let Err(error) = save_report(report_path.parent().expect("report parent"), &report) {
            tracing::error!(error_code="PRESSURE_REPORT_FAILED",%error,"cannot save failure report");
        }
    }
    telemetry.shutdown();
    if result.is_ok() {
        process::ExitCode::SUCCESS
    } else {
        process::ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn subsets_keep_every_split_and_preserve_order_hashes_and_accounting() {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("uhr-pressure-subset-{}", process::id())));
        let base = fixture.0.join("base");
        fs::create_dir_all(base.join("labels")).unwrap();
        let rows: Vec<_> = (0..40).map(|n| json!({
            "patch_id":format!("patch-{n}"),"scene_id":"scene","scene_group_id":"group",
            "spatial_unit_id":"unit","split":if n < 36 {"train"} else if n < 39 {"val"} else {"test"},
            "pixel_x":n,"pixel_y":0,"width":1,"height":1,
            "world_bbox":{"min_x":0.0,"min_y":0.0,"max_x":1.0,"max_y":1.0},
            "class_histogram":[1],"valid_pixel_count":1,"valid_ratio":1.0,
            "output_image_path":"image.tif","output_label_path":"label.tif"
        }).to_string()).collect();
        fs::write(base.join("extraction_plan.jsonl"), rows.join("\n") + "\n").unwrap();
        fs::write(base.join("plan_rejections.jsonl"), "").unwrap();
        let plan = PlanSummary {
            schema_version: 1,
            algorithm_version: 1,
            config_hash: "config".into(),
            source_fingerprints: vec![],
            scan_candidates_sha256: "scan".into(),
            scan_units_sha256: "units".into(),
            plan_sha256: file_sha256(&base.join("extraction_plan.jsonl")).unwrap(),
            rejections_sha256: file_sha256(&base.join("plan_rejections.jsonl")).unwrap(),
            assignments: vec![],
            task_count: 40,
            rejected_count: 0,
            split_counts: [36, 3, 1],
        };
        fs::write(base.join("plan.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
        for count in [3, 7, 40, 0] {
            let first = fixture.0.join(format!("first-{count}"));
            let second = fixture.0.join(format!("second-{count}"));
            let selected = subset(&base, &first, count).unwrap();
            let repeated = subset(&base, &second, count).unwrap();
            let expected = if count == 0 { 40 } else { count };
            assert_eq!(selected.task_count, expected);
            assert!(selected.split_counts.iter().all(|n| *n > 0));
            assert_eq!(selected.rejected_count, 40 - expected);
            assert_eq!(selected.plan_sha256, repeated.plan_sha256);
            assert_eq!(selected.rejections_sha256, repeated.rejections_sha256);
            let retained = fs::read_to_string(first.join("extraction_plan.jsonl")).unwrap();
            let mut position = 0;
            for row in retained.lines() {
                position += rows[position..].iter().position(|r| r == row).unwrap() + 1;
            }
            if expected == 40 {
                assert_eq!(selected.plan_sha256, plan.plan_sha256);
            }
            assert_eq!(
                selected.task_count + selected.rejected_count,
                plan.task_count
            );
        }
        assert!(subset(&base, &fixture.0.join("invalid"), 2).is_err());
        assert!(subset(&base, &fixture.0.join("excess"), 41).is_err());
        fs::write(base.join("extraction_plan.jsonl"), rows.join("\n")).unwrap();
        assert!(
            subset(&base, &fixture.0.join("corrupt"), 7)
                .unwrap_err()
                .contains("hashes")
        );
    }
}

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use opentelemetry_proto::tonic::{
    collector::{metrics::v1::ExportMetricsServiceRequest, trace::v1::ExportTraceServiceRequest},
    metrics::v1::{metric::Data, number_data_point::Value as Number},
};
use prost::Message;

// A local OTLP/HTTP receiver verifies actual SDK output and shutdown flushing.
fn collect(config: &str, response_status: &str) -> (Output, Vec<(String, Vec<u8>)>) {
    collect_command("check-config", config, response_status)
}

fn collect_command(
    command: &str,
    config: &str,
    response_status: &str,
) -> (Output, Vec<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let response_status = response_status.to_owned();
    let receiver = thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while requests.len() < 2 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("OTLP accept failed: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut length = None;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.expect("OTLP request must have a content length")];
            reader.read_exact(&mut body).unwrap();
            drop(reader);
            write!(stream, "HTTP/1.1 {response_status}\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            requests.push((path, body));
        }
        requests
    });
    let output = Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
        .args([command, "--config", config])
        .env("OTEL_SDK_DISABLED", "false")
        .env("OTEL_TRACES_EXPORTER", "otlp")
        .env("OTEL_METRICS_EXPORTER", "otlp")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_HEADERS")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_HEADERS")
        .env("OTEL_EXPORTER_OTLP_TIMEOUT", "1000")
        .env("OTEL_TRACES_SAMPLER", "always_on")
        .env("OTEL_METRIC_EXPORT_INTERVAL", "60000")
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("RUST_LOG", "off")
        .output()
        .unwrap();
    (output, receiver.join().unwrap())
}

#[test]
fn short_commands_flush_correlated_traces_and_sdk_metrics_on_success_and_failure() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/fixture.toml");
    for (config, status, outcome) in [(fixture, 0, "success"), ("does-not-exist.toml", 1, "error")]
    {
        let (output, requests) = collect(config, "200 OK");
        assert_eq!(
            output.status.code(),
            Some(status),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "RUST_LOG=off must not suppress telemetry or add console output"
        );
        assert_eq!(
            requests.len(),
            2,
            "both signals must flush for a short command"
        );
        let traces = ExportTraceServiceRequest::decode(
            requests
                .iter()
                .find(|(path, _)| path == "/v1/traces")
                .unwrap()
                .1
                .as_slice(),
        )
        .unwrap();
        let spans: Vec<_> = traces
            .resource_spans
            .iter()
            .flat_map(|resource| &resource.scope_spans)
            .flat_map(|scope| &scope.spans)
            .collect();
        let run = spans.iter().find(|span| span.name == "run").unwrap();
        let stage = spans.iter().find(|span| span.name == "stage").unwrap();
        assert_eq!(stage.trace_id, run.trace_id);
        assert_eq!(stage.parent_span_id, run.span_id);
        assert!(run.end_time_unix_nano > run.start_time_unix_nano);
        assert!(
            run.attributes
                .iter()
                .any(|attribute| attribute.key == "run_id")
        );
        assert!(output.stdout.is_empty());
        if status == 0 {
            assert!(
                run.events.iter().any(|event| event
                    .attributes
                    .iter()
                    .any(|attribute| attribute.key == "config_hash")),
                "successful command results must be tracing events"
            );
        }
        if status == 1 {
            assert_eq!(run.status.as_ref().unwrap().code, 2); // OTLP STATUS_CODE_ERROR
        }
        let metrics = ExportMetricsServiceRequest::decode(
            requests
                .iter()
                .find(|(path, _)| path == "/v1/metrics")
                .unwrap()
                .1
                .as_slice(),
        )
        .unwrap();
        let metrics: Vec<_> = metrics
            .resource_metrics
            .iter()
            .flat_map(|resource| &resource.scope_metrics)
            .flat_map(|scope| &scope.metrics)
            .collect();
        let command_count = metrics
            .iter()
            .find(|metric| metric.name == "uhr.commands")
            .unwrap();
        let Some(Data::Sum(sum)) = &command_count.data else {
            panic!("command count must be a SDK counter")
        };
        assert!(sum.is_monotonic);
        assert_eq!(sum.data_points[0].value, Some(Number::AsInt(1)));
        assert!(
            sum.data_points[0]
                .attributes
                .iter()
                .any(|attribute| attribute.key == "outcome"
                    && attribute.value.as_ref().unwrap().value.as_ref()
                        == Some(
                            &opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                                outcome.into()
                            )
                        ))
        );
        let duration = metrics
            .iter()
            .find(|metric| metric.name == "uhr.command.duration_seconds")
            .unwrap();
        let Some(Data::Histogram(histogram)) = &duration.data else {
            panic!("command duration must be a SDK histogram")
        };
        assert_eq!(histogram.data_points[0].count, 1);
        assert!(histogram.data_points[0].sum.unwrap() > 0.0);
        assert!(
            metrics
                .iter()
                .any(|metric| metric.name == "uhr.stage.duration_seconds")
        );
    }
}

#[test]
fn collector_rejection_does_not_change_the_business_exit_code() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/fixture.toml");
    let (output, requests) = collect(fixture, "400 Bad Request");
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    assert_eq!(requests.len(), 2);
}

#[test]
fn parallel_extraction_flushes_worker_spans_with_the_original_run_parent() {
    use gdal::{DriverManager, spatial_ref::SpatialRef};
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use std::fs;

    let root = std::env::temp_dir().join(format!("uhr-parallel-telemetry-{}", std::process::id()));
    fs::create_dir_all(root.join("images")).unwrap();
    fs::create_dir_all(root.join("labels")).unwrap();
    let mut image = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type::<u8, _>(root.join("images/scene.tif"), 64, 64, 1)
        .unwrap();
    image
        .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    drop(image);
    let mut encoder = png::Encoder::new(
        fs::File::create(root.join("labels/scene.png")).unwrap(),
        64,
        64,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&vec![0; 64 * 64 * 3])
        .unwrap();
    let path = root.join("config.toml");
    fs::write(
        &path,
        r#"
[input]
images_dir = "images"
labels_dir = "labels"
[classes]
valid_classes = ["target"]
mapping = [{ id = 0, name = "target", rgb = [0, 0, 0] }]
[patch]
width = 8
height = 8
stride_x = 8
stride_y = 8
min_valid_ratio = 0.5
[spatial]
unit_width = 32
unit_height = 32
[split]
guard_distance = { value = 0.0, unit = "meters" }
[image_filter]
max_nodata_ratio = 0.1
[output]
root = "output"
[performance]
workers = 4
"#,
    )
    .unwrap();
    for command in ["scan", "plan"] {
        let output = Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
            .args([command, "--config"])
            .arg(&path)
            .env("OTEL_SDK_DISABLED", "true")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let (dry, dry_requests) = collect_command("dry-run", path.to_str().unwrap(), "200 OK");
    assert!(dry.status.success());
    assert!(dry.stdout.is_empty() && dry.stderr.is_empty());
    assert!(!root.join("output").exists());
    let request = ExportMetricsServiceRequest::decode(
        dry_requests
            .iter()
            .find(|(p, _)| p == "/v1/metrics")
            .unwrap()
            .1
            .as_slice(),
    )
    .unwrap();
    let dry_metrics: Vec<_> = request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .collect();
    let work = dry_metrics
        .iter()
        .find(|m| m.name == "uhr.work.items")
        .unwrap();
    let Some(Data::Sum(sum)) = &work.data else {
        panic!("work must use SDK counter")
    };
    let scan_total: i64 = sum
        .data_points
        .iter()
        .filter(|p| {
            p.attributes.iter().any(|a| {
                a.key == "stage"
                    && a.value
                        .as_ref()
                        .is_some_and(|v| v.value == Some(Value::StringValue("scan".into())))
            })
        })
        .map(|p| match p.value {
            Some(Number::AsInt(v)) => v,
            _ => panic!("integer work count required"),
        })
        .sum();
    assert_eq!(scan_total, 64);
    let bytes = dry_metrics
        .iter()
        .find(|m| m.name == "uhr.raster.decoded_read_bytes")
        .unwrap();
    let Some(Data::Sum(sum)) = &bytes.data else {
        panic!("bytes must use SDK counter")
    };
    assert_eq!(
        sum.data_points
            .iter()
            .map(|p| match p.value {
                Some(Number::AsInt(v)) => v,
                _ => panic!("integer read bytes required"),
            })
            .sum::<i64>(),
        4096
    );
    let (output, requests) = collect_command("extract", path.to_str().unwrap(), "200 OK");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(requests.len(), 2);
    let traces = ExportTraceServiceRequest::decode(
        requests
            .iter()
            .find(|(path, _)| path == "/v1/traces")
            .unwrap()
            .1
            .as_slice(),
    )
    .unwrap();
    let spans: Vec<_> = traces
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .flat_map(|scope| &scope.spans)
        .collect();
    let run = spans.iter().find(|span| span.name == "run").unwrap();
    let extraction = spans
        .iter()
        .find(|span| {
            span.name == "stage"
                && span.attributes.iter().any(|attribute| {
                    attribute.key == "stage"
                        && matches!(attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                            Some(Value::StringValue(value)) if value == "extract")
                })
        })
        .unwrap();
    assert_eq!(extraction.parent_span_id, run.span_id);
    let workers: Vec<_> = spans.iter().filter(|span| span.name == "worker").collect();
    assert_eq!(workers.len(), 4);
    for worker in workers {
        assert_eq!(worker.trace_id, run.trace_id);
        assert_eq!(worker.parent_span_id, extraction.span_id);
        assert!(worker.end_time_unix_nano >= worker.start_time_unix_nano);
        assert!(worker.end_time_unix_nano <= extraction.end_time_unix_nano);
        assert!(
            worker
                .attributes
                .iter()
                .any(|attribute| attribute.key == "worker_id")
        );
    }
    for patch in spans.iter().filter(|span| span.name == "patch") {
        let scene = spans
            .iter()
            .find(|span| span.span_id == patch.parent_span_id)
            .unwrap();
        assert_eq!(scene.name, "scene");
        let chunk = spans
            .iter()
            .find(|span| span.span_id == scene.parent_span_id)
            .unwrap();
        assert_eq!(chunk.name, "chunk");
        let worker = spans
            .iter()
            .find(|span| span.span_id == chunk.parent_span_id)
            .unwrap();
        assert_eq!(worker.name, "worker");
        assert_eq!(patch.trace_id, run.trace_id);
    }
    let chunks: Vec<_> = spans.iter().filter(|span| span.name == "chunk").collect();
    let collectors: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "collector")
        .collect();
    assert!(!chunks.is_empty());
    assert_eq!(chunks.len(), collectors.len());
    for span in chunks.iter().chain(&collectors) {
        assert_eq!(span.trace_id, run.trace_id);
        assert!(span.end_time_unix_nano >= span.start_time_unix_nano);
        assert!(span.end_time_unix_nano <= extraction.end_time_unix_nano);
        assert!(
            span.attributes
                .iter()
                .any(|attribute| attribute.key == "chunk_id")
        );
    }
    for span in collectors {
        assert_eq!(span.parent_span_id, extraction.span_id);
    }
    let metrics = ExportMetricsServiceRequest::decode(
        requests
            .iter()
            .find(|(path, _)| path == "/v1/metrics")
            .unwrap()
            .1
            .as_slice(),
    )
    .unwrap();
    let metrics: Vec<_> = metrics
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
        .collect();
    let attempts = metrics
        .iter()
        .find(|metric| metric.name == "uhr.patch.attempts")
        .unwrap();
    let Some(Data::Sum(sum)) = &attempts.data else {
        panic!("attempts require an SDK counter")
    };
    assert!(sum.is_monotonic);
    let task_count = fs::read_to_string(root.join(".work/extraction_plan.jsonl"))
        .unwrap()
        .lines()
        .count();
    let total: i64 = sum
        .data_points
        .iter()
        .map(|point| match point.value {
            Some(Number::AsInt(value)) => value,
            _ => panic!("integer attempt count required"),
        })
        .sum();
    assert_eq!(total, task_count as i64);
    for (name, expected) in [
        ("uhr.raster.decoded_read_bytes", task_count * 384),
        ("uhr.raster.decoded_write_bytes", task_count * 128),
    ] {
        let bytes = metrics.iter().find(|m| m.name == name).unwrap();
        let Some(Data::Sum(sum)) = &bytes.data else {
            panic!("bytes must use SDK counter")
        };
        assert_eq!(
            sum.data_points
                .iter()
                .map(|p| match p.value {
                    Some(Number::AsInt(v)) => v,
                    _ => panic!("integer bytes required"),
                })
                .sum::<i64>(),
            expected as i64
        );
    }
    assert!(sum.data_points.iter().all(|point| {
        point
            .attributes
            .iter()
            .all(|attribute| attribute.key != "patch_id")
    }));
    for (name, bound) in [
        ("uhr.pipeline.admitted_bytes", 1024.0 * 1024.0 * 1024.0),
        ("uhr.pipeline.admitted_chunks", 12.0),
        ("uhr.manifest.sampled_rows", 1024.0),
        ("uhr.manifest.sampled_bytes", 16.0 * 1024.0 * 1024.0),
    ] {
        let metric = metrics.iter().find(|metric| metric.name == name).unwrap();
        let Some(Data::Histogram(histogram)) = &metric.data else {
            panic!("pipeline admission requires SDK histograms")
        };
        assert!(histogram.data_points[0].max.unwrap() > 0.0);
        assert!(histogram.data_points[0].max.unwrap() <= bound);
    }
    let wait = metrics
        .iter()
        .find(|metric| metric.name == "uhr.pipeline.wait_seconds")
        .unwrap();
    let Some(Data::Histogram(histogram)) = &wait.data else {
        panic!("wait durations require a SDK histogram")
    };
    assert_eq!(histogram.data_points.len(), 3);
    for name in [
        "uhr.pipeline.inflight_bytes",
        "uhr.pipeline.outstanding_chunks",
        "uhr.manifest.buffered_rows",
        "uhr.manifest.buffered_bytes",
    ] {
        let metric = metrics.iter().find(|metric| metric.name == name).unwrap();
        let Some(Data::Gauge(gauge)) = &metric.data else {
            panic!("occupancy requires SDK gauges")
        };
        assert_eq!(gauge.data_points[0].value, Some(Number::AsInt(0)));
    }
    let (resumed, requests) = collect_command("extract", path.to_str().unwrap(), "200 OK");
    assert!(resumed.status.success());
    assert!(resumed.stdout.is_empty() && resumed.stderr.is_empty());
    let request = ExportMetricsServiceRequest::decode(
        requests
            .iter()
            .find(|(p, _)| p == "/v1/metrics")
            .unwrap()
            .1
            .as_slice(),
    )
    .unwrap();
    let reused = request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .find(|m| m.name == "uhr.patch.reused")
        .unwrap();
    let Some(Data::Sum(sum)) = &reused.data else {
        panic!("reuse requires SDK counter")
    };
    assert!(sum.is_monotonic);
    assert_eq!(
        sum.data_points
            .iter()
            .map(|p| match p.value {
                Some(Number::AsInt(v)) => v,
                _ => panic!("integer reuse count required"),
            })
            .sum::<i64>(),
        task_count as i64
    );
    assert!(sum.data_points.iter().all(|p| p.attributes.is_empty()));
    // Damage compressed cache pixels while retaining valid metadata and source
    // provenance. This reaches real GDAL RasterIO errors and the failure flush.
    {
        use gdal::Metadata;
        use std::io::{Seek, SeekFrom, Write};
        let cache = root.join(".work/labels/scene.class.tif");
        let dataset = gdal::Dataset::open(&cache).unwrap();
        let offset: u64 = dataset
            .rasterband(1)
            .unwrap()
            .metadata_item("BLOCK_OFFSET_0_0", "TIFF")
            .unwrap()
            .parse()
            .unwrap();
        drop(dataset);
        let mut file = fs::File::options().write(true).open(cache).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&[0xff, 0xff]).unwrap();
    }
    let (failed, requests) = collect_command("extract", path.to_str().unwrap(), "200 OK");
    assert_eq!(failed.status.code(), Some(1));
    let request = ExportMetricsServiceRequest::decode(
        requests
            .iter()
            .find(|(p, _)| p == "/v1/metrics")
            .unwrap()
            .1
            .as_slice(),
    )
    .unwrap();
    let errors = request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .find(|m| m.name == "uhr.gdal.read_errors")
        .unwrap();
    let Some(Data::Sum(sum)) = &errors.data else {
        panic!("read errors must use SDK counter")
    };
    assert!(sum.is_monotonic);
    assert!(
        sum.data_points
            .iter()
            .map(|p| match p.value {
                Some(Number::AsInt(v)) => v,
                _ => panic!("integer error count required"),
            })
            .sum::<i64>()
            >= 3
    );
    assert!(!root.join("output").exists());
    fs::remove_dir_all(root).unwrap();
}

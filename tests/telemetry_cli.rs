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
        .args(["check-config", "--config", config])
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

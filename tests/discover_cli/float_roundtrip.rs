//! Reproduce the real 512²-patch ratio across every persisted pipeline boundary.
use super::{Fixture, Value, fs};
use arrow_array::{ArrayRef, Float64Array, RecordBatch, StringArray, UInt64Array};
use gdal::{Dataset, DatasetOptions, GdalOpenFlags, raster::Buffer};
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use std::{io::Write, sync::Arc};
use uhr_preprocessor::{
    candidate_scan::CandidateRecord,
    split_plan::{ExtractionTask, Split},
};

const HISTOGRAM: [u64; 3] = [19683, 1177, 241284];
const VALID_COUNT: u64 = 242461;
const PIXELS: usize = 512 * 512;

fn success(fixture: &Fixture, command: &str) {
    let result = fixture.run(command);
    assert!(
        result.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stdout.is_empty());
}

fn read_batches(path: &std::path::Path) -> Vec<RecordBatch> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(path).unwrap()).unwrap();
    let schema = builder.schema().clone();
    // Preserve file-level schema metadata when rewriting a column for tamper tests.
    builder
        .build()
        .unwrap()
        .map(|batch| {
            RecordBatch::try_new(schema.clone(), batch.unwrap().columns().to_vec()).unwrap()
        })
        .collect()
}

fn replace_manifest_column(path: &std::path::Path, column: &str, replacement: ArrayRef) {
    // Only this three-row synthetic dataset is modified, never existing run artifacts.
    let batches = read_batches(path);
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    let mut columns = batch.columns().to_vec();
    columns[batch.schema().index_of(column).unwrap()] = replacement;
    let changed = RecordBatch::try_new(batch.schema(), columns).unwrap();
    let mut writer =
        ArrowWriter::try_new(fs::File::create(path).unwrap(), batch.schema(), None).unwrap();
    writer.write(&changed).unwrap();
    writer.close().unwrap();
}

#[test]
fn real_valid_count_roundtrips_from_512_patch_scan_to_plan_manifest_and_strict_validator() {
    let fixture = Fixture::with_size(512);
    let policy = include_str!("../../examples/gfice-three-class.toml")
        .replace("../dataset-three-class", "output")
        .replace("../.work-three-class", ".work");
    fs::write(fixture.0.join("config.toml"), policy).unwrap();
    let ice = [
        [0, 255, 255],
        [0, 0, 255],
        [255, 255, 255],
        [255, 0, 255],
        [255, 255, 0],
        [255, 0, 0],
    ];
    let mut encoder = png::Encoder::new(
        fs::File::create(fixture.0.join("labels/scene.png")).unwrap(),
        512,
        512,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    let mut stream = writer.stream_writer().unwrap();
    for y in 0..512 {
        let row: Vec<u8> = (0..512)
            .flat_map(|x| {
                let pixel = y * 512 + x;
                if pixel < HISTOGRAM[0] as usize {
                    [0, 0, 0]
                } else if pixel < (HISTOGRAM[0] + HISTOGRAM[1]) as usize {
                    [0, 255, 0]
                } else {
                    ice[(pixel - (HISTOGRAM[0] + HISTOGRAM[1]) as usize) % ice.len()]
                }
            })
            .collect();
        stream.write_all(&row).unwrap();
    }
    stream.finish().unwrap();
    writer.finish().unwrap();
    // Configuration requires three positive splits and at least three spatial
    // assignment groups. Separate tiny scenes exercise that unchanged contract.
    for (name, offset) in [("second", 2000.0), ("third", 4000.0)] {
        let path = fixture.0.join("images").join(format!("{name}.tif"));
        fs::copy(fixture.0.join("images/scene.tif"), &path).unwrap();
        let mut image = Dataset::open_ex(
            &path,
            DatasetOptions {
                open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        image
            .set_geo_transform(&[500000.0 + offset, 1.0, 0.0, 1000000.0, 0.0, -1.0])
            .unwrap();
        drop(image);
        fs::copy(
            fixture.0.join("labels/scene.png"),
            fixture.0.join("labels").join(format!("{name}.png")),
        )
        .unwrap();
    }
    let ratio = VALID_COUNT as f64 / PIXELS as f64;
    assert_eq!(ratio.to_bits(), 0.9249153137207031_f64.to_bits());
    success(&fixture, "dry-run");
    assert!(!fixture.0.join("output").exists());
    let candidates = fs::read_to_string(fixture.0.join(".work/candidates.jsonl")).unwrap();
    assert_eq!(candidates.lines().count(), 3);
    for line in candidates.lines() {
        assert!(line.contains("\"valid_ratio\":0.9249153137207031"));
        let record: CandidateRecord = serde_json::from_str(line).unwrap();
        let value: Value = serde_json::from_str(line).unwrap();
        assert_eq!(record.class_histogram, HISTOGRAM);
        assert_eq!(record.valid_pixel_count, VALID_COUNT);
        assert_eq!(record.valid_ratio.to_bits(), ratio.to_bits());
        assert_eq!(
            value["valid_ratio"].as_f64().unwrap().to_bits(),
            ratio.to_bits()
        );
    }
    let plan_path = fixture.0.join(".work/extraction_plan.jsonl");
    let frozen = fs::read(&plan_path).unwrap();
    let plan = String::from_utf8(frozen.clone()).unwrap();
    let tasks: Vec<ExtractionTask> = plan
        .lines()
        .map(|line| {
            assert!(line.contains("\"valid_ratio\":0.9249153137207031"));
            let task: ExtractionTask = serde_json::from_str(line).unwrap();
            assert_eq!(task.class_histogram, HISTOGRAM);
            assert_eq!(task.valid_pixel_count, VALID_COUNT);
            assert_eq!(task.valid_ratio.to_bits(), ratio.to_bits());
            task
        })
        .collect();
    assert_eq!(tasks.len(), 3);
    for split in [Split::Train, Split::Val, Split::Test] {
        assert_eq!(tasks.iter().filter(|task| task.split == split).count(), 1);
    }
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    success(&fixture, "run"); // Same immutable plan, registered output recovery.
    assert_eq!(fs::read(&plan_path).unwrap(), frozen);
    let manifest = fixture.0.join("output/metadata/manifest.parquet");
    let batches = read_batches(&manifest);
    let mut count = 0;
    for batch in &batches {
        let ratios = batch
            .column_by_name("valid_ratio")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let counts = batch
            .column_by_name("valid_pixel_count")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt64Array>()
            .unwrap();
        let histograms = batch
            .column_by_name("class_histogram")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        for row in 0..batch.num_rows() {
            assert_eq!(ratios.value(row).to_bits(), ratio.to_bits());
            assert_eq!(counts.value(row), VALID_COUNT);
            assert_eq!(
                serde_json::from_str::<Vec<u64>>(histograms.value(row)).unwrap(),
                HISTOGRAM
            );
            count += 1;
        }
    }
    assert_eq!(count, 3);
    for task in &tasks {
        let label = Dataset::open(fixture.0.join("output").join(&task.output_label_path)).unwrap();
        let values = label
            .rasterband(1)
            .unwrap()
            .read_as::<u8>((0, 0), (512, 512), (512, 512), None)
            .unwrap();
        let mut actual_histogram = [0_u64; 3];
        for (pixel, id) in values.data().iter().enumerate() {
            let expected = if pixel < HISTOGRAM[0] as usize {
                0
            } else if pixel < (HISTOGRAM[0] + HISTOGRAM[1]) as usize {
                1
            } else {
                2
            };
            assert_eq!(*id, expected);
            actual_histogram[*id as usize] += 1;
        }
        assert_eq!(actual_histogram, HISTOGRAM);
        let actual_valid = actual_histogram[1] + actual_histogram[2];
        assert_eq!(actual_valid, VALID_COUNT);
        assert_eq!(
            (actual_valid as f64 / PIXELS as f64).to_bits(),
            ratio.to_bits()
        );
    }

    // A genuine one-ULP manifest change must still fail exact equality.
    let original_manifest = fs::read(&manifest).unwrap();
    replace_manifest_column(
        &manifest,
        "valid_ratio",
        Arc::new(Float64Array::from(vec![
            f64::from_bits(ratio.to_bits() + 1);
            3
        ])),
    );
    let rejected = fixture.run("validate-base");
    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("manifest patch geometry or class count mismatch")
    );
    fs::write(&manifest, &original_manifest).unwrap();
    replace_manifest_column(
        &manifest,
        "class_histogram",
        Arc::new(StringArray::from(vec!["[19684,1177,241283]"; 3])),
    );
    let rejected = fixture.run("validate-base");
    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("manifest patch geometry or class count mismatch")
    );
    fs::write(&manifest, original_manifest).unwrap();
    let label_path = fixture.0.join("output").join(&tasks[0].output_label_path);
    let original_label = fs::read(&label_path).unwrap();
    let label = Dataset::open_ex(
        &label_path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    label
        .rasterband(1)
        .unwrap()
        .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![2_u8]))
        .unwrap();
    drop(label);
    let rejected = fixture.run("validate-base");
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("label pixel or dtype mismatch"));
    fs::write(label_path, original_label).unwrap();
    success(&fixture, "validate-base");
}

//! Fixed-size Arrow batches written to the final Parquet manifest.

use std::{fs, path::Path, sync::Arc};

use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, RecordBatch, StringArray, UInt32Array, UInt64Array,
};
use parquet::{
    arrow::ArrowWriter,
    file::properties::{EnabledStatistics, WriterProperties},
};

use crate::{discovery::SceneMetadata, gsd::Gsd, split_plan::ExtractionTask};

pub struct ManifestWriter {
    writer: Option<ArrowWriter<fs::File>>,
    rows: Vec<ManifestRow>,
    row_limit: usize,
    memory_limit: usize,
    row_memory: usize,
    previous_key: Option<(String, u32, u32)>,
}

pub struct ManifestRow {
    pub patch_id: String,
    pub scene_id: String,
    pub scene_group_id: String,
    pub spatial_unit_id: String,
    pub split: String,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    pub world_min_x: f64,
    pub world_min_y: f64,
    pub world_max_x: f64,
    pub world_max_y: f64,
    pub crs: String,
    pub gsd_x_m: f64,
    pub gsd_y_m: f64,
    pub valid_pixel_count: u64,
    pub valid_ratio: f64,
    pub class_histogram: String,
    pub image_nodata_ratio: f64,
    pub image_path: Option<String>,
    pub label_path: Option<String>,
    pub source_image_path: String,
    pub source_label_path: String,
    pub synthetic: bool,
    pub parent_patch_id: Option<String>,
    pub parent_patch_ids: Option<String>,
    pub augmentation_type: Option<String>,
    pub augmentation_params: Option<String>,
    pub augmentation_source_footprint: Option<String>,
    pub config_hash: String,
    pub source_fingerprint: String,
    pub status: String,
    pub rejection_reason: Option<String>,
}

impl ManifestRow {
    fn memory_size(&self) -> usize {
        let strings = [
            &self.patch_id,
            &self.scene_id,
            &self.scene_group_id,
            &self.spatial_unit_id,
            &self.split,
            &self.crs,
            &self.class_histogram,
            &self.source_image_path,
            &self.source_label_path,
            &self.config_hash,
            &self.source_fingerprint,
            &self.status,
        ];
        let optional = [
            &self.image_path,
            &self.label_path,
            &self.parent_patch_id,
            &self.parent_patch_ids,
            &self.augmentation_type,
            &self.augmentation_params,
            &self.augmentation_source_footprint,
            &self.rejection_reason,
        ];
        std::mem::size_of::<Self>()
            + strings.iter().map(|s| s.capacity()).sum::<usize>()
            + optional
                .iter()
                .filter_map(|s| s.as_ref())
                .map(|s| s.capacity())
                .sum::<usize>()
    }

    pub(crate) fn from_task(
        task: &ExtractionTask,
        scene: &SceneMetadata,
        config_hash: &str,
        ratio: f64,
        gsd: Gsd,
    ) -> Self {
        let bbox = &task.world_bbox;
        Self {
            patch_id: task.patch_id.clone(),
            scene_id: task.scene_id.clone(),
            scene_group_id: task.scene_group_id.clone(),
            spatial_unit_id: task.spatial_unit_id.clone(),
            split: serde_json::to_value(task.split)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned(),
            pixel_x: task.pixel_x,
            pixel_y: task.pixel_y,
            width: task.width,
            height: task.height,
            world_min_x: bbox.min_x,
            world_min_y: bbox.min_y,
            world_max_x: bbox.max_x,
            world_max_y: bbox.max_y,
            crs: scene.crs_wkt.clone(),
            gsd_x_m: gsd.x_m,
            gsd_y_m: gsd.y_m,
            valid_pixel_count: task.valid_pixel_count,
            valid_ratio: task.valid_ratio,
            class_histogram: serde_json::to_string(&task.class_histogram).unwrap(),
            image_nodata_ratio: ratio,
            image_path: None,
            label_path: None,
            source_image_path: scene.image.path.display().to_string(),
            source_label_path: scene.label.path.display().to_string(),
            synthetic: false,
            parent_patch_id: None,
            parent_patch_ids: None,
            augmentation_type: None,
            augmentation_params: None,
            augmentation_source_footprint: None,
            config_hash: config_hash.to_owned(),
            source_fingerprint: scene.source_fingerprint.clone(),
            status: "COMPLETED".into(),
            rejection_reason: None,
        }
    }
}

impl ManifestWriter {
    pub fn create(path: &Path, memory_limit: usize, row_limit: usize) -> Result<Self, String> {
        if memory_limit == 0 || row_limit == 0 {
            return Err("Manifest limits must be positive".into());
        }
        let file = fs::File::create(path)
            .map_err(|e| format!("create manifest {}: {e}", path.display()))?;
        let schema = schema()?;
        let properties = WriterProperties::builder()
            .set_max_row_group_row_count(Some(row_limit))
            .set_write_batch_size(row_limit)
            .set_dictionary_enabled(false)
            .set_statistics_enabled(EnabledStatistics::None)
            .build();
        let writer = ArrowWriter::try_new(file, schema, Some(properties))
            .map_err(|e| format!("create Parquet writer: {e}"))?;
        Ok(Self {
            writer: Some(writer),
            rows: Vec::with_capacity(row_limit),
            row_limit,
            memory_limit,
            row_memory: 0,
            previous_key: None,
        })
    }

    pub fn push(&mut self, row: ManifestRow) -> Result<(), String> {
        let key = (row.scene_id.clone(), row.pixel_y, row.pixel_x);
        if self
            .previous_key
            .as_ref()
            .is_some_and(|previous| previous >= &key)
        {
            tracing::error!(
                error_code = "MANIFEST_ORDER_INVALID",
                scene_id = row.scene_id,
                pixel_y = row.pixel_y,
                pixel_x = row.pixel_x,
                "Manifest rows must be strictly ordered"
            );
            return Err("Manifest rows are not strictly ordered by scene/y/x".into());
        }
        let row_memory = self
            .row_memory
            .checked_add(row.memory_size())
            .ok_or("Manifest row size overflow")?;
        if row_memory > self.memory_limit / 8 {
            return Err(
                "Manifest rows exceed reserved memory; increase performance.manifest_buffer_mb"
                    .into(),
            );
        }
        self.row_memory = row_memory;
        self.previous_key = Some(key);
        self.rows.push(row);
        crate::logging::manifest_sample(self.rows.len(), self.row_memory, 0, 0);
        if self.rows.len() >= self.row_limit {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let batch = sample_batch(&self.rows).map_err(|e| format!("manifest batch: {e}"))?;
        if self
            .row_memory
            .checked_add(batch.get_array_memory_size())
            .is_none_or(|bytes| bytes > self.memory_limit / 2)
        {
            return Err("Arrow conversion exceeds Manifest buffer reservation".into());
        }
        let writer = self.writer.as_mut().ok_or("manifest already closed")?;
        writer
            .write(&batch)
            .map_err(|e| format!("write manifest batch: {e}"))?;
        crate::logging::manifest_sample(
            self.rows.len(),
            self.row_memory,
            batch.get_array_memory_size(),
            writer.memory_size(),
        );
        if writer.memory_size() > self.memory_limit / 2 {
            return Err("Parquet encoder exceeds Manifest buffer reservation".into());
        }
        writer
            .flush()
            .map_err(|e| format!("flush Parquet row group: {e}"))?;
        tracing::debug!(rows = self.rows.len(), "Manifest batch flushed");
        drop(batch);
        self.rows.clear();
        self.row_memory = 0;
        crate::logging::manifest_sample(0, 0, 0, 0);
        Ok(())
    }

    pub fn finish(mut self) -> Result<(), String> {
        self.flush()?;
        self.writer
            .take()
            .ok_or("manifest already closed")?
            .close()
            .map_err(|e| format!("close manifest: {e}"))?;
        Ok(())
    }
}

impl Drop for ManifestWriter {
    fn drop(&mut self) {
        // Also clear the last SDK observation on a failed extraction.
        crate::logging::manifest_sample(0, 0, 0, 0);
    }
}

pub fn schema() -> Result<arrow_schema::SchemaRef, String> {
    sample_batch(&[])
        .map(|batch| batch.schema())
        .map_err(|e| format!("manifest schema: {e}"))
}

fn sample_batch(rows: &[ManifestRow]) -> Result<RecordBatch, arrow_schema::ArrowError> {
    macro_rules! col_str {
        ($name:ident) => {
            (
                stringify!($name),
                Arc::new(StringArray::from(
                    rows.iter().map(|r| r.$name.as_str()).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! col_opt_str {
        ($name:ident) => {
            (
                stringify!($name),
                Arc::new(StringArray::from(
                    rows.iter().map(|r| r.$name.as_deref()).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! col_u32 {
        ($name:ident) => {
            (
                stringify!($name),
                Arc::new(UInt32Array::from(
                    rows.iter().map(|r| r.$name).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! col_u64 {
        ($name:ident) => {
            (
                stringify!($name),
                Arc::new(UInt64Array::from(
                    rows.iter().map(|r| r.$name).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! col_f64 {
        ($name:ident) => {
            (
                stringify!($name),
                Arc::new(Float64Array::from(
                    rows.iter().map(|r| r.$name).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    let inferred = RecordBatch::try_from_iter(vec![
        col_str!(patch_id),
        col_str!(scene_id),
        col_str!(scene_group_id),
        col_str!(spatial_unit_id),
        col_str!(split),
        col_u32!(pixel_x),
        col_u32!(pixel_y),
        col_u32!(width),
        col_u32!(height),
        col_f64!(world_min_x),
        col_f64!(world_min_y),
        col_f64!(world_max_x),
        col_f64!(world_max_y),
        col_str!(crs),
        col_f64!(gsd_x_m),
        col_f64!(gsd_y_m),
        col_u64!(valid_pixel_count),
        col_f64!(valid_ratio),
        col_str!(class_histogram),
        col_f64!(image_nodata_ratio),
        col_opt_str!(image_path),
        col_opt_str!(label_path),
        col_str!(source_image_path),
        col_str!(source_label_path),
        (
            "synthetic",
            Arc::new(BooleanArray::from(
                rows.iter().map(|r| r.synthetic).collect::<Vec<_>>(),
            )) as ArrayRef,
        ),
        col_opt_str!(parent_patch_id),
        col_opt_str!(parent_patch_ids),
        col_opt_str!(augmentation_type),
        col_opt_str!(augmentation_params),
        col_opt_str!(augmentation_source_footprint),
        col_str!(config_hash),
        col_str!(source_fingerprint),
        col_str!(status),
        col_opt_str!(rejection_reason),
    ])?;
    let nullable = [
        "image_path",
        "label_path",
        "parent_patch_id",
        "parent_patch_ids",
        "augmentation_type",
        "augmentation_params",
        "augmentation_source_footprint",
        "rejection_reason",
    ];
    let fields = inferred
        .schema()
        .fields()
        .iter()
        .map(|field| {
            arrow_schema::Field::new(
                field.name(),
                field.data_type().clone(),
                nullable.contains(&field.name().as_str()),
            )
        })
        .collect::<Vec<_>>();
    RecordBatch::try_new(
        Arc::new(arrow_schema::Schema::new_with_metadata(
            fields,
            [
                ("uhr.manifest.schema_version", "2"),
                ("uhr.gsd.method", "ellipsoidal_geodesic_at_patch_center"),
                ("uhr.gsd.algorithm_version", "1"),
                ("uhr.gsd.unit", "m/pixel"),
                ("uhr.gsd.reference", "source_crs_ellipsoid"),
                ("uhr.gsd.axes", "x=column,y=row"),
                (
                    "uhr.gsd.center",
                    "pixel_x + width/2, pixel_y + height/2; outer-corner pixel coordinates",
                ),
                ("uhr.gsd.endpoints", "center +/- 0.5 pixel along each axis"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        )),
        inferred.columns().to_vec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use sha2::{Digest, Sha256};
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    const MEMORY: usize = 8 * 1024 * 1024;

    struct FileFixture(PathBuf);
    impl FileFixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "uhr-manifest-{}-{}.parquet",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )))
        }
    }
    impl Drop for FileFixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn row(index: u32) -> ManifestRow {
        ManifestRow {
            patch_id: format!("patch-{index:08}"),
            scene_id: "scene".into(),
            scene_group_id: "group".into(),
            spatial_unit_id: "unit".into(),
            split: "train".into(),
            pixel_x: index % 128 * 8,
            pixel_y: index / 128 * 8,
            width: 8,
            height: 8,
            world_min_x: index as f64,
            world_min_y: 0.0,
            world_max_x: index as f64 + 8.0,
            world_max_y: 8.0,
            crs: "fixture-crs".into(),
            gsd_x_m: 0.675,
            gsd_y_m: 0.888,
            valid_pixel_count: 64,
            valid_ratio: 1.0,
            class_histogram: "[64]".into(),
            image_nodata_ratio: 0.0,
            image_path: Some(format!("train/images/{index}.tif")),
            label_path: Some(format!("train/labels/{index}.tif")),
            source_image_path: "image.tif".into(),
            source_label_path: "label.png".into(),
            synthetic: false,
            parent_patch_id: None,
            parent_patch_ids: None,
            augmentation_type: None,
            augmentation_params: None,
            augmentation_source_footprint: None,
            config_hash: "config".into(),
            source_fingerprint: "source".into(),
            status: "COMPLETED".into(),
            rejection_reason: None,
        }
    }

    #[test]
    fn strict_order_rejects_duplicates_and_reverse_keys_across_flushes() {
        let file = FileFixture::new();
        let mut writer = ManifestWriter::create(&file.0, MEMORY, 1).unwrap();
        writer.push(row(128)).unwrap();
        assert!(writer.rows.is_empty(), "test must cross a flush boundary");
        assert!(
            writer
                .push(row(128))
                .unwrap_err()
                .contains("strictly ordered")
        );
        assert!(
            writer
                .push(row(127))
                .unwrap_err()
                .contains("strictly ordered")
        );
        let mut previous_scene = row(129);
        previous_scene.scene_id = "earlier-scene".into();
        assert!(writer.push(previous_scene).is_err());
        writer.push(row(129)).unwrap();
        writer.finish().unwrap();
        let reader =
            ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&file.0).unwrap()).unwrap();
        assert_eq!(reader.metadata().file_metadata().num_rows(), 2);
    }

    #[test]
    fn oversized_row_is_rejected_without_retaining_it() {
        let file = FileFixture::new();
        let mut writer = ManifestWriter::create(&file.0, MEMORY, 17).unwrap();
        let mut oversized = row(0);
        oversized.crs = "x".repeat(MEMORY);
        assert!(
            writer
                .push(oversized)
                .unwrap_err()
                .contains("reserved memory")
        );
        assert_eq!(writer.row_memory, 0);
        assert!(writer.rows.is_empty());
        writer.push(row(0)).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn streamed_parquet_rows_are_stable_across_many_bounded_row_groups() {
        let total = 8193;
        let mut reference = None;
        for row_limit in [17, 128, 1024] {
            let file = FileFixture::new();
            let mut writer = ManifestWriter::create(&file.0, MEMORY, row_limit).unwrap();
            for index in 0..total {
                writer.push(row(index)).unwrap();
                assert!(writer.rows.len() < row_limit);
                assert!(writer.row_memory <= MEMORY / 8);
            }
            writer.finish().unwrap();
            let builder =
                ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&file.0).unwrap()).unwrap();
            assert_eq!(builder.metadata().file_metadata().num_rows(), total as i64);
            assert_eq!(builder.schema().as_ref(), schema().unwrap().as_ref());
            assert_eq!(
                builder.schema().metadata()["uhr.manifest.schema_version"],
                "2"
            );
            for name in ["gsd_x_m", "gsd_y_m"] {
                let schema = builder.schema();
                let field = schema.field_with_name(name).unwrap();
                assert_eq!(field.data_type(), &arrow_schema::DataType::Float64);
                assert!(!field.is_nullable());
            }
            assert_eq!(
                builder.metadata().num_row_groups(),
                (total as usize).div_ceil(row_limit)
            );
            let mut seen = 0;
            let mut digest = Sha256::new();
            for batch in builder.with_batch_size(31).build().unwrap() {
                let batch = batch.unwrap();
                for (name, expected) in [("gsd_x_m", 0.675), ("gsd_y_m", 0.888)] {
                    let values = batch
                        .column_by_name(name)
                        .unwrap()
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .unwrap();
                    assert!(values.values().iter().all(|v| *v == expected));
                }
                let ids = batch
                    .column_by_name("patch_id")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                let x = batch
                    .column_by_name("pixel_x")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .unwrap();
                let y = batch
                    .column_by_name("pixel_y")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .unwrap();
                for i in 0..batch.num_rows() {
                    assert_eq!(ids.value(i), format!("patch-{seen:08}"));
                    assert_eq!((x.value(i), y.value(i)), (seen % 128 * 8, seen / 128 * 8));
                    seen += 1;
                }
                // All columns, including nullable fields, must retain their values.
                for i in 0..batch.num_rows() {
                    for column in batch.columns() {
                        digest.update(format!("{:?}", column.slice(i, 1)));
                    }
                }
            }
            assert_eq!(seen, total);
            let digest = digest.finalize();
            if let Some(reference) = reference {
                assert_eq!(digest, reference);
            } else {
                reference = Some(digest);
            }
        }
    }
}

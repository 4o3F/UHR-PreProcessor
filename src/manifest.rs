//! Fixed-size Arrow batches written to the final Parquet manifest.

use std::{fs, path::Path, sync::Arc};

use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, RecordBatch, StringArray, UInt32Array, UInt64Array,
};
use parquet::{
    arrow::ArrowWriter,
    file::properties::{EnabledStatistics, WriterProperties},
};

use crate::{discovery::SceneMetadata, split_plan::ExtractionTask};

pub struct ManifestWriter {
    writer: Option<ArrowWriter<fs::File>>,
    rows: Vec<ManifestRow>,
    row_limit: usize,
    memory_limit: usize,
    row_memory: usize,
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

    pub fn from_task(
        task: &ExtractionTask,
        scene: &SceneMetadata,
        config_hash: &str,
        ratio: f64,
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
        })
    }

    pub fn push(&mut self, row: ManifestRow) -> Result<(), String> {
        self.row_memory = self
            .row_memory
            .checked_add(row.memory_size())
            .ok_or("Manifest row size overflow")?;
        if self.row_memory > self.memory_limit / 8 {
            return Err(
                "Manifest rows exceed reserved memory; increase performance.manifest_buffer_mb"
                    .into(),
            );
        }
        self.rows.push(row);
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
        if writer.memory_size() > self.memory_limit / 2 {
            return Err("Parquet encoder exceeds Manifest buffer reservation".into());
        }
        writer
            .flush()
            .map_err(|e| format!("flush Parquet row group: {e}"))?;
        self.rows.clear();
        self.row_memory = 0;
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
        Arc::new(arrow_schema::Schema::new(fields)),
        inferred.columns().to_vec(),
    )
}

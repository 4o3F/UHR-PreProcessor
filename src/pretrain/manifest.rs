//! Bounded image-only Parquet batches with an explicit pretraining schema.
use super::{
    Task,
    config::{Config, Scene},
};
use crate::{geometry::Footprint, gsd::Gsd};
use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, RecordBatch, StringArray, UInt32Array, new_null_array,
};
use parquet::{
    arrow::ArrowWriter,
    file::properties::{EnabledStatistics, WriterProperties},
};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

pub(super) const BATCH_ROWS: usize = 128;

pub(super) struct Row {
    pub patch_id: String,
    pub scene_id: String,
    pub source_image_path: String,
    pub source_fingerprint: String,
    pub config_hash: String,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    pub band_count: u32,
    pub dtype: String,
    pub band_metadata_json: String,
    pub crs: String,
    pub world_min_x: f64,
    pub world_min_y: f64,
    pub world_max_x: f64,
    pub world_max_y: f64,
    pub gsd_x_m: f64,
    pub gsd_y_m: f64,
    pub image_nodata_ratio: f64,
    pub image_path: Option<String>,
    pub status: String,
    pub rejection_reason: Option<String>,
}
impl Row {
    pub fn new(
        config: &Config,
        scene: &Scene,
        task: &Task,
        ratio: f64,
        gsd: Gsd,
    ) -> Result<Self, String> {
        let accepted = ratio <= config.max_nodata_ratio;
        let bbox = Footprint::from_window(
            scene.geotransform,
            task.window.pixel_x,
            task.window.pixel_y,
            task.window.width,
            task.window.height,
        )?
        .bbox;
        Ok(Self {
            patch_id: task.patch_id.clone(),
            scene_id: scene.id.clone(),
            source_image_path: scene.path.display().to_string(),
            source_fingerprint: scene.fingerprint.clone(),
            config_hash: config.hash.clone(),
            pixel_x: task.window.pixel_x,
            pixel_y: task.window.pixel_y,
            width: task.window.width,
            height: task.window.height,
            band_count: scene.band_count as u32,
            dtype: scene.dtype.clone(),
            band_metadata_json: scene.band_metadata_json.clone(),
            crs: scene.crs.clone(),
            world_min_x: bbox.min_x,
            world_min_y: bbox.min_y,
            world_max_x: bbox.max_x,
            world_max_y: bbox.max_y,
            gsd_x_m: gsd.x_m,
            gsd_y_m: gsd.y_m,
            image_nodata_ratio: ratio,
            image_path: accepted.then(|| task.image_path.clone()),
            status: if accepted { "COMPLETED" } else { "REJECTED" }.into(),
            rejection_reason: (!accepted).then(|| "REJECTED_IMAGE_NODATA".into()),
        })
    }
}

pub(super) fn batch(rows: &[Row]) -> Result<RecordBatch, String> {
    macro_rules! strings {
        ($field:ident) => {
            (
                stringify!($field),
                Arc::new(StringArray::from(
                    rows.iter().map(|r| r.$field.as_str()).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! optional {
        ($field:ident) => {
            (
                stringify!($field),
                Arc::new(StringArray::from(
                    rows.iter().map(|r| r.$field.as_deref()).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! uint {
        ($field:ident) => {
            (
                stringify!($field),
                Arc::new(UInt32Array::from(
                    rows.iter().map(|r| r.$field).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    macro_rules! float {
        ($field:ident) => {
            (
                stringify!($field),
                Arc::new(Float64Array::from(
                    rows.iter().map(|r| r.$field).collect::<Vec<_>>(),
                )) as ArrayRef,
            )
        };
    }
    let inferred = RecordBatch::try_from_iter(vec![
        strings!(patch_id),
        strings!(scene_id),
        strings!(source_image_path),
        strings!(source_fingerprint),
        strings!(config_hash),
        (
            "split",
            Arc::new(StringArray::from(vec!["pretrain"; rows.len()])) as ArrayRef,
        ),
        uint!(pixel_x),
        uint!(pixel_y),
        uint!(width),
        uint!(height),
        uint!(band_count),
        strings!(dtype),
        strings!(band_metadata_json),
        strings!(crs),
        float!(world_min_x),
        float!(world_min_y),
        float!(world_max_x),
        float!(world_max_y),
        (
            "synthetic",
            Arc::new(BooleanArray::from(vec![false; rows.len()])) as ArrayRef,
        ),
        float!(gsd_x_m),
        float!(gsd_y_m),
        float!(image_nodata_ratio),
        optional!(image_path),
        (
            "label_path",
            Arc::new(StringArray::from(vec![None::<&str>; rows.len()])) as ArrayRef,
        ),
        strings!(status),
        optional!(rejection_reason),
    ])
    .map_err(|e| e.to_string())?;
    let supervised = crate::manifest::schema()?;
    let absent = [
        "scene_group_id",
        "spatial_unit_id",
        "valid_pixel_count",
        "valid_ratio",
        "class_histogram",
        "source_label_path",
        "parent_patch_id",
        "parent_patch_ids",
        "augmentation_type",
        "augmentation_params",
        "augmentation_source_footprint",
    ];
    let mut available: BTreeMap<_, _> = inferred
        .schema()
        .fields()
        .iter()
        .zip(inferred.columns())
        .map(|(field, column)| (field.name().clone(), column.clone()))
        .collect();
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    for field in supervised.fields() {
        let unavailable = absent.contains(&field.name().as_str());
        let column = if unavailable {
            new_null_array(field.data_type(), rows.len())
        } else {
            available
                .remove(field.name())
                .ok_or_else(|| format!("missing common pretraining field: {}", field.name()))?
        };
        if column.data_type() != field.data_type() {
            return Err("pretraining common field type mismatch".into());
        }
        fields.push(
            field
                .as_ref()
                .clone()
                .with_nullable(field.is_nullable() || unavailable),
        );
        columns.push(column);
    }
    for name in ["band_count", "dtype", "band_metadata_json"] {
        let column = available
            .remove(name)
            .ok_or("missing pretraining band metadata")?;
        fields.push(arrow_schema::Field::new(
            name,
            column.data_type().clone(),
            false,
        ));
        columns.push(column);
    }
    if !available.is_empty() {
        return Err("unexpected pretraining manifest columns".into());
    }
    let mut metadata = supervised.metadata().clone();
    metadata.insert("uhr.manifest.schema_version", "pretrain-2");
    metadata.insert("uhr.dataset.kind", "unlabelled_pretraining");
    metadata.insert("uhr.pretrain.evaluation_overlap_policy", "retain_all");
    RecordBatch::try_new(
        Arc::new(arrow_schema::Schema::new_with_metadata(fields, metadata)),
        columns,
    )
    .map_err(|e| e.to_string())
}

pub(super) struct Writer {
    writer: ArrowWriter<fs::File>,
    rows: Vec<Row>,
}
impl Writer {
    pub fn new(path: &Path) -> Result<Self, String> {
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(BATCH_ROWS))
            .set_dictionary_enabled(false)
            .set_statistics_enabled(EnabledStatistics::None)
            .build();
        let writer = ArrowWriter::try_new(
            fs::File::create(path).map_err(|e| e.to_string())?,
            batch(&[])?.schema(),
            Some(props),
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            writer,
            rows: Vec::with_capacity(BATCH_ROWS),
        })
    }
    pub fn push(&mut self, row: Row) -> Result<(), String> {
        self.rows.push(row);
        if self.rows.len() == BATCH_ROWS {
            self.flush()?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), String> {
        if !self.rows.is_empty() {
            self.writer
                .write(&batch(&self.rows)?)
                .map_err(|e| e.to_string())?;
            self.writer.flush().map_err(|e| e.to_string())?;
            self.rows.clear();
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<(), String> {
        self.flush()?;
        self.writer.close().map_err(|e| e.to_string())?;
        Ok(())
    }
}

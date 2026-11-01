//! Pixel-weighted training statistics in the stored, unscaled image value domain.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{config::LoadedConfig, discovery::SceneMetadata};

pub(crate) const ALGORITHM_VERSION: &str = "welford-chan-patch-order-v1";
pub(crate) const PIXEL_POLICY: &str = "exclude_any_band_nodata_mask_or_nonfinite";
pub(crate) const PRECISION: &str =
    "f64; Int64/UInt64 outside +/-2^53 may lose integer precision; not exact integer extrema";

pub(crate) trait Sample: Copy {
    fn as_f64(self) -> f64;
}
macro_rules! samples {
    ($($t:ty),*) => { $(impl Sample for $t {
        fn as_f64(self) -> f64 { self as f64 }
    })* };
}
samples!(u8, i8, u16, i16, u32, i32, u64, i64, f32, f64);

#[derive(Clone, Debug, Default)]
struct Moments {
    count: u64,
    mean: f64,
    m2: f64,
    min: f64,
    max: f64,
}

impl Moments {
    fn push(&mut self, value: f64) -> Result<(), String> {
        if !value.is_finite() {
            return Err("non-finite value escaped training statistics mask".into());
        }
        if self.count == 0 {
            self.min = value;
            self.max = value;
        }
        self.count = add(self.count, 1)?;
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (value - self.mean);
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.check()
    }

    fn merge(&mut self, other: &Self) -> Result<(), String> {
        if other.count == 0 {
            return Ok(());
        }
        if self.count == 0 {
            *self = other.clone();
            return Ok(());
        }
        let count = add(self.count, other.count)?;
        let delta = other.mean - self.mean;
        let fraction = other.count as f64 / count as f64;
        self.mean += delta * fraction;
        self.m2 += other.m2 + delta * delta * (self.count as f64 * fraction);
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.count = count;
        self.check()
    }

    fn check(&self) -> Result<(), String> {
        if !self.mean.is_finite() || !self.m2.is_finite() || self.m2 < 0.0 {
            return Err("training statistics arithmetic overflow or invalid variance".into());
        }
        Ok(())
    }

    fn report(&self, index: usize) -> Value {
        if self.count == 0 {
            return json!({"index":index,"count":0,"mean":null,"std":null,"min":null,
                "max":null,"constant":null,"normalization_available":false});
        }
        let std = (self.m2 / self.count as f64).sqrt();
        json!({"index":index,"count":self.count,"mean":self.mean,"std":std,
            "min":self.min,"max":self.max,"constant":self.min == self.max,
            "normalization_available":std > 0.0})
    }
}

fn add(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b)
        .ok_or_else(|| "training statistics count overflow".into())
}

/// Lives only while a single patch is verified; its mask never enters a queue.
pub(crate) struct PatchAccumulator {
    invalid: Vec<bool>,
    pub statistics: PatchStatistics,
}

#[derive(Clone)]
pub(crate) struct PatchStatistics {
    bands: Vec<Moments>,
    class_histogram: Vec<u64>,
    valid_pixels: u64,
    excluded_pixels: u64,
    patch_count: u64,
}

impl PatchAccumulator {
    pub fn new(invalid: Vec<bool>, bands: usize, classes: usize) -> Self {
        let excluded_pixels = invalid.iter().filter(|v| **v).count() as u64;
        Self {
            statistics: PatchStatistics {
                bands: vec![Moments::default(); bands],
                class_histogram: vec![0; classes],
                valid_pixels: invalid.len() as u64 - excluded_pixels,
                excluded_pixels,
                patch_count: 1,
            },
            invalid,
        }
    }

    pub fn reset(&mut self) {
        self.statistics.bands.fill(Moments::default());
        self.statistics.class_histogram.fill(0);
    }

    pub fn observe<T: Sample>(
        &mut self,
        index: usize,
        values: &[T],
        label: bool,
    ) -> Result<(), String> {
        if values.len() != self.invalid.len() {
            return Err("training statistics window size mismatch".into());
        }
        if label {
            for (value, invalid) in values.iter().zip(&self.invalid) {
                if !invalid {
                    let id = value.as_f64();
                    if id < 0.0 || id.fract() != 0.0 {
                        return Err("invalid training label class".into());
                    }
                    let count = self
                        .statistics
                        .class_histogram
                        .get_mut(id as usize)
                        .ok_or("unknown training label class")?;
                    *count = add(*count, 1)?;
                }
            }
        } else {
            let moment = self
                .statistics
                .bands
                .get_mut(index - 1)
                .ok_or("training statistics band index mismatch")?;
            for (value, invalid) in values.iter().zip(&self.invalid) {
                if !invalid {
                    moment.push(value.as_f64())?;
                }
            }
        }
        Ok(())
    }
}

impl PatchStatistics {
    pub(crate) fn validate_image_population(&self) -> Result<(), String> {
        if !self.class_histogram.is_empty()
            || self
                .bands
                .iter()
                .any(|band| band.count != self.valid_pixels)
        {
            return Err("incomplete image-only training patch statistics".into());
        }
        Ok(())
    }

    pub(crate) fn image_report(&self) -> Value {
        let mut report = self.report();
        report["class_histogram"] = Value::Null;
        report["class_ratio"] = Value::Null;
        report
    }

    pub(crate) fn empty(bands: usize, classes: usize) -> Self {
        Self {
            bands: vec![Moments::default(); bands],
            class_histogram: vec![0; classes],
            valid_pixels: 0,
            excluded_pixels: 0,
            patch_count: 0,
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) -> Result<(), String> {
        if self.bands.len() != other.bands.len()
            || self.class_histogram.len() != other.class_histogram.len()
        {
            return Err("incompatible training statistics layouts".into());
        }
        for (a, b) in self.bands.iter_mut().zip(&other.bands) {
            a.merge(b)?;
        }
        for (a, b) in self.class_histogram.iter_mut().zip(&other.class_histogram) {
            *a = add(*a, *b)?;
        }
        self.valid_pixels = add(self.valid_pixels, other.valid_pixels)?;
        self.excluded_pixels = add(self.excluded_pixels, other.excluded_pixels)?;
        self.patch_count = add(self.patch_count, other.patch_count)?;
        Ok(())
    }

    pub(crate) fn report(&self) -> Value {
        json!({"patch_count":self.patch_count,"valid_pixel_count":self.valid_pixels,
            "excluded_pixel_count":self.excluded_pixels,"class_histogram":self.class_histogram,
            "class_ratio":self.class_histogram.iter().map(|n| {
                if self.valid_pixels == 0 { None } else { Some(*n as f64 / self.valid_pixels as f64) }
            }).collect::<Vec<_>>(),
            "bands":self.bands.iter().enumerate().map(|(i,m)|m.report(i+1)).collect::<Vec<_>>()})
    }
}

pub(crate) struct TrainingStatistics {
    scenes: BTreeMap<String, PatchStatistics>,
    global: Option<PatchStatistics>,
    classes: usize,
}

impl TrainingStatistics {
    pub fn new(config: &LoadedConfig) -> Self {
        Self {
            scenes: BTreeMap::new(),
            classes: config.classes.len(),
            global: config
                .training_band_names
                .as_ref()
                .map(|names| PatchStatistics::empty(names.len(), config.classes.len())),
        }
    }

    pub fn merge(&mut self, scene: &SceneMetadata, patch: &PatchStatistics) -> Result<(), String> {
        let class_pixels = patch
            .class_histogram
            .iter()
            .try_fold(0, |sum, n| add(sum, *n))?;
        if class_pixels != patch.valid_pixels
            || patch
                .bands
                .iter()
                .any(|band| band.count != patch.valid_pixels)
        {
            return Err("incomplete training patch statistics".into());
        }
        self.scenes
            .entry(scene.scene_id.clone())
            .or_insert_with(|| PatchStatistics::empty(scene.bands.len(), self.classes))
            .merge(patch)?;
        if let Some(global) = &mut self.global {
            global.merge(patch)?;
        }
        Ok(())
    }

    pub fn report(
        &self,
        config: &LoadedConfig,
        plan_sha256: &str,
        scenes: &[SceneMetadata],
    ) -> Value {
        let per_scene: BTreeMap<_, _> = scenes
            .iter()
            .filter_map(|scene| {
                self.scenes.get(&scene.scene_id).map(|stats| {
                    let mut report = stats.report();
                    report["source_fingerprint"] = json!(scene.source_fingerprint);
                    report["band_dtypes"] =
                        json!(scene.bands.iter().map(|b| &b.dtype).collect::<Vec<_>>());
                    (scene.scene_id.clone(), report)
                })
            })
            .collect();
        json!({"schema_version":1,"algorithm_version":ALGORITHM_VERSION,
            "config_hash":config.config_hash,"plan_sha256":plan_sha256,
            "scope":"completed_train_base_patches","value_domain":"stored_raw_values",
            "scale_offset_applied":false,"std_ddof":0,"band_index_base":1,
            "pixel_policy":PIXEL_POLICY,
            "class_policy":"all_classes_on_common_valid_image_pixels",
            "precision":PRECISION,
            "band_names":config.training_band_names,"global_train":self.global.as_ref().map(PatchStatistics::report),
            "global_unavailable_reason":if self.global.is_none() { Some("shared band layout not declared") } else { None },
            "per_scene":per_scene})
    }
}

/// Recalculation uses the same fixed patch/pixel order, so every serialized field
/// must match. This does not weaken any existing pixel or label-ratio checks.
pub(crate) fn validate_report(actual: &Value, expected: &Value) -> Result<(), String> {
    if actual != expected {
        return Err("training_stats.json differs from delivered training pixels or policy".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moments_are_pixel_weighted_and_merge_stably() {
        let mut a = Moments::default();
        a.push(1.).unwrap();
        let mut b = Moments::default();
        for value in [2., 3., 4.] {
            b.push(value).unwrap();
        }
        a.merge(&b).unwrap();
        assert_eq!(a.count, 4);
        assert_eq!(a.mean, 2.5);
        assert_eq!(a.m2 / a.count as f64, 1.25);
        assert_eq!((a.min, a.max), (1., 4.));
        assert!(a.push(f64::INFINITY).is_err());
        let mut offset = Moments::default();
        for value in [1., 2., 3., 4.] {
            offset.push(1e12 + value).unwrap();
        }
        assert_eq!(offset.mean, 1e12 + 2.5);
        assert_eq!(offset.m2, 5.);
    }

    #[test]
    fn masks_apply_to_every_band_and_class_including_background() {
        let mut patch = PatchAccumulator::new(vec![false, true, false, true], 2, 2);
        patch
            .observe(1, &[0., f64::NAN, 4., f64::INFINITY], false)
            .unwrap();
        patch.observe(2, &[7u16, 99, 7, 99], false).unwrap();
        patch.observe(1, &[0u8, 1, 1, 1], true).unwrap();
        let report = patch.statistics.report();
        assert_eq!(report["valid_pixel_count"], 2);
        assert_eq!(report["excluded_pixel_count"], 2);
        assert_eq!(report["class_histogram"], json!([1, 1]));
        assert_eq!(report["bands"][0]["mean"], 2.);
        assert_eq!(report["bands"][0]["std"], 2.);
        assert_eq!(report["bands"][1]["std"], 0.);
        assert_eq!(report["bands"][1]["constant"], true);
        assert_eq!(report["bands"][1]["normalization_available"], false);
    }

    #[test]
    fn empty_samples_are_explicit_and_overflow_is_rejected() {
        let patch = PatchAccumulator::new(vec![true; 4], 1, 2);
        assert_eq!(patch.statistics.report()["bands"][0]["mean"], Value::Null);
        let mut moment = Moments::default();
        moment.push(f64::MAX).unwrap();
        assert!(moment.push(-f64::MAX).is_err());
        assert!(add(u64::MAX, 1).is_err());
    }
}

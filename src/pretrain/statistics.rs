//! Pretraining populations using the same raw-value moments as supervised training.
use super::config::{Config, Scene};
use crate::training_stats::{ALGORITHM_VERSION, PIXEL_POLICY, PRECISION, PatchStatistics};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const SCOPE: &str = "completed_pretrain_base_patches";

pub(super) struct Statistics {
    scenes: BTreeMap<String, PatchStatistics>,
    global: Option<PatchStatistics>,
}
impl Statistics {
    pub fn new(config: &Config) -> Self {
        Self {
            scenes: BTreeMap::new(),
            global: config
                .training_band_names
                .as_ref()
                .map(|names| PatchStatistics::empty(names.len(), 0)),
        }
    }
    pub fn merge(&mut self, scene: &Scene, patch: &PatchStatistics) -> Result<(), String> {
        patch.validate_image_population()?;
        self.scenes
            .entry(scene.id.clone())
            .or_insert_with(|| PatchStatistics::empty(scene.band_count, 0))
            .merge(patch)?;
        if let Some(global) = &mut self.global {
            global.merge(patch)?;
        }
        Ok(())
    }
    pub fn report(&self, config: &Config, plan_sha256: &str, scenes: &[Scene]) -> Value {
        let per_scene: BTreeMap<_, _> = scenes
            .iter()
            .filter_map(|scene| {
                self.scenes.get(&scene.id).map(|population| {
                    let mut value = population.image_report();
                    value["source_fingerprint"] = json!(scene.fingerprint);
                    value["band_dtypes"] = json!(vec![scene.dtype.as_str(); scene.band_count]);
                    (scene.id.as_str(), value)
                })
            })
            .collect();
        json!({"schema_version":1,"algorithm_version":ALGORITHM_VERSION,
            "config_hash":config.hash,"plan_sha256":plan_sha256,"scope":SCOPE,
            "value_domain":"stored_raw_values","scale_offset_applied":false,"std_ddof":0,
            "band_index_base":1,"pixel_policy":PIXEL_POLICY,
            "class_policy":"not_applicable_unlabelled","precision":PRECISION,
            "band_names":config.training_band_names,
            "global_train":self.global.as_ref().map(PatchStatistics::image_report),
            "global_unavailable_reason":if self.global.is_none(){Some("shared band layout not declared")}else{None},
            "per_scene":per_scene})
    }
}

pub(super) fn reference(config: &Config) -> Value {
    json!({"path":"metadata/training_stats.json","scope":SCOPE,"global_available":config.training_band_names.is_some()})
}

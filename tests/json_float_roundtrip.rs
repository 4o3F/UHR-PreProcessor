//! JSON persistence must preserve the bits used by strict raster/plan validation.
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn assert_roundtrip(value: f64) {
    let encoded = serde_json::to_string(&value).unwrap();
    let expected = value.to_bits();
    let typed: f64 = serde_json::from_str(&encoded).unwrap();
    assert_eq!(typed.to_bits(), expected, "typed parse of {encoded}");
    let typed: f64 = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(typed.to_bits(), expected, "typed slice parse of {encoded}");
    let typed: f64 = serde_json::from_reader(encoded.as_bytes()).unwrap();
    assert_eq!(typed.to_bits(), expected, "typed reader parse of {encoded}");
    let parsed: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        parsed.as_f64().unwrap().to_bits(),
        expected,
        "Value parse of {encoded}"
    );
    let typed: f64 = serde_json::from_value(parsed).unwrap();
    assert_eq!(typed.to_bits(), expected, "Value-to-f64 parse of {encoded}");
    let parsed: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(
        parsed.as_f64().unwrap().to_bits(),
        expected,
        "Value slice parse of {encoded}"
    );
}

#[test]
fn real_patch_valid_ratio_survives_typed_and_value_json_records_bit_exactly() {
    #[derive(Serialize, Deserialize)]
    struct Record {
        valid_ratio: f64,
    }
    let ratio = 242461_f64 / 262144_f64;
    assert_eq!(ratio.to_bits(), 0.9249153137207031_f64.to_bits());
    let encoded = serde_json::to_string(&Record { valid_ratio: ratio }).unwrap();
    assert_eq!(encoded, r#"{"valid_ratio":0.9249153137207031}"#);
    let typed: Record = serde_json::from_str(&encoded).unwrap();
    let parsed: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(typed.valid_ratio.to_bits(), ratio.to_bits());
    assert_eq!(
        parsed["valid_ratio"].as_f64().unwrap().to_bits(),
        ratio.to_bits()
    );
    assert_roundtrip(ratio);
    // Correct parsing cannot repair decimal digits already rounded in old plans.
    let old: Record = serde_json::from_str(r#"{"valid_ratio":0.9249153137207032}"#).unwrap();
    assert_eq!(old.valid_ratio.to_bits(), ratio.to_bits() + 1);
}

#[test]
fn every_512_squared_patch_ratio_roundtrips_without_accumulating_records() {
    // Only one scalar string/Value is alive per iteration, independent of count.
    for valid_count in 0..=262144 {
        assert_roundtrip(f64::from(valid_count) / 262144_f64);
    }
}

#[test]
fn finite_json_floats_roundtrip_across_sign_geospatial_scale_and_exponent() {
    for value in [
        0.0,
        -0.0,
        500000.9249153137,
        -104.9249153137207,
        1.1102230246251565e-16,
        -242461_f64 / 262144_f64,
        0.1,
        -0.1,
        1e-300,
        -1e-300,
        1e300,
        -1e300,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::MAX,
        f64::MIN,
    ] {
        assert_roundtrip(value);
    }
    // Fixed bit-pattern sweep includes values outside the binary-fraction ratios.
    let mut bits = 0x83ea_b192_47c0_568d_u64;
    for _ in 0..4096 {
        bits ^= bits << 13;
        bits ^= bits >> 7;
        bits ^= bits << 17;
        let value = f64::from_bits(bits);
        if value.is_finite() {
            assert_roundtrip(value);
        }
    }
}

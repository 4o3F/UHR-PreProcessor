use std::{
    env,
    io::{self, Write},
};

fn main() {
    // gdal-sys is a direct dependency and exposes the detected system GDAL
    // version. Match its API gates; never infer availability from the host OS.
    let version: u32 = env::var("DEP_GDAL_VERSION_NUMBER")
        .expect("gdal-sys must report the linked GDAL version")
        .parse()
        .expect("invalid GDAL version number");
    let major = version / 1_000_000;
    let minor = (version % 1_000_000) / 10_000;
    let mut output = io::stdout().lock();
    // These are Cargo build protocol records, not application logs.
    for (name, available) in [
        ("gdal_has_int64", major >= 3 && minor >= 5),
        ("gdal_has_int8", (major >= 3 && minor >= 7) || major >= 4),
    ] {
        writeln!(output, "cargo:rustc-check-cfg=cfg({name})").unwrap();
        if available {
            writeln!(output, "cargo:rustc-cfg={name}").unwrap();
        }
    }
    writeln!(output, "cargo:rerun-if-changed=build.rs").unwrap();
}

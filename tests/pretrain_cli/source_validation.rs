use super::*;

#[test]
fn undefined_color_channels_remain_undefined_in_byte_tiffs() {
    let fixture = Fixture::new();
    let mut memory = DriverManager::get_driver_by_name("MEM")
        .unwrap()
        .create_with_band_type::<u8, _>("", 16, 16, 3)
        .unwrap();
    memory
        .set_geo_transform(&[500000., 1., 0., 1000000., 0., -1.])
        .unwrap();
    memory
        .set_spatial_ref(&SpatialRef::from_epsg(32649).unwrap())
        .unwrap();
    for index in 1..=3 {
        let mut band = memory.rasterband(index).unwrap();
        band.set_color_interpretation(gdal::raster::ColorInterpretation::Undefined)
            .unwrap();
        band.set_description(&format!("Layer_{index}")).unwrap();
        band.set_no_data_value(Some(0.)).unwrap();
        band.fill(10. + index as f64, None).unwrap();
    }
    let path = fixture.0.join("images/undefined.tif");
    let output = memory
        .create_copy(
            &DriverManager::get_driver_by_name("GTiff").unwrap(),
            &path,
            &gdal::raster::RasterCreationOptions::default(),
        )
        .unwrap();
    drop(output);
    let source = Dataset::open(&path).unwrap();
    assert!((1..=3).all(
        |index| source.rasterband(index).unwrap().color_interpretation()
            == gdal::raster::ColorInterpretation::Undefined
    ));
    drop(source);
    fixture.ok("pretrain");
    fixture.ok("validate-pretrain");
    let before = snapshot(&fixture.0.join("output/pretrain/images"));
    fixture.ok("pretrain");
    fixture.ok("validate-pretrain");
    assert_eq!(before, snapshot(&fixture.0.join("output/pretrain/images")));
    for (path, _, _) in before {
        let patch = Dataset::open(path).unwrap();
        assert!((1..=3).all(
            |index| patch.rasterband(index).unwrap().color_interpretation()
                == gdal::raster::ColorInterpretation::Undefined
        ));
    }
}

#[test]
fn checksum_mode_rejects_same_stat_source_pixel_changes() {
    let f = Fixture::new();
    f.image("scene.tif", (16, 16), 4, false, false);
    let policy_path = f.0.join("config.toml");
    let policy = fs::read_to_string(&policy_path).unwrap().replace(
        "images_dir=\"images\"",
        "images_dir=\"images\"\nfingerprint_mode=\"checksum\"",
    );
    fs::write(&policy_path, policy).unwrap();
    f.ok("pretrain");
    let path = f.0.join("images/scene.tif");
    let before = path.metadata().unwrap();
    let mut source = Dataset::open_ex(
        &path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    source
        .rasterband(1)
        .unwrap()
        .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![99u16]))
        .unwrap();
    source.flush_cache().unwrap();
    drop(source);
    assert_eq!(path.metadata().unwrap().len(), before.len());
    fs::File::open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    f.fail("pretrain", "context mismatch");
    f.fail("validate-pretrain", "context mismatch");
}

#[test]
fn metadata_only_plan_does_not_decode_corrupt_image_pixels() {
    use std::io::{Seek, SeekFrom, Write};
    let f = Fixture::new();
    let path = f.0.join("images/scene.tif");
    let mut image = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type_with_options::<u16, _>(
            &path,
            16,
            16,
            4,
            &gdal::raster::RasterCreationOptions::from_iter(["COMPRESS=DEFLATE"]),
        )
        .unwrap();
    image
        .set_geo_transform(&[500000., 1., 0., 1000000., 0., -1.])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32649).unwrap())
        .unwrap();
    for i in 1..=4 {
        image.rasterband(i).unwrap().fill(11., None).unwrap();
    }
    image.flush_cache().unwrap();
    let offset: u64 = image
        .rasterband(1)
        .unwrap()
        .metadata_item("BLOCK_OFFSET_0_0", "TIFF")
        .unwrap()
        .parse()
        .unwrap();
    drop(image);
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[0xff, 0xff]).unwrap();
    drop(file);
    f.ok("plan-pretrain");
    let result = f.cli("pretrain").output().unwrap();
    assert!(!result.status.success());
    assert!(!f.0.join("output").exists());
}

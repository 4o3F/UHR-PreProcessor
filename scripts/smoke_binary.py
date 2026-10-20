#!/usr/bin/env python3
"""Exercise the packaged CLI using only distribution runtime dependencies."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from osgeo import gdal, osr


def main():
    binary = str(Path(sys.argv[1]).resolve())
    gdal.UseExceptions()
    with tempfile.TemporaryDirectory(prefix="uhr-runtime-smoke-") as directory:
        root = Path(directory)
        (root / "images").mkdir()
        (root / "labels").mkdir()
        crs = osr.SpatialReference()
        crs.ImportFromEPSG(32633)
        for bands in (3, 4, 5):
            image = gdal.GetDriverByName("GTiff").Create(str(root / f"images/scene{bands}.tif"), 64, 64, bands, gdal.GDT_UInt16, ["TILED=YES", "BLOCKXSIZE=16", "BLOCKYSIZE=16", "COMPRESS=DEFLATE"])
            image.SetGeoTransform([500000 + bands * 256, 1, 0, 1000000, 0, -1])
            image.SetProjection(crs.ExportToWkt())
            for index in range(1, bands + 1):
                image.GetRasterBand(index).Fill(100 + index)
            image = None
            label = gdal.GetDriverByName("MEM").Create("", 64, 64, 3, gdal.GDT_Byte)
            label.GetRasterBand(1).Fill(255)
            label.GetRasterBand(2).Fill(0)
            label.GetRasterBand(3).Fill(0)
            png = gdal.GetDriverByName("PNG").CreateCopy(str(root / f"labels/scene{bands}.png"), label)
            png = label = None
        config = root / "config.toml"
        config.write_text('''[input]
images_dir="images"
labels_dir="labels"
fingerprint_mode="checksum"
[classes]
valid_classes=["target"]
mapping=[{id=0,name="background",rgb=[0,0,0]},{id=1,name="target",rgb=[255,0,0]}]
[patch]
width=8
height=8
stride_x=8
stride_y=8
min_valid_ratio=0.5
[spatial]
unit_width=32
unit_height=32
[split]
guard_distance={value=0.0,unit="meters"}
[image_filter]
max_nodata_ratio=0.1
[performance]
workers=2
[output]
root="output"
''')
        environment = dict(os.environ, OTEL_SDK_DISABLED="true", RUST_LOG="warn")
        def run(command):
            subprocess.run([binary, command, "--config", str(config)], env=environment, check=True)
        run("dry-run")
        assert not (root / "output").exists()
        plan = json.loads((root / ".work/metadata/stats.json").read_text())
        assert plan["planned_count"] > 0
        run("extract")
        run("validate-base")
        stats = json.loads((root / "output/metadata/stats.json").read_text())
        assert stats["completed_count"] == plan["planned_count"]
        assert all(count > 0 for count in stats["split_counts"])
        training_path = root / "output/metadata/training_stats.json"
        training_bytes = training_path.read_bytes()
        training = json.loads(training_bytes)
        assert training["global_train"] is None  # No shared band layout was declared.
        assert training["per_scene"]
        for scene in training["per_scene"].values():
            for index, band in enumerate(scene["bands"], 1):
                assert band["count"] == scene["valid_pixel_count"] > 0
                assert band["mean"] == 100 + index
                assert band["std"] == 0
                assert band["constant"]
                assert not band["normalization_available"]
        images = sorted((root / "output").glob("*/images/*.tif"))
        assert images
        assert {gdal.Open(str(path)).RasterCount for path in images} == {3, 4, 5}
        for path in images:
            image = gdal.Open(str(path))
            for index in range(1, image.RasterCount + 1):
                band = image.GetRasterBand(index)
                assert band.DataType == gdal.GDT_UInt16
                assert (band.ReadAsArray() == 100 + index).all()
        run("extract")
        run("validate-base")
        assert training_path.read_bytes() == training_bytes
        print(f"runtime smoke passed: GDAL {gdal.VersionInfo('RELEASE_NAME')}, {len(images)} patches, 3/4/5 bands, dry-run/extract/validate/recovery")


if __name__ == "__main__":
    main()

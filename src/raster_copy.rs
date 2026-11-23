//! Image patch writing, including color layouts that require GTiff's CreateCopy metadata path.
use crate::{
    extraction::{ImageWindow, RasterReference, write_raster_window},
    retry::PatchError,
};
use gdal::{
    Dataset,
    raster::{ColorInterpretation, GdalDataType},
};
use std::{
    ffi::{CStr, CString},
    path::Path,
    ptr::{self, NonNull},
};

/// Write one source image window, keeping all-Undefined three-band Byte roles.
///
/// GTiff infers a gray first band for such layouts when bands are created
/// individually; CreateCopy writes the explicit Undefined roles instead.
pub(crate) fn write_window(
    source: &Dataset,
    reference: &RasterReference<'_>,
    window: &ImageWindow,
    path: &Path,
) -> Result<(), PatchError> {
    let first = source.rasterband(1).map_err(|e| e.to_string())?;
    let undefined_byte_channels = source.raster_count() == 3
        && first.band_type() == GdalDataType::UInt8
        && (1..=3)
            .map(|index| {
                source
                    .rasterband(index)
                    .map(|band| band.color_interpretation())
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
            .iter()
            .all(|color| *color == ColorInterpretation::Undefined);
    if !undefined_byte_channels {
        return write_raster_window(source, reference, window, path);
    }
    translate_window(source, window, path).map_err(PatchError::from)
}

struct TranslateOptions(NonNull<gdal_sys::GDALTranslateOptions>);
impl Drop for TranslateOptions {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns the non-null options returned by GDAL.
        unsafe {
            gdal_sys::GDALTranslateOptionsFree(self.0.as_ptr());
        }
    }
}

fn translate_error(operation: &str) -> String {
    // SAFETY: GDAL's error text is NUL-terminated and copied before another GDAL call.
    let message = unsafe {
        let raw = gdal_sys::CPLGetLastErrorMsg();
        if raw.is_null() {
            String::new()
        } else {
            CStr::from_ptr(raw).to_string_lossy().into_owned()
        }
    };
    format!("{operation}: {message}")
}

fn translate_window(source: &Dataset, window: &ImageWindow, path: &Path) -> Result<(), String> {
    let destination = CString::new(path.to_str().ok_or("non-UTF8 patch output path")?)
        .map_err(|e| e.to_string())?;
    let arguments = [
        "-of".to_owned(),
        "GTiff".to_owned(),
        "-srcwin".to_owned(),
        window.pixel_x.to_string(),
        window.pixel_y.to_string(),
        window.width.to_string(),
        window.height.to_string(),
        "-co".to_owned(),
        "COMPRESS=DEFLATE".to_owned(),
        "-co".to_owned(),
        "NUM_THREADS=1".to_owned(),
    ]
    .into_iter()
    .map(CString::new)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())?;
    let mut pointers = arguments
        .iter()
        .map(|arg| arg.as_ptr().cast_mut())
        .chain(std::iter::once(ptr::null_mut()))
        .collect::<Vec<_>>();
    // SAFETY: argv is NUL-terminated; its strings outlive options and translation.
    let raw_options =
        unsafe { gdal_sys::GDALTranslateOptionsNew(pointers.as_mut_ptr(), ptr::null_mut()) };
    let options = TranslateOptions(
        NonNull::new(raw_options)
            .ok_or_else(|| translate_error("create patch translation options"))?,
    );
    let mut usage_error = 0;
    // SAFETY: source is borrowed and live; destination/options remain valid for the call.
    // GDAL returns a new owned dataset and does not transfer ownership of source.
    let output = unsafe {
        gdal_sys::GDALTranslate(
            destination.as_ptr(),
            source.c_dataset(),
            options.0.as_ptr(),
            &mut usage_error,
        )
    };
    if output.is_null() {
        return Err(translate_error("translate patch window"));
    }
    // SAFETY: GDAL returned a non-null, newly owned handle; this is its only Rust owner.
    let mut output = unsafe { Dataset::from_c_dataset(output) };
    if usage_error != 0 {
        return Err("invalid patch translation options".into());
    }
    output.flush_cache().map_err(|e| e.to_string())
}

use std::io::{BufRead, Seek};
use std::path::Path;

use color_eyre::{eyre::WrapErr, Report};
use image::{DynamicImage, ImageReader, ImageResult, Limits};

/// The image crate refuses to allocate more than 512 MiB by default. jxl-oxide
/// decodes into f32 planes, so a 6000x4000 JPEG XL already needs ~700 MiB.
/// 2 GiB is enough for images of roughly 60 megapixels, while still refusing
/// files that claim absurd dimensions.
const MAX_DECODE_ALLOC: u64 = 2 * 1024 * 1024 * 1024;

pub fn open_image(path: impl AsRef<Path>) -> Result<DynamicImage, Report> {
    let path = path.as_ref();
    decode(ImageReader::open(path)?.with_guessed_format()?)
        .wrap_err(format!("Could not decode image: {}", path.display()))
}

#[cfg(feature = "web-image")]
pub fn read_image(bytes: &[u8]) -> Result<DynamicImage, Report> {
    decode(ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?)
        .wrap_err("Could not decode image")
}

fn decode<R: BufRead + Seek>(mut reader: ImageReader<R>) -> ImageResult<DynamicImage> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    reader.decode()
}

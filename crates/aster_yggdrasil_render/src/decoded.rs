//! Decoded Minecraft skin texture type.

use image::{ImageFormat, RgbaImage};

use crate::{engine::validate_skin_dimensions, error::RenderError};

/// Decoded and validated Minecraft skin texture.
///
/// Byte-oriented APIs are convenient, but they decode PNG data on every render.
/// Batch renderers can decode once into `DecodedSkin`, then reuse it with
/// workspace rendering APIs to avoid repeated decoder and source-image
/// allocations.
#[derive(Debug, Clone)]
pub struct DecodedSkin {
    image: RgbaImage,
}

impl DecodedSkin {
    /// Decode PNG bytes and validate that the dimensions match a Minecraft skin
    /// layout: 64x64, 64x32 legacy, or an HD multiple of those layouts.
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Self, RenderError> {
        let image = decode_skin_png(bytes)?;
        validate_skin_dimensions(&image)?;
        Ok(Self { image })
    }

    /// Borrow the decoded RGBA texture.
    pub fn image(&self) -> &RgbaImage {
        &self.image
    }

    /// Return decoded texture dimensions.
    pub fn dimensions(&self) -> (u32, u32) {
        self.image.dimensions()
    }

    /// Whether the skin uses the legacy 64x32 layout.
    pub fn is_legacy_layout(&self) -> bool {
        self.image
            .height()
            .checked_mul(2)
            .is_some_and(|double_height| double_height == self.image.width())
    }
}

const MAX_SKIN_DIMENSION: u32 = 4096;

pub(crate) fn decode_skin_png(bytes: &[u8]) -> Result<RgbaImage, RenderError> {
    use image::ImageDecoder as _;

    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes))
        .map_err(RenderError::InvalidPng)?;
    let (width, height) = decoder.dimensions();
    let ratio_valid = width % 64 == 0 && (height == width || height.checked_mul(2) == Some(width));
    if width == 0
        || height == 0
        || width > MAX_SKIN_DIMENSION
        || height > MAX_SKIN_DIMENSION
        || !ratio_valid
    {
        return Err(RenderError::InvalidDimensions { width, height });
    }

    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SKIN_DIMENSION);
    limits.max_image_height = Some(MAX_SKIN_DIMENSION);
    reader.limits(limits);
    reader
        .decode()
        .map_err(RenderError::InvalidPng)
        .map(|image| image.to_rgba8())
}

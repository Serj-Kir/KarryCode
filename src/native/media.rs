use super::{models::Protocol, provider::Visual};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use image::{ImageFormat, ImageReader};
use serde_json::{Value, json};
use std::io::Cursor;

pub(in crate::native) const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
pub(in crate::native) const MAX_TOTAL_PIXELS: u64 = 16_000_000;
const ANTHROPIC_IMAGE_LIMIT: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct DecodedImage {
    pub visual: Visual,
    pub width: u32,
    pub height: u32,
    pub input_bytes: usize,
}

impl DecodedImage {
    pub(in crate::native) fn pixels(&self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }
}

pub(in crate::native) fn provider_byte_limit(protocol: Protocol) -> usize {
    match protocol {
        Protocol::AnthropicMessages => ANTHROPIC_IMAGE_LIMIT,
        Protocol::ChatCompletions | Protocol::Responses => MAX_INPUT_BYTES,
    }
}

/// Validates and decodes user-supplied PNG or JPEG bytes before any allocation over pixel limits.
pub(in crate::native) fn decode_detailed(bytes: &[u8]) -> Result<DecodedImage> {
    ensure!(
        !bytes.is_empty(),
        tr!("Файл изображения пуст.", "The image file is empty.")
    );
    ensure!(
        bytes.len() <= MAX_INPUT_BYTES,
        tr!(
            "Изображение превышает лимит 8 МиБ.",
            "Image exceeds the 8 MiB limit."
        )
    );
    let format = image::guess_format(bytes).context(tr!(
        "Поддерживаются только изображения PNG и JPEG.",
        "Only PNG and JPEG images are supported."
    ))?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        _ => bail!(tr!(
            "Поддерживаются только изображения PNG и JPEG.",
            "Only PNG and JPEG images are supported."
        )),
    };

    // Inspect dimensions before full decode so oversized images cannot allocate huge buffers.
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .context(tr!(
            "Не удалось прочитать размеры изображения.",
            "Could not read image dimensions."
        ))?;
    ensure!(
        width > 0 && height > 0,
        tr!(
            "Изображение имеет нулевые размеры.",
            "Image has zero dimensions."
        )
    );
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    ensure!(
        pixels <= MAX_TOTAL_PIXELS,
        trf!(
            "Изображение {width}×{height} превышает лимит 16 млн пикселей.",
            "Image {width}×{height} exceeds the 16M pixel limit."
        )
    );

    // Perform full decode to reject corrupted payloads before sending to a provider.
    let _decoded = ImageReader::with_format(Cursor::new(bytes), format)
        .decode()
        .context(tr!(
            "Изображение повреждено и не может быть декодировано.",
            "The image is corrupted and cannot be decoded."
        ))?;

    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(DecodedImage {
        visual: Visual {
            mime: mime.to_owned(),
            data,
        },
        width,
        height,
        input_bytes: bytes.len(),
    })
}

#[allow(dead_code)]
pub(in crate::native) fn decode(bytes: &[u8]) -> Result<Visual> {
    Ok(decode_detailed(bytes)?.visual)
}

/// Decodes a Windows clipboard `CF_DIB` payload into a validated PNG `DecodedImage`,
/// checking pixel count and buffer bounds prior to allocation.
#[cfg(windows)]
pub(in crate::native) fn decode_dib(bytes: &[u8]) -> Result<DecodedImage> {
    ensure!(
        bytes.len() >= 40 && bytes.len() <= MAX_INPUT_BYTES * 4,
        tr!(
            "Изображение в буфере обмена повреждено или слишком велико.",
            "Clipboard image is invalid or too large."
        )
    );
    let header_size = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    ensure!(
        header_size >= 40 && header_size <= bytes.len(),
        "Invalid DIB header"
    );
    let raw_w = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let raw_h = i32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let planes = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
    let bit_count = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    ensure!(
        raw_w > 0 && raw_h != 0 && planes == 1,
        "Unsupported DIB dimensions"
    );
    let width = raw_w as u32;
    let height = raw_h.unsigned_abs();
    let top_down = raw_h < 0;
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    ensure!(
        pixels <= MAX_TOTAL_PIXELS,
        trf!(
            "Изображение из буфера {width}×{height} превышает лимит 16 млн пикселей.",
            "Clipboard image {width}×{height} exceeds the 16M pixel limit."
        )
    );
    let clr_used = u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as usize;
    ensure!(
        matches!(bit_count, 24 | 32) && matches!(compression, 0 | 3),
        "Unsupported DIB pixel format"
    );
    let extra_masks = if header_size == 40 && compression == 3 {
        12
    } else {
        0
    };
    let palette_bytes = if header_size == 40 && compression == 0 && clr_used <= 256 {
        clr_used * 4
    } else {
        0
    };
    let pixel_offset = header_size + extra_masks + palette_bytes;
    let bpp = usize::from(bit_count / 8);
    let row_stride = (usize::try_from(width)? * bpp).div_ceil(4) * 4;
    let needed = row_stride
        .checked_mul(usize::try_from(height)?)
        .and_then(|n| n.checked_add(pixel_offset))
        .context("DIB size overflow")?;
    ensure!(needed <= bytes.len(), "Truncated DIB pixel data");

    // Parse optional BI_BITFIELDS RGBA masks (present in BITMAPINFOHEADER+12 or BITMAPV4/V5 headers).
    let masks = if bpp == 4 && compression == 3 && bytes.len() >= 52 {
        let r_mask = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        let g_mask = u32::from_le_bytes(bytes[44..48].try_into().unwrap());
        let b_mask = u32::from_le_bytes(bytes[48..52].try_into().unwrap());
        let a_mask = if header_size >= 56 && bytes.len() >= 56 {
            u32::from_le_bytes(bytes[52..56].try_into().unwrap())
        } else {
            0
        };
        if r_mask != 0 && g_mask != 0 && b_mask != 0 {
            Some((r_mask, g_mask, b_mask, a_mask))
        } else {
            None
        }
    } else {
        None
    };
    let extract = |word: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 255;
        }
        let shift = mask.trailing_zeros();
        let max = mask >> shift;
        let val = (word & mask) >> shift;
        if max == 0 {
            0
        } else if max == 255 {
            val as u8
        } else {
            ((u64::from(val) * 255) / u64::from(max)) as u8
        }
    };

    let mut rgba = image::RgbaImage::new(width, height);
    let mut any_nonzero_alpha = false;
    for y in 0..height {
        let src_y = if top_down { y } else { height - 1 - y } as usize;
        let row = &bytes[pixel_offset + src_y * row_stride..];
        for x in 0..width {
            let off = (x as usize) * bpp;
            let (r, g, b, a) = if let Some((rm, gm, bm, am)) = masks {
                let px = u32::from_le_bytes(row[off..off + 4].try_into().unwrap());
                let alpha = if am != 0 { extract(px, am) } else { 255 };
                if am != 0 && alpha != 0 {
                    any_nonzero_alpha = true;
                }
                (extract(px, rm), extract(px, gm), extract(px, bm), alpha)
            } else {
                let b = row[off];
                let g = row[off + 1];
                let r = row[off + 2];
                let a = if bpp == 4 {
                    if row[off + 3] != 0 {
                        any_nonzero_alpha = true;
                    }
                    row[off + 3]
                } else {
                    255
                };
                (r, g, b, a)
            };
            rgba.put_pixel(x, y, image::Rgba([r, g, b, a]));
        }
    }
    // Many Windows apps (Snipping Tool, GDI) leave alpha byte = 0 for opaque 32-bit DIBs.
    if bpp == 4 && !any_nonzero_alpha {
        for px in rgba.pixels_mut() {
            px[3] = 255;
        }
    }
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .context("Failed to encode clipboard image as PNG")?;
    decode_detailed(&png_bytes)
}

/// Builds the protocol-specific content block for a user-attached image.
pub(in crate::native) fn block(protocol: Protocol, image: &Visual) -> Value {
    let data_url = format!("data:{};base64,{}", image.mime, image.data);
    match protocol {
        Protocol::ChatCompletions => {
            json!({
                "type": "image_url",
                "image_url": { "url": data_url }
            })
        }
        Protocol::Responses => {
            json!({
                "type": "input_image",
                "image_url": data_url
            })
        }
        Protocol::AnthropicMessages => {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": image.mime,
                    "data": image.data
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_11_images() {
        let v = Visual {
            mime: "image/png".into(),
            data: "YQ==".into(),
        };
        assert_eq!(block(Protocol::ChatCompletions, &v)["type"], "image_url");
        assert_eq!(block(Protocol::Responses, &v)["type"], "input_image");
        assert_eq!(
            block(Protocol::AnthropicMessages, &v)["source"]["type"],
            "base64"
        );
        assert!(decode(b"not a PNG").is_err());
    }

    #[test]
    fn tui12_11_real_png_jpeg_and_corrupt_rejection() -> Result<()> {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([12, 34, 56]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
        let decoded_png = decode_detailed(&png)?;
        assert_eq!(decoded_png.visual.mime, "image/png");
        assert_eq!((decoded_png.width, decoded_png.height), (2, 2));

        let mut jpg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut jpg), ImageFormat::Jpeg)?;
        let decoded_jpg = decode_detailed(&jpg)?;
        assert_eq!(decoded_jpg.visual.mime, "image/jpeg");
        assert_eq!((decoded_jpg.width, decoded_jpg.height), (2, 2));

        // Corrupt PNG (valid magic header, broken body) must be rejected
        let mut corrupt = png.clone();
        corrupt.truncate(12);
        assert!(decode(&corrupt).is_err());
        Ok(())
    }
}

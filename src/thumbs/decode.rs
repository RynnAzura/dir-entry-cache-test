use crate::media_decode::{
    MAX_SVG_FILE_BYTES, apply_orientation_rgba, extract_raw_thumb_jpeg, is_raw_path,
    is_shell_only_path, is_svg_path, svg_usvg_options,
};
use exif::{In, Reader, Tag};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageReader, RgbImage, RgbaImage};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::mpsc;

use super::jpeg_codec::{self, JpegDecoded};
use super::{DecodedThumb, ThumbCancelToken};

const MAX_THUMB_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const MAX_THUMB_IMAGE_DIM: u32 = 32_768;
const MAX_JPEG_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PNG_FILE_BYTES: u64 = 128 * 1024 * 1024;
const JPEG_HEADER_READ_BYTES: usize = 128 * 1024;
/// Límite máximo de un JPEG ya válido (IFD1 o archivo pequeño sin rotación) para guardarlo
/// directo en L1.5/L2 sin pasar por `jpeg-encoder`.
const MAX_PREENCODED_JPEG_BYTES: usize = 96 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

thread_local! {
    static THREAD_RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

/// Resultado de generación L3 con metadatos de opacidad y JPEG pre-codificado opcional
/// para evitar recomprimir miniaturas EXIF IFD1 o JPEGs pequeños ya válidos.
pub(super) struct GeneratedThumb {
    pub thumb: DecodedThumb,
    pub is_opaque: bool,
    pub preencoded_jpeg: Option<Vec<u8>>,
}

impl GeneratedThumb {
    #[inline]
    fn opaque(thumb: DecodedThumb) -> Self {
        Self {
            thumb,
            is_opaque: true,
            preencoded_jpeg: None,
        }
    }

    #[cfg(target_os = "windows")]
    #[inline]
    fn maybe_alpha(thumb: DecodedThumb) -> Self {
        Self {
            thumb,
            is_opaque: false,
            preencoded_jpeg: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Decodificación, orientación y redimensionado SIMD directo a RGBA8
// ---------------------------------------------------------------------------

#[inline]
fn is_no_exif_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("bmp")
            || e.eq_ignore_ascii_case("gif")
            || e.eq_ignore_ascii_case("ico")
    })
}

#[inline]
fn is_jpeg_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("jpg")
            || e.eq_ignore_ascii_case("jpeg")
            || e.eq_ignore_ascii_case("jpe")
            || e.eq_ignore_ascii_case("jfif")
    })
}

#[inline]
fn is_png_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

#[inline]
fn read_exif_orientation(bytes: &[u8]) -> u32 {
    let mut cur = Cursor::new(bytes);
    Reader::new()
        .read_from_container(&mut cur)
        .ok()
        .and_then(|exif| {
            exif.get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
        })
        .unwrap_or(1)
}

#[inline]
fn thumb_resize_options(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    is_opaque: bool,
) -> ResizeOptions {
    let downscale_ratio = (src_w / dst_w.max(1)).max(src_h / dst_h.max(1));
    let filter = if downscale_ratio >= 2 {
        FilterType::Box
    } else {
        FilterType::Bilinear
    };
    ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(filter))
        .use_alpha(!is_opaque)
}

fn apply_orientation_rgb(img: RgbImage, orientation: u32) -> RgbImage {
    use image::imageops;
    match orientation {
        2 => imageops::flip_horizontal(&img),
        3 => imageops::rotate180(&img),
        4 => imageops::flip_vertical(&img),
        5 => imageops::flip_horizontal(&imageops::rotate90(&img)),
        6 => imageops::rotate90(&img),
        7 => imageops::flip_horizontal(&imageops::rotate270(&img)),
        8 => imageops::rotate270(&img),
        _ => img,
    }
}

fn resize_rgba_slice_to_thumb(
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    max_size: u32,
    orientation: u32,
    is_opaque: bool,
) -> Result<DecodedThumb, String> {
    if src_w <= max_size && src_h <= max_size {
        if orientation <= 1 {
            return Ok(DecodedThumb::from_rgba_slice(src_w, src_h, rgba));
        }
        let img = RgbaImage::from_raw(src_w, src_h, rgba.to_vec())
            .ok_or_else(|| "Error construyendo imagen RGBA.".to_string())?;
        let oriented = apply_orientation_rgba(img, orientation);
        let (w, h) = oriented.dimensions();
        return Ok(DecodedThumb::from_rgba_vec(w, h, oriented.into_raw()));
    }

    let scale = (max_size as f32 / src_w.max(src_h) as f32).min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);

    let src_image =
        ImageRef::new(src_w, src_h, rgba, PixelType::U8x4).map_err(|e| e.to_string())?;
    let options = thumb_resize_options(src_w, src_h, dst_w, dst_h, is_opaque);

    if orientation <= 1 {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(dst_w, dst_h);
        {
            let mut dst_image =
                Image::from_slice_u8(dst_w, dst_h, pixels.make_mut_bytes(), PixelType::U8x4)
                    .map_err(|e| e.to_string())?;
            THREAD_RESIZER.with(|cell| {
                let mut resizer = cell.borrow_mut();
                resizer
                    .resize(&src_image, &mut dst_image, &options)
                    .map_err(|e| e.to_string())
            })?;
        }
        Ok(DecodedThumb {
            width: dst_w,
            height: dst_h,
            pixels,
        })
    } else {
        let mut dst_image = Image::new(dst_w, dst_h, PixelType::U8x4);
        THREAD_RESIZER.with(|cell| {
            let mut resizer = cell.borrow_mut();
            resizer
                .resize(&src_image, &mut dst_image, &options)
                .map_err(|e| e.to_string())
        })?;
        let small = RgbaImage::from_raw(dst_w, dst_h, dst_image.into_vec())
            .ok_or_else(|| "Error construyendo miniatura RGBA.".to_string())?;
        let oriented = apply_orientation_rgba(small, orientation);
        let (w, h) = oriented.dimensions();
        Ok(DecodedThumb::from_rgba_vec(w, h, oriented.into_raw()))
    }
}

fn resize_rgb_slice_to_thumb(
    src_w: u32,
    src_h: u32,
    rgb: &[u8],
    max_size: u32,
    orientation: u32,
) -> Result<DecodedThumb, String> {
    if src_w <= max_size && src_h <= max_size {
        if orientation <= 1 {
            return Ok(DecodedThumb::from_rgb_slice(src_w, src_h, rgb));
        }
        let img = RgbImage::from_raw(src_w, src_h, rgb.to_vec())
            .ok_or_else(|| "Error construyendo imagen RGB.".to_string())?;
        let oriented = apply_orientation_rgb(img, orientation);
        let (w, h) = oriented.dimensions();
        return Ok(DecodedThumb::from_rgb_slice(w, h, oriented.as_raw()));
    }

    let scale = (max_size as f32 / src_w.max(src_h) as f32).min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);

    let src_image = ImageRef::new(src_w, src_h, rgb, PixelType::U8x3).map_err(|e| e.to_string())?;
    let mut dst_image = Image::new(dst_w, dst_h, PixelType::U8x3);
    let options = thumb_resize_options(src_w, src_h, dst_w, dst_h, true);

    THREAD_RESIZER.with(|cell| {
        let mut resizer = cell.borrow_mut();
        resizer
            .resize(&src_image, &mut dst_image, &options)
            .map_err(|e| e.to_string())
    })?;

    if orientation <= 1 {
        Ok(DecodedThumb::from_rgb_slice(
            dst_w,
            dst_h,
            dst_image.buffer(),
        ))
    } else {
        let small = RgbImage::from_raw(dst_w, dst_h, dst_image.into_vec())
            .ok_or_else(|| "Error construyendo miniatura RGB.".to_string())?;
        let oriented = apply_orientation_rgb(small, orientation);
        let (w, h) = oriented.dimensions();
        Ok(DecodedThumb::from_rgb_slice(w, h, oriented.as_raw()))
    }
}

fn finish_jpeg_decoded(
    decoded: JpegDecoded,
    max_size: u32,
    orientation: u32,
) -> Result<DecodedThumb, String> {
    match decoded {
        JpegDecoded::Direct(thumb) => Ok(thumb),
        JpegDecoded::Rgba {
            width,
            height,
            data,
        } => resize_rgba_slice_to_thumb(width, height, &data, max_size, orientation, true),
        JpegDecoded::Rgb {
            width,
            height,
            data,
        } => resize_rgb_slice_to_thumb(width, height, &data, max_size, orientation),
    }
}

fn resize_dyn_to_generated(
    img: DynamicImage,
    max_size: u32,
    orientation: u32,
) -> Result<GeneratedThumb, String> {
    let src_w = img.width();
    let src_h = img.height();

    if img.color().has_alpha() {
        let rgba = img.into_rgba8();
        let thumb =
            resize_rgba_slice_to_thumb(src_w, src_h, rgba.as_raw(), max_size, orientation, false)?;
        return Ok(GeneratedThumb {
            thumb,
            is_opaque: false,
            preencoded_jpeg: None,
        });
    }

    let rgb = img.into_rgb8();
    let thumb = resize_rgb_slice_to_thumb(src_w, src_h, rgb.as_raw(), max_size, orientation)?;
    Ok(GeneratedThumb::opaque(thumb))
}

fn thumb_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMB_IMAGE_DIM);
    limits.max_image_height = Some(MAX_THUMB_IMAGE_DIM);
    limits.max_alloc = Some(MAX_THUMB_DECODE_ALLOC_BYTES);
    limits
}

/// Comprueba si la miniatura EXIF embebida (IFD1) tiene resolución suficiente y relación de aspecto
/// compatible con la imagen principal (descarta miniaturas 160x120 borrosas o con barras negras).
/// Si no necesita redimensionado ni rotación y pesa `<= 96 KB`, devuelve también los bytes JPEG originales
/// para inyectarlos directo en L1.5 y L2 sin recomprimir.
fn try_decode_exif_ifd1_thumb(
    exif: &exif::Exif,
    primary_orientation: u32,
    primary_info: Option<jpeg_codec::JpegInfo>,
    max_size: u32,
) -> Option<GeneratedThumb> {
    let off = exif
        .get_field(Tag::JPEGInterchangeFormat, In::THUMBNAIL)
        .and_then(|f| f.value.get_uint(0))? as usize;
    let len = exif
        .get_field(Tag::JPEGInterchangeFormatLength, In::THUMBNAIL)
        .and_then(|f| f.value.get_uint(0))? as usize;
    let buf = exif.buf();
    let end = off.checked_add(len)?;
    if len < 512 || end > buf.len() {
        return None;
    }
    let thumb_bytes = &buf[off..end];
    if !thumb_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return None;
    }

    let thumb_info = jpeg_codec::read_info(thumb_bytes).ok()?;
    let thumb_long = thumb_info.width.max(thumb_info.height);
    let min_acceptable = (max_size.saturating_mul(3) / 4).max(160);
    if thumb_long < min_acceptable {
        return None;
    }

    // Validar relación de aspecto contra la imagen principal para evitar thumbnails 4:3 con letterbox
    let mut eff_orientation = exif
        .get_field(Tag::Orientation, In::THUMBNAIL)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(primary_orientation);

    if let Some(main_info) = primary_info {
        let main_ar = main_info.width as f32 / main_info.height.max(1) as f32;
        let thumb_ar = thumb_info.width as f32 / thumb_info.height.max(1) as f32;
        let inv_thumb_ar = thumb_info.height as f32 / thumb_info.width.max(1) as f32;

        let same_ar = ((main_ar / thumb_ar) - 1.0).abs() <= 0.06;
        let transposed_ar = ((main_ar / inv_thumb_ar) - 1.0).abs() <= 0.06;

        if !same_ar && !transposed_ar {
            return None;
        }
        // Si la cámara ya entregó la miniatura IFD1 pre-rotada (5..=8) y el aspecto aparece transpuesto,
        // no volver a rotar para evitar doble giro.
        if (5..=8).contains(&eff_orientation) && transposed_ar && !same_ar {
            eff_orientation = 1;
        }
    }

    let direct = jpeg_codec::decode_to_thumb_rgba_direct(thumb_bytes).ok()?;
    if direct.width <= max_size && direct.height <= max_size && eff_orientation <= 1 {
        let preencoded_jpeg =
            (thumb_bytes.len() <= MAX_PREENCODED_JPEG_BYTES).then(|| thumb_bytes.to_vec());
        return Some(GeneratedThumb {
            thumb: direct,
            is_opaque: true,
            preencoded_jpeg,
        });
    }
    let resized = resize_rgba_slice_to_thumb(
        direct.width,
        direct.height,
        direct.as_rgba_bytes(),
        max_size,
        eff_orientation,
        true,
    )
    .ok()?;
    Some(GeneratedThumb::opaque(resized))
}

fn generate_jpeg_thumb_rgba(
    mut file: File,
    mut buf: Vec<u8>,
    file_len: u64,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if file_len > MAX_JPEG_FILE_BYTES {
        return Err("Archivo JPEG demasiado grande para miniatura.".to_string());
    }

    // Leer EXIF (orientación + posible miniatura IFD1) usando solo la cabecera ya leída (<= 128 KB).
    // Solo parsear dimensiones SOF de la principal si existe miniatura IFD1 que validar.
    let mut orientation = 1u32;
    let mut primary_info: Option<jpeg_codec::JpegInfo> = None;
    let mut exif_cur = Cursor::new(buf.as_slice());
    if let Ok(exif) = Reader::new().read_from_container(&mut exif_cur) {
        orientation = exif
            .get_field(Tag::Orientation, In::PRIMARY)
            .and_then(|f| f.value.get_uint(0))
            .unwrap_or(1);

        if exif
            .get_field(Tag::JPEGInterchangeFormat, In::THUMBNAIL)
            .is_some()
        {
            primary_info = jpeg_codec::read_info(&buf).ok();
            if let Some(ifd1_thumb) =
                try_decode_exif_ifd1_thumb(&exif, orientation, primary_info, max_size)
            {
                return Ok(ifd1_thumb);
            }
        }
    }

    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }

    // Si el archivo tiene más bytes tras la cabecera inicial, leer el resto en el mismo Vec sin releer los primeros 128 KB
    if (buf.len() as u64) < file_len {
        let extra = (file_len as usize).saturating_sub(buf.len());
        buf.reserve(extra.min(64 * 1024 * 1024));
        file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    }

    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }

    let decoded = jpeg_codec::decode_for_thumb_hybrid(&buf, max_size, orientation, primary_info)?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let can_reuse_source_jpeg = matches!(decoded, JpegDecoded::Direct(_))
        && orientation <= 1
        && buf.len() <= MAX_PREENCODED_JPEG_BYTES;
    let thumb = finish_jpeg_decoded(decoded, max_size, orientation)?;
    Ok(GeneratedThumb {
        thumb,
        is_opaque: true,
        preencoded_jpeg: can_reuse_source_jpeg.then_some(buf),
    })
}

enum PngDecoded {
    Rgba {
        width: u32,
        height: u32,
        data: Vec<u8>,
        is_opaque: bool,
    },
    Rgb {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    LumaA {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Luma {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

/// Decodifica PNG de 8 bits en Rust puro usando `zune-png` (inflate + filtros SIMD).
/// Mantiene PNGs opacos en formatos compactos hasta redimensionarlos, evitando una expansión RGBA completa.
/// Devuelve `None` para PNGs de 16 bits o formatos exóticos, activando el fallback seguro con `image`.
fn decode_png_bytes_fast(bytes: &[u8]) -> Option<PngDecoded> {
    use zune_core::bit_depth::BitDepth;
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    use zune_core::result::DecodingResult;
    use zune_png::PngDecoder;

    let options = DecoderOptions::new_fast()
        .set_max_width(MAX_THUMB_IMAGE_DIM as usize)
        .set_max_height(MAX_THUMB_IMAGE_DIM as usize);

    let mut decoder = PngDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;

    // Dejar PNGs de 16 bits o profundidades no estándar al fallback de `image`.
    if decoder.depth() != Some(BitDepth::Eight) {
        return None;
    }

    let (w, h) = decoder.dimensions()?;
    let width = u32::try_from(w).ok()?;
    let height = u32::try_from(h).ok()?;
    if width == 0 || height == 0 || width > MAX_THUMB_IMAGE_DIM || height > MAX_THUMB_IMAGE_DIM {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let cs = decoder.colorspace()?;
    let bytes_per_pixel = match cs {
        ColorSpace::RGBA => 4,
        ColorSpace::RGB => 3,
        ColorSpace::LumaA => 2,
        ColorSpace::Luma => 1,
        _ => 4,
    };
    let decoded_bytes = (pixel_count as u64).checked_mul(bytes_per_pixel)?;
    if decoded_bytes > MAX_THUMB_DECODE_ALLOC_BYTES {
        return None;
    }

    let raw = match decoder.decode().ok()? {
        DecodingResult::U8(v) => v,
        _ => return None,
    };

    match cs {
        ColorSpace::RGBA if raw.len() == pixel_count.checked_mul(4)? => Some(PngDecoded::Rgba {
            width,
            height,
            data: raw,
            is_opaque: false,
        }),
        ColorSpace::RGB if raw.len() == pixel_count.checked_mul(3)? => Some(PngDecoded::Rgb {
            width,
            height,
            data: raw,
        }),
        ColorSpace::LumaA if raw.len() == pixel_count.checked_mul(2)? => Some(PngDecoded::LumaA {
            width,
            height,
            data: raw,
        }),
        ColorSpace::Luma if raw.len() == pixel_count => Some(PngDecoded::Luma {
            width,
            height,
            data: raw,
        }),
        _ => None,
    }
}

fn resize_gray_components_to_thumb(
    src_w: u32,
    src_h: u32,
    data: &[u8],
    max_size: u32,
    orientation: u32,
    has_alpha: bool,
) -> Result<DecodedThumb, String> {
    let channels = if has_alpha { 2usize } else { 1usize };
    let expected_len = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|pixels| pixels.checked_mul(channels))
        .ok_or_else(|| "Desbordamiento de dimensiones PNG.".to_string())?;
    if data.len() != expected_len {
        return Err("Tamaño de buffer PNG en escala de grises inesperado.".to_string());
    }

    let (dst_w, dst_h, small_data) = if src_w <= max_size && src_h <= max_size {
        (src_w, src_h, data.to_vec())
    } else {
        let scale = (max_size as f32 / src_w.max(src_h) as f32).min(1.0);
        let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
        let dst_h = ((src_h as f32 * scale).round() as u32).max(1);
        let pixel_type = if has_alpha {
            PixelType::U8x2
        } else {
            PixelType::U8
        };
        let src_image = ImageRef::new(src_w, src_h, data, pixel_type).map_err(|e| e.to_string())?;
        let mut dst_image = Image::new(dst_w, dst_h, pixel_type);
        let options = thumb_resize_options(src_w, src_h, dst_w, dst_h, !has_alpha);
        THREAD_RESIZER.with(|cell| {
            let mut resizer = cell.borrow_mut();
            resizer
                .resize(&src_image, &mut dst_image, &options)
                .map_err(|e| e.to_string())
        })?;
        (dst_w, dst_h, dst_image.into_vec())
    };

    let rgba_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "Desbordamiento de buffer RGBA PNG.".to_string())?;
    let mut rgba = vec![0u8; rgba_len];
    if has_alpha {
        let (src_px, _) = small_data.as_chunks::<2>();
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            dst[0] = src[0];
            dst[1] = src[0];
            dst[2] = src[0];
            dst[3] = src[1];
        }
    } else {
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (&gray, dst) in small_data.iter().zip(dst_px.iter_mut()) {
            dst[0] = gray;
            dst[1] = gray;
            dst[2] = gray;
            dst[3] = 255;
        }
    }

    if orientation <= 1 {
        return Ok(DecodedThumb::from_rgba_vec(dst_w, dst_h, rgba));
    }
    let oriented = apply_orientation_rgba(
        RgbaImage::from_raw(dst_w, dst_h, rgba)
            .ok_or_else(|| "Error construyendo miniatura RGBA.".to_string())?,
        orientation,
    );
    let (width, height) = oriented.dimensions();
    Ok(DecodedThumb::from_rgba_vec(
        width,
        height,
        oriented.into_raw(),
    ))
}

fn decode_with_image_reader<R: BufRead + Seek>(
    reader: R,
    max_size: u32,
    orientation: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    let mut img_reader = ImageReader::new(reader)
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    img_reader.limits(thumb_decode_limits());
    let img = img_reader.decode().map_err(|e| e.to_string())?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    resize_dyn_to_generated(img, max_size, orientation)
}

fn generate_png_thumb_rgba(
    mut file: File,
    mut buf: Vec<u8>,
    file_len: u64,
    max_size: u32,
    orientation: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if file_len > MAX_PNG_FILE_BYTES {
        return Err("Archivo PNG demasiado grande para miniatura.".to_string());
    }
    if (buf.len() as u64) < file_len {
        let extra = (file_len as usize).saturating_sub(buf.len());
        buf.reserve(extra.min(64 * 1024 * 1024));
        file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }

    if let Some(decoded) = decode_png_bytes_fast(&buf) {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }
        return match decoded {
            PngDecoded::Rgba {
                width,
                height,
                data,
                is_opaque,
            } => {
                let thumb = resize_rgba_slice_to_thumb(
                    width,
                    height,
                    &data,
                    max_size,
                    orientation,
                    is_opaque,
                )?;
                Ok(GeneratedThumb {
                    thumb,
                    is_opaque,
                    preencoded_jpeg: None,
                })
            }
            PngDecoded::Rgb {
                width,
                height,
                data,
            } => {
                let thumb = resize_rgb_slice_to_thumb(width, height, &data, max_size, orientation)?;
                Ok(GeneratedThumb::opaque(thumb))
            }
            PngDecoded::LumaA {
                width,
                height,
                data,
            } => Ok(GeneratedThumb {
                thumb: resize_gray_components_to_thumb(
                    width,
                    height,
                    &data,
                    max_size,
                    orientation,
                    true,
                )?,
                is_opaque: false,
                preencoded_jpeg: None,
            }),
            PngDecoded::Luma {
                width,
                height,
                data,
            } => Ok(GeneratedThumb::opaque(resize_gray_components_to_thumb(
                width,
                height,
                &data,
                max_size,
                orientation,
                false,
            )?)),
        };
    }

    // Fallback seguro con el crate `image` (PNGs de 16 bits o variantes exóticas), reutilizando `buf` en RAM.
    decode_with_image_reader(Cursor::new(buf), max_size, orientation, cancel)
}

fn generate_image_thumb_rgba(
    source: &Path,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let mut file = File::open(source).map_err(|e| e.to_string())?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len == 0 {
        return Err("Archivo de imagen vacío.".to_string());
    }

    // Ruta 1: extensión JPEG -> leer solo cabecera (<= 128 KB) sin inicializar a cero para intentar IFD1 primero.
    if is_jpeg_ext(source) {
        let head_cap = (file_len as usize).min(JPEG_HEADER_READ_BYTES);
        let mut head = Vec::with_capacity(head_cap);
        file.by_ref()
            .take(head_cap as u64)
            .read_to_end(&mut head)
            .map_err(|e| e.to_string())?;
        if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
            return generate_jpeg_thumb_rgba(file, head, file_len, max_size, cancel);
        }
        if head.starts_with(&PNG_MAGIC) {
            let orientation = read_exif_orientation(&head);
            return generate_png_thumb_rgba(file, head, file_len, max_size, orientation, cancel);
        }
        let orientation = read_exif_orientation(&head);
        if (head.len() as u64) >= file_len {
            return decode_with_image_reader(Cursor::new(head), max_size, orientation, cancel);
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        return decode_with_image_reader(
            BufReader::with_capacity(64 * 1024, file),
            max_size,
            orientation,
            cancel,
        );
    }

    // Ruta 2: extensión PNG (<= 128 MB) -> 1 sola reserva exacta y 1 lectura sin realocar.
    if is_png_ext(source) && file_len <= MAX_PNG_FILE_BYTES {
        let mut buf = Vec::with_capacity(file_len as usize);
        file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }
        if buf.starts_with(&PNG_MAGIC) {
            let orientation = read_exif_orientation(&buf);
            return generate_png_thumb_rgba(file, buf, file_len, max_size, orientation, cancel);
        }
        if buf.len() >= 3 && buf[0] == 0xFF && buf[1] == 0xD8 && buf[2] == 0xFF {
            return generate_jpeg_thumb_rgba(file, buf, file_len, max_size, cancel);
        }
        let orientation = read_exif_orientation(&buf);
        return decode_with_image_reader(Cursor::new(buf), max_size, orientation, cancel);
    }

    // Ruta 3: archivos pequeños (<= 128 KB) -> 1 lectura completa a RAM, 0 `seek(0)` y 0 `BufReader`.
    if file_len <= JPEG_HEADER_READ_BYTES as u64 {
        let mut buf = Vec::with_capacity(file_len as usize);
        file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() >= 3 && buf[0] == 0xFF && buf[1] == 0xD8 && buf[2] == 0xFF {
            return generate_jpeg_thumb_rgba(file, buf, file_len, max_size, cancel);
        }
        if buf.starts_with(&PNG_MAGIC) {
            let orientation = read_exif_orientation(&buf);
            return generate_png_thumb_rgba(file, buf, file_len, max_size, orientation, cancel);
        }
        let orientation = if is_no_exif_path(source) {
            1
        } else {
            read_exif_orientation(&buf)
        };
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }
        return decode_with_image_reader(Cursor::new(buf), max_size, orientation, cancel);
    }

    // Ruta 4: WebP/GIF/BMP/TIFF/ICO > 128 KB -> `fill_buf()` inspecciona cabecera sin avanzar el cursor;
    // `ImageReader` consume esos mismos bytes en RAM sin `seek(0)` ni doble lectura (GIF animado solo lee frame 0).
    let buf_cap = if is_no_exif_path(source) {
        64 * 1024
    } else {
        JPEG_HEADER_READ_BYTES
    };
    let mut reader = BufReader::with_capacity(buf_cap, file);
    let (is_jpeg, is_png, orientation) = {
        let peek = reader.fill_buf().map_err(|e| e.to_string())?;
        let is_jpeg = peek.len() >= 3 && peek[0] == 0xFF && peek[1] == 0xD8 && peek[2] == 0xFF;
        let is_png = !is_jpeg && peek.starts_with(&PNG_MAGIC);
        let orientation = if is_jpeg || is_png || is_no_exif_path(source) {
            1
        } else {
            read_exif_orientation(peek)
        };
        (is_jpeg, is_png, orientation)
    };

    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }

    if is_jpeg || is_png {
        let head = reader.buffer().to_vec();
        let consumed = head.len();
        reader.consume(consumed);
        let file = reader.into_inner();
        if is_jpeg {
            return generate_jpeg_thumb_rgba(file, head, file_len, max_size, cancel);
        }
        let png_orientation = read_exif_orientation(&head);
        return generate_png_thumb_rgba(file, head, file_len, max_size, png_orientation, cancel);
    }

    decode_with_image_reader(reader, max_size, orientation, cancel)
}

fn generate_svg_thumb_rgba(
    source: &Path,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let meta = fs::metadata(source).map_err(|e| e.to_string())?;
    if meta.len() > MAX_SVG_FILE_BYTES {
        return Err("Archivo SVG demasiado grande para miniatura.".to_string());
    }
    let data = fs::read(source).map_err(|e| e.to_string())?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let opt = svg_usvg_options();
    let tree =
        resvg::usvg::Tree::from_data(&data, &opt).map_err(|e| format!("SVG inválido: {e}"))?;
    let size = tree.size();
    let src_w = size.width().max(1.0);
    let src_h = size.height().max(1.0);

    let scale = max_size as f32 / src_w.max(src_h);
    let out_w = ((src_w * scale).round() as u32).clamp(1, max_size);
    let out_h = ((src_h * scale).round() as u32).clamp(1, max_size);

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| "No se pudo reservar miniatura SVG.".to_string())?;
    let transform =
        resvg::tiny_skia::Transform::from_scale(out_w as f32 / src_w, out_h as f32 / src_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Compone alfa premultiplicado sobre #1d1d22 directo en RGBA8 (resultado 100% opaco)
    let raw = pixmap.data();
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(out_w, out_h);
    let dst = pixels.make_mut_bytes();
    let (src_px, _) = raw.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (src, out) in src_px.iter().zip(dst_px.iter_mut()) {
        let inv_a = 255u32.saturating_sub(src[3] as u32);
        out[0] = (src[0] as u32 + (29 * inv_a + 127) / 255).min(255) as u8;
        out[1] = (src[1] as u32 + (29 * inv_a + 127) / 255).min(255) as u8;
        out[2] = (src[2] as u32 + (34 * inv_a + 127) / 255).min(255) as u8;
        out[3] = 255;
    }

    Ok(GeneratedThumb::opaque(DecodedThumb {
        width: out_w,
        height: out_h,
        pixels,
    }))
}

fn generate_raw_embedded_rgba(
    source: &Path,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let (jpeg_data, orientation) = extract_raw_thumb_jpeg(source, max_size)?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let decoded = jpeg_codec::decode_for_thumb_hybrid(&jpeg_data, max_size, orientation, None)?;
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    let can_reuse_jpeg = matches!(decoded, JpegDecoded::Direct(_))
        && orientation <= 1
        && jpeg_data.len() <= MAX_PREENCODED_JPEG_BYTES;
    let thumb = finish_jpeg_decoded(decoded, max_size, orientation)?;
    Ok(GeneratedThumb {
        thumb,
        is_opaque: true,
        preencoded_jpeg: can_reuse_jpeg.then_some(jpeg_data),
    })
}

/// Parsea una salida raw PAM (`P7`) de FFmpeg directo a `DecodedThumb` sin recomprimir a MJPEG.
pub(super) fn decode_pam_bytes_to_rgba(bytes: &[u8]) -> Option<DecodedThumb> {
    if !bytes.starts_with(b"P7") {
        return None;
    }
    let mut pos = 0usize;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut depth: Option<u32> = None;
    let mut maxval: Option<u32> = None;
    let mut found_endhdr = false;

    while pos < bytes.len() {
        let rel_nl = bytes[pos..].iter().position(|&b| b == b'\n')?;
        let line_end = pos + rel_nl;
        let line = std::str::from_utf8(&bytes[pos..line_end]).ok()?.trim();
        pos = line_end + 1;

        if line == "ENDHDR" {
            found_endhdr = true;
            break;
        }
        if line.is_empty() || line == "P7" || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_ascii_whitespace();
        let key = parts.next()?;
        let val = parts.next();
        match key {
            "WIDTH" => width = val.and_then(|v| v.parse::<u32>().ok()),
            "HEIGHT" => height = val.and_then(|v| v.parse::<u32>().ok()),
            "DEPTH" => depth = val.and_then(|v| v.parse::<u32>().ok()),
            "MAXVAL" => maxval = val.and_then(|v| v.parse::<u32>().ok()),
            _ => {}
        }
    }

    if !found_endhdr || maxval != Some(255) {
        return None;
    }
    let w = width?;
    let h = height?;
    let d = depth?;
    if w == 0 || h == 0 || w > MAX_THUMB_IMAGE_DIM || h > MAX_THUMB_IMAGE_DIM {
        return None;
    }
    let expected_len = (w as usize)
        .checked_mul(h as usize)?
        .checked_mul(d as usize)?;
    if expected_len as u64 > MAX_THUMB_DECODE_ALLOC_BYTES {
        return None;
    }
    let payload = bytes.get(pos..pos.checked_add(expected_len)?)?;
    match d {
        4 => Some(DecodedThumb::from_rgba_slice(w, h, payload)),
        3 => Some(DecodedThumb::from_rgb_slice(w, h, payload)),
        _ => None,
    }
}

enum FfmpegEvent {
    Output(Vec<u8>),
    CancelCheck,
}

fn run_ffmpeg_with_timeout(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    cancel: Option<&ThumbCancelToken>,
) -> Result<Vec<u8>, String> {
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static FFMPEG_MISSING: AtomicBool = AtomicBool::new(false);
    if FFMPEG_MISSING.load(Ordering::Relaxed) {
        return Err("FFmpeg no está instalado en el sistema.".to_string());
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }

    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                FFMPEG_MISSING.store(true, Ordering::Relaxed);
            }
            return Err(format!("FFmpeg no disponible: {e}"));
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("No se pudo capturar stdout de FFmpeg.".to_string());
    };

    let (ev_tx, ev_rx) = mpsc::channel::<FfmpegEvent>();

    // Registro reactivo en la ventana de viewport: si el usuario hace scroll o cambia de vista,
    // `ev_rx` se despierta al instante (0 ms de polling) para abortar FFmpeg de inmediato.
    let has_reactive_cancel = if let Some(tok) = cancel {
        let tx_cancel = ev_tx.clone();
        tok.register_cancel_listener(Box::new(move || {
            tx_cancel.send(FfmpegEvent::CancelCheck).is_ok()
        }))
    } else {
        false
    };

    let tx_out = ev_tx;
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(256 * 1024);
        let mut limited = stdout.take(16 * 1024 * 1024);
        let _ = limited.read_to_end(&mut buf);
        let _ = tx_out.send(FfmpegEvent::Output(buf));
    });

    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            return Err("stale".to_string());
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            return Err("Tiempo de espera agotado en FFmpeg.".to_string());
        };
        // Si no hay listener reactivo ligado a viewport (token solo por generación), usar tope de 250 ms.
        let wait_slice = if cancel.is_some() && !has_reactive_cancel {
            rem.min(Duration::from_millis(250))
        } else {
            rem
        };

        match ev_rx.recv_timeout(wait_slice) {
            Ok(FfmpegEvent::Output(bytes)) => {
                let status = child.wait();
                let _ = reader_handle.join();
                if let Ok(st) = status
                    && st.success()
                    && !bytes.is_empty()
                {
                    return Ok(bytes);
                }
                return Err("FFmpeg no pudo extraer un fotograma.".to_string());
            }
            Ok(FfmpegEvent::CancelCheck) => {
                // Reevaluará `cancel.is_cancelled()` al inicio de la siguiente iteración.
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    return Err("Tiempo de espera agotado en FFmpeg.".to_string());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return Err("Error esperando salida de FFmpeg.".to_string());
            }
        }
    }
}

/// Construye los argumentos de FFmpeg para extraer 1 fotograma raw PAM (RGB24).
/// - `keyframe_only = true`: usa `-probesize`/`-analyzeduration` acotados + `-skip_frame nokey -noaccurate_seek`.
/// - `keyframe_only = false`: fallback de compatibilidad con probing completo para videos con 1 solo keyframe o intra-refresh.
fn build_ffmpeg_thumb_args(
    source: &Path,
    scale_filter: &str,
    timestamp: Option<&str>,
    keyframe_only: bool,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::with_capacity(34);
    args.push("-loglevel".into());
    args.push("error".into());
    args.push("-nostdin".into());
    args.push("-threads".into());
    args.push("1".into());
    if keyframe_only {
        args.push("-probesize".into());
        args.push("65536".into());
        args.push("-analyzeduration".into());
        args.push("150000".into());
        args.push("-skip_frame".into());
        args.push("nokey".into());
        args.push("-noaccurate_seek".into());
    }
    if let Some(ts) = timestamp {
        args.push("-ss".into());
        args.push(ts.into());
    }
    args.push("-i".into());
    args.push(source.as_os_str().to_os_string());
    for arg in [
        "-an",
        "-sn",
        "-dn",
        "-threads",
        "1",
        "-frames:v",
        "1",
        "-vf",
        scale_filter,
        "-f",
        "image2pipe",
        "-vcodec",
        "pam",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ] {
        args.push(arg.into());
    }
    args
}

/// Extrae un único fotograma en formato raw PAM (RGB24 sin re-encode MJPEG) por stdout (`image2pipe`).
/// Intenta en orden:
/// 1) keyframe rápido en `00:00:01` (evita pantallas negras iniciales),
/// 2) keyframe rápido en `00:00:00` (videos cortos < 1 s con keyframe en t=0),
/// 3) decodificación directa desde el inicio sin `-skip_frame nokey` (videos intra-refresh o sin marca de keyframe).
fn generate_ffmpeg_rgba(
    source: &Path,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    let scale_filter = format!(
        "scale={0}:{0}:force_original_aspect_ratio=decrease:flags=fast_bilinear",
        max_size
    );

    const ATTEMPTS: [(Option<&str>, bool); 3] = [
        (Some("00:00:01"), true),
        (Some("00:00:00"), true),
        (None, false),
    ];

    for (timestamp, keyframe_only) in ATTEMPTS {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err("stale".to_string());
        }
        let mut cmd = std::process::Command::new("ffmpeg");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }

        cmd.args(build_ffmpeg_thumb_args(
            source,
            &scale_filter,
            timestamp,
            keyframe_only,
        ));

        match run_ffmpeg_with_timeout(cmd, std::time::Duration::from_secs(12), cancel) {
            Ok(bytes) => {
                if let Some(thumb) = decode_pam_bytes_to_rgba(&bytes) {
                    return Ok(GeneratedThumb::opaque(thumb));
                }
            }
            Err(e)
                if e == "stale"
                    || e.contains("no está instalado")
                    || e.contains("no disponible") =>
            {
                return Err(e);
            }
            Err(_) => {}
        }
    }

    Err("FFmpeg no pudo extraer un fotograma.".to_string())
}

/// Clasifica si el archivo pertenece al carril lento aislado (videos o formatos exclusivos de Shell).
#[inline]
pub(super) fn is_slow_media_lane(source: &Path, media_type: &str) -> bool {
    media_type != "image" || is_shell_only_path(source)
}

pub(super) fn generate_thumb_rgba_sync(
    source: &Path,
    media_type: &str,
    max_size: u32,
    cancel: Option<&ThumbCancelToken>,
) -> Result<GeneratedThumb, String> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err("stale".to_string());
    }
    if media_type == "image" {
        if is_svg_path(source) {
            return generate_svg_thumb_rgba(source, max_size, cancel);
        }

        if is_raw_path(source) {
            match generate_raw_embedded_rgba(source, max_size, cancel) {
                Ok(t) => return Ok(t),
                Err(e) if e == "stale" => return Err(e),
                Err(_raw_err) => {
                    #[cfg(target_os = "windows")]
                    {
                        return crate::win_shell::generate_thumb(source, max_size, cancel.cloned())
                            .map(GeneratedThumb::maybe_alpha);
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        return Err(_raw_err);
                    }
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            if is_shell_only_path(source) || crate::scanner::is_cloud_placeholder_file(source) {
                crate::win_shell::generate_thumb(source, max_size, cancel.cloned())
                    .map(GeneratedThumb::maybe_alpha)
            } else {
                // Ruta nativa directa en Rust para JPEG/PNG/WebP/GIF/BMP/TIFF/ICO:
                // evita el cuello de botella de los 4 hilos COM STA de Windows Shell y la
                // doble decodificación cuando Shell devuelve miniaturas capadas en 256 px.
                match generate_image_thumb_rgba(source, max_size, cancel) {
                    Ok(t) => Ok(t),
                    Err(e) if e == "stale" => Err(e),
                    Err(_) => crate::win_shell::generate_thumb(source, max_size, cancel.cloned())
                        .map(GeneratedThumb::maybe_alpha),
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            generate_image_thumb_rgba(source, max_size, cancel)
        }
    } else {
        #[cfg(target_os = "windows")]
        {
            // Fast-path sin bloqueo: consulta primero la caché del Explorador de Windows (`SIIGBF_INCACHEONLY`).
            // Si hay hit con resolución suficiente, evita el coste de `CreateProcessW` + apertura de contenedor en FFmpeg.
            let min_usable_side = (max_size / 2).clamp(128, 256);
            match crate::win_shell::generate_thumb_cache_only(source, max_size, cancel.cloned()) {
                Ok(t) if t.width.max(t.height) >= min_usable_side => {
                    return Ok(GeneratedThumb::opaque(t));
                }
                Err(e) if e == "stale" => return Err(e),
                _ => {}
            }

            // En miss de caché del Explorador, ejecuta la cadena rápida de 3 intentos de FFmpeg
            // y deja la extracción completa de Shell únicamente como último fallback.
            match generate_ffmpeg_rgba(source, max_size, cancel) {
                Ok(t) => Ok(t),
                Err(e) if e == "stale" => Err(e),
                Err(_) => crate::win_shell::generate_thumb(source, max_size, cancel.cloned())
                    .map(GeneratedThumb::opaque),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            generate_ffmpeg_rgba(source, max_size, cancel)
        }
    }
}

/// Codifica RGBA8 a JPEG para la caché L2 delegando en el módulo encapsulado `jpeg_codec`.
pub(super) fn encode_rgba_to_jpg_sync(thumb: &DecodedThumb, is_opaque: bool) -> Option<Vec<u8>> {
    jpeg_codec::encode_thumb_to_jpeg(thumb, is_opaque)
}

/// Decodifica bytes JPEG de caché L2 directo a RGBA8 en 1 sola pasada SIMD (`zune-jpeg`).
pub(super) fn decode_jpeg_bytes_to_rgba(bytes: &[u8]) -> Option<DecodedThumb> {
    jpeg_codec::decode_to_thumb_rgba_direct(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn decode_pam_bytes_to_rgba_parses_rgba_and_rgb_payloads() {
        let mut pam4 =
            b"P7\nWIDTH 2\nHEIGHT 2\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n".to_vec();
        pam4.extend_from_slice(&[
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ]);
        let thumb4 = decode_pam_bytes_to_rgba(&pam4).expect("parse PAM RGBA");
        assert_eq!((thumb4.width, thumb4.height), (2, 2));
        assert_eq!(&thumb4.as_rgba_bytes()[0..4], &[10, 20, 30, 255]);

        let mut pam3 =
            b"P7\nWIDTH 2\nHEIGHT 1\nDEPTH 3\nMAXVAL 255\nTUPLTYPE RGB\nENDHDR\n".to_vec();
        pam3.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let thumb3 = decode_pam_bytes_to_rgba(&pam3).expect("parse PAM RGB");
        assert_eq!((thumb3.width, thumb3.height), (2, 1));
        assert_eq!(thumb3.as_rgba_bytes(), &[1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn ffmpeg_args_include_fast_keyframe_and_compatible_fallback_without_skip_frame() {
        let fast = build_ffmpeg_thumb_args(
            Path::new("clip.mp4"),
            "scale=400:400:force_original_aspect_ratio=decrease:flags=fast_bilinear",
            Some("00:00:01"),
            true,
        );
        let fast_s: Vec<String> = fast
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(fast_s.contains(&"-probesize".to_string()));
        assert!(fast_s.contains(&"-analyzeduration".to_string()));
        assert!(fast_s.contains(&"-skip_frame".to_string()));
        assert!(fast_s.contains(&"nokey".to_string()));
        assert!(fast_s.contains(&"-noaccurate_seek".to_string()));
        assert!(fast_s.contains(&"-ss".to_string()));
        assert!(fast_s.contains(&"pam".to_string()));
        assert!(fast_s.contains(&"rgb24".to_string()));

        let fallback = build_ffmpeg_thumb_args(
            Path::new("clip.mp4"),
            "scale=400:400:force_original_aspect_ratio=decrease:flags=fast_bilinear",
            None,
            false,
        );
        let fb_s: Vec<String> = fallback
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(!fb_s.contains(&"-probesize".to_string()));
        assert!(!fb_s.contains(&"-skip_frame".to_string()));
        assert!(!fb_s.contains(&"-ss".to_string()));
        assert!(fb_s.contains(&"-an".to_string()));
        assert!(fb_s.contains(&"-threads".to_string()));
        assert!(fb_s.contains(&"pam".to_string()));
        assert!(fb_s.contains(&"rgb24".to_string()));
    }

    #[test]
    fn jpeg_with_ifd1_exif_thumbnail_decodes_fast_without_full_decode() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "azuramedia_test_ifd1_{}_{}.jpg",
            std::process::id(),
            id
        ));

        // Imagen principal verde (800x600) y miniatura EXIF IFD1 azul (320x240, misma relación 4:3)
        let mut main_jpg = Vec::new();
        let mut main_rgb = vec![0u8; 800 * 600 * 3];
        for px in main_rgb.chunks_exact_mut(3) {
            px[1] = 220;
        }
        jpeg_encoder::Encoder::new(&mut main_jpg, 70)
            .encode(&main_rgb, 800, 600, jpeg_encoder::ColorType::Rgb)
            .unwrap();

        let mut thumb_jpg = Vec::new();
        let mut thumb_rgb = vec![0u8; 320 * 240 * 3];
        for px in thumb_rgb.chunks_exact_mut(3) {
            px[2] = 230;
        }
        jpeg_encoder::Encoder::new(&mut thumb_jpg, 75)
            .encode(&thumb_rgb, 320, 240, jpeg_encoder::ColorType::Rgb)
            .unwrap();

        // Construir bloque APP1 EXIF con IFD0 (Orientation=1) + IFD1 (JPEGInterchangeFormat + Length)
        // Cabecera TIFF (8 bytes) + IFD0 (2 + 12 + 4 = 18 bytes -> off 26) + IFD1 (2 + 24 + 4 = 30 bytes -> off 56)
        let thumb_off: u32 = 56;
        let thumb_len: u32 = thumb_jpg.len() as u32;
        let mut tiff = Vec::with_capacity(56 + thumb_jpg.len());
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 1 entry (Orientation = 1), next IFD = 26
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes()); // next IFD (IFD1)
        // IFD1 at 26: 2 entries (0x0201 offset, 0x0202 length), next IFD = 0
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0x0201u16.to_le_bytes()); // JPEGInterchangeFormat
        tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&thumb_off.to_le_bytes());
        tiff.extend_from_slice(&0x0202u16.to_le_bytes()); // JPEGInterchangeFormatLength
        tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&thumb_len.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), thumb_off as usize);
        tiff.extend_from_slice(&thumb_jpg);

        let mut exif_payload = Vec::with_capacity(6 + tiff.len());
        exif_payload.extend_from_slice(b"Exif\0\0");
        exif_payload.extend_from_slice(&tiff);
        let app1_len = (exif_payload.len() + 2) as u16;

        let mut combined = Vec::with_capacity(main_jpg.len() + exif_payload.len() + 4);
        combined.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        combined.extend_from_slice(&app1_len.to_be_bytes());
        combined.extend_from_slice(&exif_payload);
        combined.extend_from_slice(&main_jpg[2..]);
        fs::write(&path, &combined).unwrap();

        // Para max_size=400 (min_acceptable=300), debe usar la miniatura IFD1 azul (320x240)
        // y reutilizar sus bytes JPEG sin recomprimir (`preencoded_jpeg.is_some()`).
        let g_fast = generate_image_thumb_rgba(&path, 400, None).expect("decode via IFD1");
        assert!(g_fast.is_opaque);
        assert_eq!(
            g_fast.preencoded_jpeg.as_deref(),
            Some(thumb_jpg.as_slice())
        );
        let t_fast = g_fast.thumb;
        assert_eq!((t_fast.width, t_fast.height), (320, 240));
        let p = &t_fast.as_rgba_bytes()[0..4];
        assert!(
            p[2] > 180 && p[1] < 60,
            "debe venir de IFD1 azul, obtenido {:?}",
            p
        );

        // Para max_size=600 (min_acceptable=450 > 320), debe descartar IFD1 y decodificar la principal verde
        let g_main = generate_image_thumb_rgba(&path, 600, None).expect("decode main image");
        assert!(g_main.is_opaque);
        assert!(g_main.preencoded_jpeg.is_none());
        let t_main = g_main.thumb;
        assert_eq!((t_main.width, t_main.height), (600, 450));
        let pm = &t_main.as_rgba_bytes()[0..4];
        assert!(
            pm[1] > 180 && pm[2] < 60,
            "debe venir de imagen principal verde, obtenido {:?}",
            pm
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn zune_png_decodes_opaque_and_transparent_and_falls_back_on_16bit() {
        use image::ImageEncoder;
        use image::codecs::png::PngEncoder;

        // 1) PNG opaco RGB8 -> zune-png debe mantenerse en RGB8 (sin expandir a 4 canales)
        let mut rgb_png = Vec::new();
        let rgb_img = RgbImage::from_pixel(16, 12, image::Rgb([30, 140, 210]));
        PngEncoder::new(&mut rgb_png)
            .write_image(rgb_img.as_raw(), 16, 12, image::ExtendedColorType::Rgb8)
            .unwrap();
        match decode_png_bytes_fast(&rgb_png).expect("zune-png RGB8") {
            PngDecoded::Rgb {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (16, 12));
                assert_eq!(&data[0..3], &[30, 140, 210]);
            }
            _ => panic!("esperado PngDecoded::Rgb para PNG RGB8 opaco"),
        }

        // 2) PNG con canal alfa RGBA8 -> preserva transparencia exacta (`is_opaque == false`)
        let mut rgba_png = Vec::new();
        let mut rgba_img = RgbaImage::from_pixel(8, 8, image::Rgba([200, 50, 90, 128]));
        rgba_img.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        PngEncoder::new(&mut rgba_png)
            .write_image(rgba_img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8)
            .unwrap();
        match decode_png_bytes_fast(&rgba_png).expect("zune-png RGBA8") {
            PngDecoded::Rgba {
                width,
                height,
                data,
                is_opaque,
            } => {
                assert_eq!((width, height), (8, 8));
                assert!(!is_opaque);
                assert_eq!(&data[0..4], &[0, 0, 0, 0]);
                assert_eq!(&data[4..8], &[200, 50, 90, 128]);
            }
            _ => panic!("esperado PngDecoded::Rgba para PNG con alfa"),
        }

        // 3) PNG gris y gris-alfa conservan sus canales compactos hasta después del redimensionado.
        let gray_width = 1024;
        let gray_height = 512;
        let mut gray_png = Vec::new();
        let gray_data = vec![42u8; gray_width * gray_height];
        PngEncoder::new(&mut gray_png)
            .write_image(
                &gray_data,
                gray_width as u32,
                gray_height as u32,
                image::ExtendedColorType::L8,
            )
            .unwrap();
        match decode_png_bytes_fast(&gray_png).expect("zune-png gris") {
            PngDecoded::Luma {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (gray_width as u32, gray_height as u32));
                assert_eq!(data.len(), gray_width * gray_height);
                let thumb =
                    resize_gray_components_to_thumb(width, height, &data, 256, 1, false).unwrap();
                assert_eq!((thumb.width, thumb.height), (256, 128));
                assert_eq!(&thumb.as_rgba_bytes()[0..4], &[42, 42, 42, 255]);
            }
            _ => panic!("esperado PngDecoded::Luma para PNG gris"),
        }

        let mut gray_alpha_png = Vec::new();
        let gray_alpha_data = [64u8, 128].repeat(gray_width * gray_height);
        PngEncoder::new(&mut gray_alpha_png)
            .write_image(
                &gray_alpha_data,
                gray_width as u32,
                gray_height as u32,
                image::ExtendedColorType::La8,
            )
            .unwrap();
        match decode_png_bytes_fast(&gray_alpha_png).expect("zune-png gris-alfa") {
            PngDecoded::LumaA {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (gray_width as u32, gray_height as u32));
                assert_eq!(data.len(), gray_width * gray_height * 2);
                let thumb =
                    resize_gray_components_to_thumb(width, height, &data, 256, 1, true).unwrap();
                assert_eq!((thumb.width, thumb.height), (256, 128));
                assert_eq!(&thumb.as_rgba_bytes()[0..4], &[64, 64, 64, 128]);
            }
            _ => panic!("esperado PngDecoded::LumaA para PNG gris-alfa"),
        }

        // 4) PNG 16-bit -> zune-png fast-path devuelve None y `generate_image_thumb_rgba` cae al fallback `image`
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path16 = std::env::temp_dir().join(format!(
            "azuramedia_test_png16_{}_{}.png",
            std::process::id(),
            id
        ));
        let mut png16_bytes = Vec::new();
        let px16: Vec<u16> = vec![65535, 0, 32768].repeat(16 * 16);
        let raw16: Vec<u8> = px16.iter().flat_map(|v| v.to_be_bytes()).collect();
        PngEncoder::new(&mut png16_bytes)
            .write_image(&raw16, 16, 16, image::ExtendedColorType::Rgb16)
            .unwrap();
        assert!(
            decode_png_bytes_fast(&png16_bytes).is_none(),
            "PNG 16-bit debe delegarse al fallback seguro de `image`"
        );
        fs::write(&path16, &png16_bytes).unwrap();
        let gen16 = generate_image_thumb_rgba(&path16, 300, None).expect("fallback image PNG16");
        assert!(gen16.is_opaque);
        let thumb16 = gen16.thumb;
        assert_eq!((thumb16.width, thumb16.height), (16, 16));
        assert_eq!(thumb16.as_rgba_bytes()[0], 255);
        assert_eq!(thumb16.as_rgba_bytes()[3], 255);
        let _ = fs::remove_file(&path16);
    }
}

use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::io::Cursor;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use super::DecodedThumb;

pub(super) const MAX_JPEG_DIM: u32 = 32_768;
pub(super) const MAX_JPEG_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
/// Umbral a partir del cual se usa escalado IDCT (1/2–1/8) con `jpeg-decoder`
/// para evitar picos de RAM y CPU decodificando fotos enormes (12 MP+).
pub(super) const LARGE_JPEG_PIXELS_THRESHOLD: u64 = 12_000_000;
const CACHE_JPEG_QUALITY: u8 = 78;

/// Dimensiones leídas únicamente de la cabecera SOF del JPEG (sin decodificar píxeles).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct JpegInfo {
    pub width: u32,
    pub height: u32,
}

/// Píxeles decodificados por el backend JPEG listos para redimensionado SIMD o entrega directa.
pub(super) enum JpegDecoded {
    /// Decodificación directa en RGBA8 (1 pasada SIMD con `zune-jpeg`).
    Rgba { width: u32, height: u32, data: Vec<u8> },
    /// Salida RGB8 (p. ej. `jpeg-decoder` con IDCT escalado 1/2–1/8 o fallback CMYK).
    Rgb { width: u32, height: u32, data: Vec<u8> },
}

// ---------------------------------------------------------------------------
// Punto de encapsulación del codec JPEG (100% Rust puro por defecto).
// Para conectar `#[cfg(feature = "turbojpeg")]` (con `require-simd`) en el futuro,
// solo hace falta sustituir las implementaciones internas de este módulo sin
// modificar L2, L3, RAW ni el encoder de caché.
// ---------------------------------------------------------------------------

#[inline]
fn validate_dims(width: u32, height: u32, bytes_per_pixel: u64) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_JPEG_DIM || height > MAX_JPEG_DIM {
        return Err("Dimensiones JPEG inválidas o excesivas.".to_string());
    }
    let total = (width as u64)
        .checked_mul(height as u64)
        .and_then(|px| px.checked_mul(bytes_per_pixel))
        .ok_or_else(|| "Desbordamiento de dimensiones JPEG.".to_string())?;
    if total > MAX_JPEG_DECODE_ALLOC_BYTES {
        return Err("JPEG supera el límite de memoria para miniatura.".to_string());
    }
    Ok(())
}

/// Lee únicamente las dimensiones de cabecera del JPEG sin decodificar píxeles.
pub(super) fn read_info(bytes: &[u8]) -> Result<JpegInfo, String> {
    let options = DecoderOptions::new_fast()
        .set_max_width(MAX_JPEG_DIM as usize)
        .set_max_height(MAX_JPEG_DIM as usize);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|e| format!("Cabecera JPEG inválida: {e:?}"))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| "JPEG sin dimensiones en cabecera.".to_string())?;
    let width = w as u32;
    let height = h as u32;
    if width == 0 || height == 0 || width > MAX_JPEG_DIM || height > MAX_JPEG_DIM {
        return Err("Dimensiones JPEG fuera de rango.".to_string());
    }
    Ok(JpegInfo { width, height })
}

/// Decodifica un JPEG pequeño/cacheado (L2 o miniatura EXIF) **directamente a `SharedPixelBuffer<Rgba8Pixel>`**
/// en una sola pasada SIMD y con una sola asignación, usando `zune-jpeg` (`ColorSpace::RGBA`).
pub(super) fn decode_to_thumb_rgba_direct(bytes: &[u8]) -> Result<DecodedThumb, String> {
    if bytes.is_empty() {
        return Err("JPEG vacío.".to_string());
    }

    let options = DecoderOptions::new_fast()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_JPEG_DIM as usize)
        .set_max_height(MAX_JPEG_DIM as usize);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    if decoder.decode_headers().is_ok()
        && let Some((w, h)) = decoder.dimensions()
    {
        let width = w as u32;
        let height = h as u32;
        validate_dims(width, height, 4)?;
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        if decoder.decode_into(pixels.make_mut_bytes()).is_ok() {
            return Ok(DecodedThumb {
                width,
                height,
                pixels,
            });
        }
    }

    // Fallback seguro con `jpeg-decoder` para variantes exóticas (p. ej. CMYK/YCCK).
    match decode_with_jpeg_decoder(bytes, None)? {
        JpegDecoded::Rgba {
            width,
            height,
            data,
        } => Ok(DecodedThumb::from_rgba_slice(width, height, &data)),
        JpegDecoded::Rgb {
            width,
            height,
            data,
        } => Ok(DecodedThumb::from_rgb_slice(width, height, &data)),
    }
}

/// Decodificación híbrida L3 para JPEG en Rust puro:
/// - Lee cabecera (`read_info()`) antes de asignar memoria de píxeles.
/// - Si supera 12 MP y es mucho mayor que `max_size`, usa `jpeg-decoder` con escalado IDCT (1/2–1/8).
/// - En JPEGs pequeños/medianos, decodifica directo con `zune-jpeg` a `RGBA8` SIMD.
pub(super) fn decode_for_thumb_hybrid(
    bytes: &[u8],
    max_size: u32,
) -> Result<JpegDecoded, String> {
    if bytes.is_empty() {
        return Err("JPEG vacío.".to_string());
    }

    let info = read_info(bytes)?;
    let pixel_count = (info.width as u64).saturating_mul(info.height as u64);
    let long_side = info.width.max(info.height);

    // Ruta 1: JPEGs grandes (> 12 MP) -> IDCT escalado 1/2..1/8 con `jpeg-decoder`
    if pixel_count > LARGE_JPEG_PIXELS_THRESHOLD && long_side > max_size.saturating_mul(2) {
        let scale = (max_size as f32 / long_side as f32).min(1.0);
        let req_w = ((info.width as f32 * scale).ceil() as u32).clamp(1, u16::MAX as u32) as u16;
        let req_h = ((info.height as f32 * scale).ceil() as u32).clamp(1, u16::MAX as u32) as u16;
        if let Ok(scaled) = decode_with_jpeg_decoder(bytes, Some((req_w, req_h))) {
            return Ok(scaled);
        }
    }

    // Ruta 2: JPEGs pequeños/medianos -> `zune-jpeg` directo a RGBA8 con SIMD
    validate_dims(info.width, info.height, 4)?;
    let options = DecoderOptions::new_fast()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_JPEG_DIM as usize)
        .set_max_height(MAX_JPEG_DIM as usize);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    if let Ok(data) = decoder.decode()
        && let Some((w, h)) = decoder.dimensions()
    {
        let width = w as u32;
        let height = h as u32;
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if data.len() == expected {
            return Ok(JpegDecoded::Rgba {
                width,
                height,
                data,
            });
        }
    }

    // Fallback seguro para JPEGs CMYK/YCCK o progresivos no estándar
    decode_with_jpeg_decoder(bytes, None)
}

fn decode_with_jpeg_decoder(
    bytes: &[u8],
    scale_target: Option<(u16, u16)>,
) -> Result<JpegDecoded, String> {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    decoder
        .read_info()
        .map_err(|e| format!("Error leyendo cabecera JPEG: {e}"))?;
    let pre_info = decoder
        .info()
        .ok_or_else(|| "Sin metadatos JPEG.".to_string())?;
    let orig_w = pre_info.width as u32;
    let orig_h = pre_info.height as u32;
    if orig_w == 0 || orig_h == 0 || orig_w > MAX_JPEG_DIM || orig_h > MAX_JPEG_DIM {
        return Err("Dimensiones JPEG fuera de rango.".to_string());
    }

    let (eff_w, eff_h) = if let Some((rw, rh)) = scale_target {
        let (sw, sh) = decoder
            .scale(rw, rh)
            .map_err(|e| format!("Error configurando escalado IDCT: {e}"))?;
        (sw as u32, sh as u32)
    } else {
        (orig_w, orig_h)
    };
    validate_dims(eff_w, eff_h, 4)?;

    let raw = decoder
        .decode()
        .map_err(|e| format!("Error decodificando JPEG: {e}"))?;
    let info = decoder
        .info()
        .ok_or_else(|| "Sin metadatos tras decodificar JPEG.".to_string())?;
    let width = info.width as u32;
    let height = info.height as u32;
    let pixel_count = (width as usize).saturating_mul(height as usize);

    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            if raw.len() != pixel_count.saturating_mul(3) {
                return Err("Tamaño de buffer RGB24 inesperado.".to_string());
            }
            Ok(JpegDecoded::Rgb {
                width,
                height,
                data: raw,
            })
        }
        jpeg_decoder::PixelFormat::L8 => {
            if raw.len() != pixel_count {
                return Err("Tamaño de buffer L8 inesperado.".to_string());
            }
            let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
            let (dst_px, _) = rgba.as_chunks_mut::<4>();
            for (&y, out) in raw.iter().zip(dst_px.iter_mut()) {
                out[0] = y;
                out[1] = y;
                out[2] = y;
                out[3] = 255;
            }
            Ok(JpegDecoded::Rgba {
                width,
                height,
                data: rgba,
            })
        }
        jpeg_decoder::PixelFormat::L16 => {
            if raw.len() != pixel_count.saturating_mul(2) {
                return Err("Tamaño de buffer L16 inesperado.".to_string());
            }
            let mut rgba = vec![0u8; pixel_count.saturating_mul(4)];
            let (src_px, _) = raw.as_chunks::<2>();
            let (dst_px, _) = rgba.as_chunks_mut::<4>();
            for (src, out) in src_px.iter().zip(dst_px.iter_mut()) {
                let y = src[0];
                out[0] = y;
                out[1] = y;
                out[2] = y;
                out[3] = 255;
            }
            Ok(JpegDecoded::Rgba {
                width,
                height,
                data: rgba,
            })
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            if raw.len() != pixel_count.saturating_mul(4) {
                return Err("Tamaño de buffer CMYK32 inesperado.".to_string());
            }
            let mut rgb = vec![0u8; pixel_count.saturating_mul(3)];
            let (src_px, _) = raw.as_chunks::<4>();
            let (dst_px, _) = rgb.as_chunks_mut::<3>();
            for (src, out) in src_px.iter().zip(dst_px.iter_mut()) {
                let k = src[3] as u16;
                out[0] = ((src[0] as u16 * k + 127) / 255) as u8;
                out[1] = ((src[1] as u16 * k + 127) / 255) as u8;
                out[2] = ((src[2] as u16 * k + 127) / 255) as u8;
            }
            Ok(JpegDecoded::Rgb {
                width,
                height,
                data: rgb,
            })
        }
    }
}

/// Codifica una miniatura RGBA8 a JPEG para la caché L2 usando `jpeg-encoder` (Rust puro SIMD).
/// - Si la miniatura es 100% opaca (caso mayoritario), codifica directo desde `ColorType::Rgba` sin copia intermedia.
/// - Si tiene transparencia, compone alfa sobre `#1d1d22` antes de codificar en `ColorType::Rgb`.
pub(super) fn encode_thumb_to_jpeg(thumb: &DecodedThumb) -> Option<Vec<u8>> {
    if thumb.width == 0 || thumb.height == 0 {
        return None;
    }
    let width = u16::try_from(thumb.width).ok()?;
    let height = u16::try_from(thumb.height).ok()?;
    let rgba = thumb.as_rgba_bytes();
    let pixel_count = (thumb.width as usize).checked_mul(thumb.height as usize)?;
    if rgba.len() < pixel_count.checked_mul(4)? {
        return None;
    }
    let (src_px, _) = rgba.as_chunks::<4>();

    let mut out = Vec::with_capacity(24 * 1024);
    let encoder = jpeg_encoder::Encoder::new(&mut out, CACHE_JPEG_QUALITY);

    if src_px.iter().all(|p| p[3] == 255) {
        encoder
            .encode(rgba, width, height, jpeg_encoder::ColorType::Rgba)
            .ok()?;
        return Some(out);
    }

    let mut rgb = vec![0u8; pixel_count.checked_mul(3)?];
    let (dst_px, _) = rgb.as_chunks_mut::<3>();
    for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = src[3] as u32;
        if a == 255 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        } else {
            let inv = 255 - a;
            dst[0] = ((src[0] as u32 * a + 29 * inv + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + 29 * inv + 127) / 255) as u8;
            dst[2] = ((src[2] as u32 * a + 34 * inv + 127) / 255) as u8;
        }
    }

    encoder
        .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_codec_roundtrip_opaque_and_transparent_and_hybrid_idct_scale() {
        // 1) Roundtrip opaco: RGBA directo -> encode_thumb_to_jpeg -> decode_to_thumb_rgba_direct
        let mut opaque_rgba = vec![0u8; 64 * 48 * 4];
        for (i, px) in opaque_rgba.chunks_exact_mut(4).enumerate() {
            px[0] = ((i * 7) % 256) as u8;
            px[1] = ((i * 13) % 256) as u8;
            px[2] = ((i * 29) % 256) as u8;
            px[3] = 255;
        }
        let thumb = DecodedThumb::from_rgba_slice(64, 48, &opaque_rgba);
        let jpg = encode_thumb_to_jpeg(&thumb).expect("encode opaque jpeg");
        let info = read_info(&jpg).expect("read header info");
        assert_eq!(info, JpegInfo { width: 64, height: 48 });

        let decoded = decode_to_thumb_rgba_direct(&jpg).expect("decode L2 direct RGBA");
        assert_eq!((decoded.width, decoded.height), (64, 48));
        assert!(decoded.as_rgba_bytes().chunks_exact(4).all(|p| p[3] == 255));

        // 2) Transparente compuesto sobre #1d1d22 (29, 29, 34)
        let transparent = DecodedThumb::from_rgba_slice(16, 16, &vec![0u8; 16 * 16 * 4]);
        let jpg_tr = encode_thumb_to_jpeg(&transparent).expect("encode transparent jpeg");
        let dec_tr = decode_to_thumb_rgba_direct(&jpg_tr).expect("decode transparent jpeg");
        let p0 = &dec_tr.as_rgba_bytes()[0..4];
        assert!((p0[0] as i32 - 29).abs() <= 4);
        assert!((p0[1] as i32 - 29).abs() <= 4);
        assert!((p0[2] as i32 - 34).abs() <= 4);
        assert_eq!(p0[3], 255);

        // 3) JPEG grande (> 12 MP: 4000x3200 = 12.8 MP) debe activar IDCT escalado con jpeg-decoder
        let big_w = 4000u16;
        let big_h = 3200u16;
        let big_rgb = vec![128u8; (big_w as usize) * (big_h as usize) * 3];
        let mut big_jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut big_jpg, 50)
            .encode(&big_rgb, big_w, big_h, jpeg_encoder::ColorType::Rgb)
            .expect("encode 12.8MP test jpeg");

        let hybrid = decode_for_thumb_hybrid(&big_jpg, 400).expect("hybrid IDCT decode");
        match hybrid {
            JpegDecoded::Rgb { width, height, .. } | JpegDecoded::Rgba { width, height, .. } => {
                // Con IDCT 1/8 de 4000x3200 debe quedar en 500x400 (mucho menor que 4000x3200)
                assert!(width <= 1000 && height <= 800, "esperado IDCT escalado, obtenido {width}x{height}");
                assert!(width >= 400, "no debe quedar por debajo del target: {width}x{height}");
            }
        }
    }
}

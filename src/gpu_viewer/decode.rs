use super::pipeline::{premultiply_srgb_rgba, unpremultiply_srgb_rgba};
use crate::media_decode::{
    MAX_SVG_FILE_BYTES, apply_orientation_rgba, extract_raw_embedded_jpeg, is_raw_path,
    is_shell_only_path, is_svg_path, svg_usvg_options,
};
use exif::{In, Reader, Tag};
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;

const MAX_GIF_FRAMES: usize = 300;
const MAX_GIF_RAM_BYTES: usize = 160 * 1024 * 1024;
const MAX_VIEWER_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;
const MAX_VIEWER_IMAGE_DIM: u32 = 32_768;

thread_local! {
    static VIEWER_RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

fn viewer_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_VIEWER_IMAGE_DIM);
    limits.max_image_height = Some(MAX_VIEWER_IMAGE_DIM);
    limits.max_alloc = Some(MAX_VIEWER_DECODE_ALLOC_BYTES);
    limits
}

pub struct DecodedGpuImage {
    pub width: u32,
    pub height: u32,
    pub exif_rot: i32,
    pub rgba: Vec<u8>,
    pub premultiplied: bool,
}

pub enum GifDecodeOutcome {
    Animated(AnimatedGif),
    SingleFrame(DecodedGpuImage),
    Cancelled,
}

pub struct AnimatedFrame {
    /// Píxeles RGBA ya premultiplicados en sRGB listos para `queue.write_texture` sin trabajo CPU en hilo UI.
    pub rgba: Vec<u8>,
    pub delay_ms: u64,
}

pub struct AnimatedGif {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<AnimatedFrame>,
    pub total_duration_ms: u64,
    pub total_bytes: usize,
    pub has_alpha: bool,
}

/// Expande RGB8 -> RGBA8 por bloques en pila sin hacer memset previo de todo el buffer.
pub fn rgb_to_rgba_fast(rgb: &[u8]) -> Vec<u8> {
    let pixels = rgb.len() / 3;
    let mut out = Vec::with_capacity(pixels * 4);
    const CHUNK_PIXELS: usize = 256;
    let mut scratch = [255u8; CHUNK_PIXELS * 4];

    let (chunks, rem) = rgb.as_chunks::<{ CHUNK_PIXELS * 3 }>();
    for chunk in chunks {
        let (src_px, _) = chunk.as_chunks::<3>();
        let (dst_px, _) = scratch.as_chunks_mut::<4>();
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        out.extend_from_slice(&scratch);
    }

    let (rem_px, _) = rem.as_chunks::<3>();
    if !rem_px.is_empty() {
        let (dst_px, _) = scratch[..rem_px.len() * 4].as_chunks_mut::<4>();
        for (src, dst) in rem_px.iter().zip(dst_px.iter_mut()) {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        out.extend_from_slice(&scratch[..rem_px.len() * 4]);
    }
    out
}

fn decode_svg_for_gpu(path: &Path, max_dim: u32) -> Result<DecodedGpuImage, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_SVG_FILE_BYTES {
        return Err("Archivo SVG demasiado grande para visualizar.".to_string());
    }
    let data = fs::read(path).map_err(|e| e.to_string())?;
    let opt = svg_usvg_options();
    let tree =
        resvg::usvg::Tree::from_data(&data, &opt).map_err(|e| format!("SVG inválido: {e}"))?;
    let size = tree.size();
    let src_w = size.width().max(1.0);
    let src_h = size.height().max(1.0);

    let limit = max_dim.min(2560).max(1);
    let desired_side = src_w.max(src_h).clamp(1600.0_f32.min(limit as f32), limit as f32);
    let scale = desired_side / src_w.max(src_h);
    let out_w = ((src_w * scale).round() as u32).clamp(1, limit);
    let out_h = ((src_h * scale).round() as u32).clamp(1, limit);

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| "No se pudo reservar buffer para SVG.".to_string())?;
    let transform =
        resvg::tiny_skia::Transform::from_scale(out_w as f32 / src_w, out_h as f32 / src_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Des-premultiplica alfa para que el shader WGSL componga straight alpha correctamente
    let mut rgba = pixmap.take();
    let (pxs, _) = rgba.as_chunks_mut::<4>();
    for px in pxs {
        let a = px[3];
        if a > 0 && a < 255 {
            let a32 = a as u32;
            px[0] = ((px[0] as u32 * 255 + a32 / 2) / a32).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a32 / 2) / a32).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a32 / 2) / a32).min(255) as u8;
        }
    }

    Ok(DecodedGpuImage {
        width: out_w,
        height: out_h,
        exif_rot: 0,
        rgba,
        premultiplied: false,
    })
}

pub fn decode_animated_gif_progressive(
    path: &Path,
    max_dim: u32,
    is_cancelled: impl Fn() -> bool,
    on_first_frame: impl FnOnce(DecodedGpuImage),
) -> Result<GifDecodeOutcome, String> {
    if is_cancelled() {
        return Ok(GifDecodeOutcome::Cancelled);
    }
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut decoder =
        GifDecoder::new(BufReader::with_capacity(64 * 1024, file)).map_err(|e| e.to_string())?;
    decoder
        .set_limits(viewer_decode_limits())
        .map_err(|e| e.to_string())?;
    let mut frames_out: Vec<AnimatedFrame> = Vec::with_capacity(32);
    let mut total_duration_ms: u64 = 0;
    let mut total_bytes: usize = 0;
    let mut has_alpha = false;
    let mut out_w: u32 = 0;
    let mut out_h: u32 = 0;
    let mut first_cb = Some(on_first_frame);

    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
        fast_image_resize::FilterType::Bilinear,
    ));

    for frame_res in decoder.into_frames() {
        if is_cancelled() {
            return Ok(GifDecodeOutcome::Cancelled);
        }
        let frame = frame_res.map_err(|e| e.to_string())?;
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms = if num == 0 || den == 0 {
            100u64
        } else {
            ((num as f64 / den as f64).round() as u64).max(20)
        };

        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        if w == 0 || h == 0 || w > MAX_VIEWER_IMAGE_DIM || h > MAX_VIEWER_IMAGE_DIM {
            continue;
        }

        let target_w = if out_w != 0 {
            out_w
        } else if w > max_dim || h > max_dim {
            let scale = max_dim as f32 / w.max(h) as f32;
            ((w as f32 * scale).round() as u32).max(1)
        } else {
            w
        };
        let target_h = if out_h != 0 {
            out_h
        } else if w > max_dim || h > max_dim {
            let scale = max_dim as f32 / w.max(h) as f32;
            ((h as f32 * scale).round() as u32).max(1)
        } else {
            h
        };

        let rgba = if w != target_w || h != target_h {
            let src = FirImage::from_vec_u8(w, h, buf.into_raw(), PixelType::U8x4)
                .map_err(|e| e.to_string())?;
            let mut dst = FirImage::new(target_w, target_h, PixelType::U8x4);
            VIEWER_RESIZER.with(|cell| {
                cell.borrow_mut()
                    .resize(&src, &mut dst, &opts)
                    .map_err(|e| e.to_string())
            })?;
            dst.into_vec()
        } else {
            buf.into_raw()
        };

        if out_w == 0 {
            out_w = target_w;
            out_h = target_h;
        }
        let expected_len = (out_w as usize)
            .checked_mul(out_h as usize)
            .and_then(|n| n.checked_mul(4));
        if expected_len != Some(rgba.len()) {
            continue;
        }

        // Premultiplica una sola vez en el worker para evitar coste CPU por fotograma en el hilo UI.
        let premul_rgba = match premultiply_srgb_rgba(&rgba) {
            Cow::Owned(v) => {
                has_alpha = true;
                v
            }
            Cow::Borrowed(_) => rgba,
        };

        if !frames_out.is_empty()
            && total_bytes.saturating_add(premul_rgba.len()) > MAX_GIF_RAM_BYTES
        {
            break;
        }

        if let Some(cb) = first_cb.take() {
            cb(DecodedGpuImage {
                width: out_w,
                height: out_h,
                exif_rot: 0,
                rgba: premul_rgba.clone(),
                premultiplied: true,
            });
        }

        total_bytes = total_bytes.saturating_add(premul_rgba.len());
        total_duration_ms = total_duration_ms.saturating_add(delay_ms);
        frames_out.push(AnimatedFrame {
            rgba: premul_rgba,
            delay_ms,
        });

        if frames_out.len() >= MAX_GIF_FRAMES || total_bytes >= MAX_GIF_RAM_BYTES {
            break;
        }
    }

    if is_cancelled() {
        return Ok(GifDecodeOutcome::Cancelled);
    }

    if frames_out.is_empty() {
        return Err("GIF sin fotogramas válidos.".to_string());
    }

    if frames_out.len() == 1 {
        let only = frames_out.pop().unwrap();
        return Ok(GifDecodeOutcome::SingleFrame(DecodedGpuImage {
            width: out_w,
            height: out_h,
            exif_rot: 0,
            rgba: only.rgba,
            premultiplied: true,
        }));
    }

    Ok(GifDecodeOutcome::Animated(AnimatedGif {
        width: out_w,
        height: out_h,
        frames: frames_out,
        total_duration_ms,
        total_bytes,
        has_alpha,
    }))
}

fn rotate_rgba_steps(img: RgbaImage, steps: i32) -> RgbaImage {
    use image::imageops;
    match steps.rem_euclid(4) {
        1 => imageops::rotate90(&img),
        2 => imageops::rotate180(&img),
        3 => imageops::rotate270(&img),
        _ => img,
    }
}

pub fn copy_rgba_to_clipboard(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    exif_rot: i32,
    user_rot: i32,
    flip_x: bool,
    unpremultiply_srgb: bool,
) -> Result<(), String> {
    let straight_rgba = if unpremultiply_srgb {
        unpremultiply_srgb_rgba(&rgba)
    } else {
        rgba
    };
    let (final_w, final_h, final_rgba) = if (exif_rot & 3) == 0 && (user_rot & 3) == 0 && !flip_x {
        (width, height, straight_rgba)
    } else {
        let mut img = RgbaImage::from_raw(width, height, straight_rgba)
            .ok_or_else(|| "Buffer RGBA inválido para portapapeles.".to_string())?;
        let total_rot = (exif_rot + user_rot).rem_euclid(4);
        if total_rot != 0 {
            img = rotate_rgba_steps(img, total_rot);
        }
        if flip_x {
            img = image::imageops::flip_horizontal(&img);
        }
        let (w, h) = img.dimensions();
        (w, h, img.into_raw())
    };

    let mut clipboard =
        arboard::Clipboard::new().map_err(|e| format!("Portapapeles no disponible: {e}"))?;
    clipboard
        .set_image(arboard::ImageData {
            width: final_w as usize,
            height: final_h as usize,
            bytes: Cow::Owned(final_rgba),
        })
        .map_err(|e| format!("Error copiando imagen: {e}"))
}

pub fn copy_image_file_to_clipboard(
    path: &Path,
    max_dim: u32,
    user_rot: i32,
    flip_x: bool,
) -> Result<(), String> {
    let decoded = decode_image_for_gpu(path, max_dim)?;
    copy_rgba_to_clipboard(
        decoded.width,
        decoded.height,
        decoded.rgba,
        decoded.exif_rot,
        user_rot,
        flip_x,
        decoded.premultiplied,
    )
}

#[cfg(target_os = "windows")]
fn decode_via_windows_shell(path: &Path, max_dim: u32) -> Result<DecodedGpuImage, String> {
    let (width, height, rgba) = crate::win_shell::extract_rgba_image(path, max_dim.min(2560))?;
    Ok(DecodedGpuImage {
        width,
        height,
        exif_rot: 0,
        rgba,
        premultiplied: false,
    })
}

fn prepare_dyn_image(
    dyn_img: DynamicImage,
    orientation: u32,
    max_dim: u32,
) -> Result<DecodedGpuImage, String> {
    let (exif_rot, cpu_orient) = match orientation {
        3 => (2, 1),
        6 => (1, 1),
        8 => (3, 1),
        other => (0, other),
    };

    // Ruta rápida RGB8: si excede max_dim y no requiere orientación CPU compleja,
    // redimensiona en U8x3 antes de expandir a RGBA8 (ahorra ~33% de RAM y ancho de banda).
    if let DynamicImage::ImageRgb8(rgb) = dyn_img {
        let (w, h) = rgb.dimensions();
        if w == 0 || h == 0 {
            return Err("Imagen vacía.".to_string());
        }
        let (cur_w, cur_h, rgb_bytes) = if w > max_dim || h > max_dim {
            let scale = max_dim as f32 / w.max(h) as f32;
            let dst_w = ((w as f32 * scale).round() as u32).max(1);
            let dst_h = ((h as f32 * scale).round() as u32).max(1);

            let src_image = FirImage::from_vec_u8(w, h, rgb.into_raw(), PixelType::U8x3)
                .map_err(|e| e.to_string())?;
            let mut dst_image = FirImage::new(dst_w, dst_h, PixelType::U8x3);
            let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
                fast_image_resize::FilterType::Bilinear,
            ));
            VIEWER_RESIZER.with(|cell| {
                cell.borrow_mut()
                    .resize(&src_image, &mut dst_image, &options)
                    .map_err(|e| e.to_string())
            })?;
            (dst_w, dst_h, dst_image.into_vec())
        } else {
            (w, h, rgb.into_raw())
        };

        let mut rgba = rgb_to_rgba_fast(&rgb_bytes);
        let (mut out_w, mut out_h) = (cur_w, cur_h);
        if cpu_orient > 1 {
            let buf = RgbaImage::from_raw(out_w, out_h, rgba)
                .ok_or_else(|| "Error construyendo imagen RGBA.".to_string())?;
            let oriented = apply_orientation_rgba(buf, cpu_orient);
            out_w = oriented.width();
            out_h = oriented.height();
            rgba = oriented.into_raw();
        }
        return Ok(DecodedGpuImage {
            width: out_w,
            height: out_h,
            exif_rot,
            rgba,
            premultiplied: false,
        });
    }

    let (mut w, mut h, mut rgba_bytes) = match dyn_img {
        DynamicImage::ImageRgba8(rgba) => {
            let (w, h) = rgba.dimensions();
            (w, h, rgba.into_raw())
        }
        other => {
            let rgba = other.into_rgba8();
            let (w, h) = rgba.dimensions();
            (w, h, rgba.into_raw())
        }
    };

    if w == 0 || h == 0 {
        return Err("Imagen vacía.".to_string());
    }

    if cpu_orient > 1 {
        let buf = RgbaImage::from_raw(w, h, rgba_bytes)
            .ok_or_else(|| "Error construyendo imagen RGBA.".to_string())?;
        let oriented = apply_orientation_rgba(buf, cpu_orient);
        w = oriented.width();
        h = oriented.height();
        rgba_bytes = oriented.into_raw();
    }

    if w > max_dim || h > max_dim {
        let scale = max_dim as f32 / w.max(h) as f32;
        let dst_w = ((w as f32 * scale).round() as u32).max(1);
        let dst_h = ((h as f32 * scale).round() as u32).max(1);

        let src_image =
            FirImage::from_vec_u8(w, h, rgba_bytes, PixelType::U8x4).map_err(|e| e.to_string())?;
        let mut dst_image = FirImage::new(dst_w, dst_h, PixelType::U8x4);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
            fast_image_resize::FilterType::Bilinear,
        ));
        VIEWER_RESIZER.with(|cell| {
            cell.borrow_mut()
                .resize(&src_image, &mut dst_image, &options)
                .map_err(|e| e.to_string())
        })?;

        return Ok(DecodedGpuImage {
            width: dst_w,
            height: dst_h,
            exif_rot,
            rgba: dst_image.into_vec(),
            premultiplied: false,
        });
    }

    Ok(DecodedGpuImage {
        width: w,
        height: h,
        exif_rot,
        rgba: rgba_bytes,
        premultiplied: false,
    })
}

pub fn decode_image_for_gpu(path: &Path, max_dim: u32) -> Result<DecodedGpuImage, String> {
    if is_svg_path(path) {
        return decode_svg_for_gpu(path, max_dim);
    }

    #[cfg(target_os = "windows")]
    if is_shell_only_path(path) {
        return decode_via_windows_shell(path, max_dim);
    }

    let (dyn_img, orientation) = if is_raw_path(path) {
        match extract_raw_embedded_jpeg(path) {
            Ok((jpeg, orient)) => {
                let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
                    .map_err(|e| e.to_string())?;
                (img, orient)
            }
            Err(_e) => {
                #[cfg(target_os = "windows")]
                {
                    return decode_via_windows_shell(path, max_dim);
                }
                #[cfg(not(target_os = "windows"))]
                {
                    return Err(_e);
                }
            }
        }
    } else {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let orient = Reader::new()
            .read_from_container(&mut reader)
            .ok()
            .and_then(|exif| {
                exif.get_field(Tag::Orientation, In::PRIMARY)
                    .and_then(|f| f.value.get_uint(0))
            })
            .unwrap_or(1);
        reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let mut img_reader = ImageReader::new(reader)
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        img_reader.limits(viewer_decode_limits());
        let img = img_reader.decode().map_err(|e| e.to_string())?;
        (img, orient)
    };

    prepare_dyn_image(dyn_img, orientation, max_dim)
}

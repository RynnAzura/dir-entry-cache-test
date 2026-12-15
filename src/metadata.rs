use crate::video_probe::probe_video_metadata;
use exif::{In, Reader, Tag};
use image::ImageReader;
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct MediaMetadata {
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<i64>,
    pub video_codec: Option<String>,
    pub date_taken: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens: Option<String>,
    pub iso: Option<String>,
    pub aperture: Option<String>,
    pub shutter_speed: Option<String>,
    pub focal_length: Option<String>,
}

fn clean_exif_str(val: String) -> Option<String> {
    let trimmed = val.trim().trim_matches('"').trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub fn read_metadata_sync(path_str: &str, media_type: &str, mime_type: &str) -> Result<MediaMetadata, String> {
    let path = Path::new(path_str);
    let file = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "El archivo no existe en disco.".to_string(),
        std::io::ErrorKind::PermissionDenied => "Permiso denegado al abrir el archivo.".to_string(),
        _ => format!("No se pudo abrir el archivo: {e}"),
    })?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);

    let mut width = None;
    let mut height = None;
    let mut duration_ms = None;
    let mut video_codec = None;
    let mut date_taken = None;
    let mut camera_make = None;
    let mut camera_model = None;
    let mut lens = None;
    let mut iso = None;
    let mut aperture = None;
    let mut shutter_speed = None;
    let mut focal_length = None;

    if media_type == "video" {
        drop(file);
        let vp = probe_video_metadata(path, mime_type, true);
        if vp.width > 0 && vp.height > 0 {
            width = Some(vp.width as u32);
            height = Some(vp.height as u32);
        }
        if vp.duration_ms > 0 {
            duration_ms = Some(vp.duration_ms);
        }
        video_codec = vp.codec;
    } else if media_type == "image" {
        let mut reader = BufReader::new(file);

        if let Ok(ir) = ImageReader::new(&mut reader).with_guessed_format()
            && let Ok((w, h)) = ir.into_dimensions()
        {
            width = Some(w);
            height = Some(h);
        } else if mime_type == "image/svg+xml" {
            let pr = crate::scanner::probe_image_fast(path, mime_type);
            if pr.width > 0 && pr.height > 0 {
                width = Some(pr.width as u32);
                height = Some(pr.height as u32);
            }
        } else if let Ok(sz) = imagesize::size(path)
            && sz.width > 0
            && sz.height > 0
        {
            width = Some(sz.width.min(u32::MAX as usize) as u32);
            height = Some(sz.height.min(u32::MAX as usize) as u32);
        }

        if reader.seek(SeekFrom::Start(0)).is_ok()
            && let Ok(exif) = Reader::new().read_from_container(&mut reader)
        {
            let get = |tag: Tag| -> Option<String> {
                exif.get_field(tag, In::PRIMARY).and_then(|f| {
                    clean_exif_str(f.display_value().with_unit(&exif).to_string())
                })
            };

            date_taken = get(Tag::DateTimeOriginal).or_else(|| get(Tag::DateTime));
            camera_make = get(Tag::Make);
            camera_model = get(Tag::Model);
            lens = get(Tag::LensModel);
            iso = get(Tag::PhotographicSensitivity);
            aperture = get(Tag::FNumber);
            shutter_speed = get(Tag::ExposureTime);
            focal_length = get(Tag::FocalLength);

            if width.is_none() {
                width = exif
                    .get_field(Tag::PixelXDimension, In::PRIMARY)
                    .and_then(|f| f.value.get_uint(0));
            }
            if height.is_none() {
                height = exif
                    .get_field(Tag::PixelYDimension, In::PRIMARY)
                    .and_then(|f| f.value.get_uint(0));
            }

            let orientation = exif
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
                .unwrap_or(1);
            if matches!(orientation, 5..=8)
                && let (Some(w), Some(h)) = (width, height)
            {
                width = Some(h);
                height = Some(w);
            }
        }
    }

    Ok(MediaMetadata {
        size,
        width,
        height,
        duration_ms,
        video_codec,
        date_taken,
        camera_make,
        camera_model,
        lens,
        iso,
        aperture,
        shutter_speed,
        focal_length,
    })
}

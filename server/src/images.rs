//! External image hosting (ImgBB).
//!
//! Chat images and avatars are validated and re-encoded here, then uploaded to
//! ImgBB. Postgres only ever stores the returned URLs and dimensions, so images
//! no longer consume the database allowance. Re-encoding also strips EXIF/GPS
//! metadata and rejects SVG/HTML/GIF payloads before they reach the host.

use crate::auth::{internal, require_existing_user, ApiError};
use crate::{db, AppState};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat};
use skypeline_shared::{ImageUpload, ImageUploadResponse};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Base64 text is ~4/3 the size of the bytes it carries.
const MAX_ENCODED_BYTES: usize = 12 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 9 * 1024 * 1024;
/// Reject decompression bombs before allocating a giant pixel buffer.
const MAX_PIXELS: u64 = 40_000_000;
const MAX_SIDE: u32 = 2048;
const MAX_OUTPUT_BYTES: usize = 6 * 1024 * 1024;
const IMGBB_ENDPOINT: &str = "https://api.imgbb.com/1/upload";
const IMGBB_HOST_PREFIX: &str = "https://i.ibb.co/";

fn bad_request(message: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, message.to_string())
}

fn host_error(message: String) -> ApiError {
    (StatusCode::BAD_GATEWAY, message)
}

/// `POST /api/images` — validate a chat image, host it, and return a one-time id.
pub async fn upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ImageUpload>,
) -> Result<Json<ImageUploadResponse>, ApiError> {
    let claims = require_existing_user(&state, &headers, None).await?;
    let rate_key = format!("img-up:{}", claims.sub);
    state.ip_guard.check(&rate_key, 20, 300)?;
    state.ip_guard.record(&rate_key, 300);

    let key = state.imgbb_key.as_deref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "image hosting is not configured".to_string(),
    ))?;

    if req.data_base64.len() > MAX_ENCODED_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "image is too large".to_string()));
    }
    let bytes = STANDARD
        .decode(req.data_base64.as_bytes())
        .map_err(|_| bad_request("invalid base64 image data"))?;
    if bytes.is_empty() || bytes.len() > MAX_DECODED_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "image is too large".to_string()));
    }

    let (encoded, mime, width, height) = normalize(&bytes)?;
    let id = Uuid::new_v4().simple().to_string();
    let (url, thumb_url) = upload_to_imgbb(&state.http, key, &encoded, mime, &id)
        .await
        .map_err(host_error)?;

    let image = db::ImageRef {
        url: url.clone(),
        thumb_url: thumb_url.clone(),
        width,
        height,
    };
    db::insert_image_upload(&state.db, &id, claims.sub, &image)
        .await
        .map_err(internal)?;

    Ok(Json(ImageUploadResponse {
        id,
        url,
        thumb_url,
        width,
        height,
    }))
}

/// Decodes, bounds, strips metadata, and re-encodes an untrusted image.
fn normalize(bytes: &[u8]) -> Result<(Vec<u8>, &'static str, i32, i32), ApiError> {
    let format = image::guess_format(bytes).map_err(|_| bad_request("invalid image data"))?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP) {
        return Err(bad_request("only JPEG, PNG and WebP images are supported"));
    }
    if crate::avatar::is_animated_webp(bytes) {
        return Err(bad_request("animated images are not supported"));
    }

    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(160 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|_| bad_request("invalid or oversized image data"))?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(bad_request("image dimensions are not supported"));
    }

    let scale = (MAX_SIDE as f32 / w.max(h) as f32).min(1.0);
    let image = if scale < 1.0 {
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        decoded.resize_exact(nw, nh, FilterType::Lanczos3)
    } else {
        decoded
    };
    let (out_w, out_h) = (image.width(), image.height());

    if image.color().has_alpha() {
        if let Some(png) = encode_png(&image, MAX_OUTPUT_BYTES) {
            return Ok((png, "image/png", out_w as i32, out_h as i32));
        }
        // Fall back to JPEG on a white background if transparent PNG is too big.
        let rgb = flatten_on_white(&image);
        let jpeg = encode_jpeg(&rgb, out_w, out_h, &[88, 78, 68, 58])
            .ok_or_else(|| bad_request("image is too large after compression"))?;
        return Ok((jpeg, "image/jpeg", out_w as i32, out_h as i32));
    }

    let rgb = image.to_rgb8();
    let jpeg = encode_jpeg(&rgb, out_w, out_h, &[88, 78, 68, 58])
        .ok_or_else(|| bad_request("image is too large after compression"))?;
    Ok((jpeg, "image/jpeg", out_w as i32, out_h as i32))
}

fn encode_png(image: &DynamicImage, limit: usize) -> Option<Vec<u8>> {
    let rgba = image.to_rgba8();
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, PngFilter::Adaptive)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .ok()?;
    (out.len() <= limit).then_some(out)
}

fn flatten_on_white(image: &DynamicImage) -> image::RgbImage {
    let rgba = image.to_rgba8();
    image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let p = rgba.get_pixel(x, y);
        let a = u16::from(p[3]);
        let blend = |c: u8| -> u8 {
            ((u16::from(c) * a + 255 * (255 - a)) / 255).min(255) as u8
        };
        image::Rgb([blend(p[0]), blend(p[1]), blend(p[2])])
    })
}

fn encode_jpeg(
    rgb: &image::RgbImage,
    width: u32,
    height: u32,
    qualities: &[u8],
) -> Option<Vec<u8>> {
    for &quality in qualities {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .write_image(
                rgb.as_raw(),
                width,
                height,
                ExtendedColorType::Rgb8,
            )
            .ok()?;
        if out.len() <= MAX_OUTPUT_BYTES {
            return Some(out);
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct ImgbbResponse {
    success: bool,
    #[serde(default)]
    data: Option<ImgbbData>,
    #[serde(default)]
    error: Option<ImgbbError>,
}

#[derive(serde::Deserialize)]
struct ImgbbData {
    url: String,
    #[serde(default)]
    display_url: Option<String>,
    #[serde(default)]
    thumb: Option<ImgbbThumb>,
}

#[derive(serde::Deserialize)]
struct ImgbbThumb {
    url: String,
}

#[derive(serde::Deserialize)]
struct ImgbbError {
    message: String,
}

/// Uploads already-validated bytes and returns `(full_url, thumb_url)`.
pub(crate) async fn upload_to_imgbb(
    http: &reqwest::Client,
    key: &str,
    bytes: &[u8],
    mime: &str,
    name: &str,
) -> Result<(String, String), String> {
    let encoded = STANDARD.encode(bytes);
    let filename = format!(
        "{name}.{}",
        match mime {
            "image/png" => "png",
            _ => "jpg",
        }
    );
    // ImgBB takes the base64 payload as a form field. Multipart avoids the
    // ~3x inflation that URL-encoding a multi-megabyte base64 string causes.
    let form = reqwest::multipart::Form::new()
        .text("image", encoded)
        .text("name", filename);

    let resp = http
        .post(IMGBB_ENDPOINT)
        .query(&[("key", key)])
        .timeout(Duration::from_secs(45))
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("image host request failed: {e}"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        tracing::warn!("ImgBB returned HTTP {status}: {body}");
        return Err(format!("image host returned HTTP {status}"));
    }
    let parsed: ImgbbResponse =
        serde_json::from_str(&body).map_err(|e| format!("image host returned invalid JSON: {e}"))?;
    if !parsed.success {
        let message = parsed
            .error
            .map(|e| e.message)
            .unwrap_or_else(|| "image host rejected the upload".to_string());
        tracing::warn!("ImgBB rejected upload: {message}");
        return Err("image host rejected the upload".to_string());
    }
    let data = parsed
        .data
        .ok_or_else(|| "image host response was missing data".to_string())?;
    let full = data.display_url.unwrap_or(data.url);
    let thumb = data.thumb.map(|t| t.url).unwrap_or_else(|| full.clone());
    Ok((full, thumb))
}

/// Fetches a previously hosted image (used to serve avatars to clients that
/// still expect inline bytes). Only the fixed ImgBB host is allowed.
pub(crate) async fn fetch_bytes(
    http: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if !url.starts_with(IMGBB_HOST_PREFIX) {
        return Err("refusing to fetch from an unexpected host".to_string());
    }
    let resp = http
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("image fetch failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("image host returned HTTP {}", resp.status()));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            return Err("hosted image is too large".to_string());
        }
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("image download failed: {e}"))?;
    if bytes.len() > max_bytes {
        return Err("hosted image is too large".to_string());
    }
    Ok(bytes.to_vec())
}

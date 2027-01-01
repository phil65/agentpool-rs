//! LFM2-VL tiles, thumbnail and row-major RGB patches.
use base64::prelude::*;
use image::{
    RgbImage,
    imageops::{self, FilterType},
};
use serde_json::Value;

use super::Model;
use crate::{AssetType, Error, Format, Request};

pub(super) fn media(
    request: &Request,
    model: Model,
) -> Result<(Option<Value>, Vec<RgbImage>), Error> {
    let mut images = Vec::new();
    let mut add = |data: &str| {
        if model == Model::Omni && !images.is_empty() {
            return Err(Error::InvalidRequest(
                "d1-omni-600m supports one image".into(),
            ));
        }
        let raw = if data.starts_with("data:") {
            data.split_once(',')
                .filter(|(mime, _)| mime.starts_with("data:image/") && mime.ends_with(";base64"))
                .ok_or_else(|| Error::InvalidRequest("expected base64 image data URL".into()))?
                .1
        } else {
            data
        };
        let bytes = BASE64_STANDARD
            .decode(raw.split_ascii_whitespace().collect::<String>())
            .map_err(|_| Error::InvalidRequest("invalid image base64".into()))?;
        let image = image::load_from_memory(&bytes)
            .map_err(|_| Error::InvalidRequest("invalid image".into()))?;
        images.push(image.into_rgb8());
        Ok(())
    };
    for asset in request.assets.iter().flat_map(|map| map.values()) {
        if asset.kind == Some(AssetType::Document) || asset.format == Format::Pdf {
            return Err(Error::InvalidRequest("D1 accepts images only".into()));
        }
        add(&asset.data_base64)?;
    }
    if let Some(Value::Array(parts)) = &request.state
        && parts.iter().any(|p| p["type"] == "image_url")
    {
        let mut lines = Vec::new();
        for part in parts {
            if part["type"] == "image_url" {
                let url = &part["image_url"];
                let data = url
                    .as_str()
                    .or_else(|| url["url"].as_str())
                    .filter(|s| s.starts_with("data:image/"))
                    .ok_or_else(|| {
                        Error::InvalidRequest("local image_url requires a data:image/ URL".into())
                    })?;
                add(data)?;
            } else if let Some(text) = part.as_str().or_else(|| part["text"].as_str()) {
                lines.push(text);
            } else {
                return Err(Error::InvalidRequest("expected text or image_url".into()));
            }
        }
        return Ok((
            (!lines.is_empty()).then(|| Value::String(lines.join("\n"))),
            images,
        ));
    }
    Ok((request.state.clone(), images))
}

const TILE: u32 = 512;
const PATCH: u32 = 16;

fn layout(width: u32, height: u32) -> ((u32, u32), (u32, u32)) {
    let (w, h) = (width as f64, height as f64);
    let round = |v: f64| (v / 32.).round_ties_even() * 32.;
    let area = round(w).max(32.) * round(h).max(32.);
    let resize = |v: f64| {
        let n = if area > 262144. {
            (v * (262144. / (w * h)).sqrt() / 32.).floor()
        } else if area < 65536. {
            (v * (65536. / (w * h)).sqrt() / 32.).ceil()
        } else {
            round(v) / 32.
        };
        n.max(1.) as u32 * 32
    };
    let mut grid = (1, 1);
    if round(w).max(16.) * round(h).max(16.) > 524288. {
        let mut best = f64::INFINITY;
        for tiles in 2..=10 {
            for x in 1..=tiles {
                if tiles % x != 0 {
                    continue;
                }
                let y = tiles / x;
                let diff = (w / h - x as f64 / y as f64).abs();
                if diff < best || (diff == best && w * h > 0.5 * (TILE * TILE * tiles) as f64) {
                    grid = (x, y);
                    best = diff;
                }
            }
        }
    }
    (grid, (resize(w), resize(h)))
}

#[derive(Default)]
pub(super) struct Patches {
    pub pixels: Vec<f32>,
    pub mask: Vec<i64>,
    pub shapes: Vec<i64>,
    pub markup: String,
}

impl Patches {
    pub fn new(mut image: RgbImage, model: Model) -> Result<Self, Error> {
        let filter = if model == Model::Three {
            FilterType::CatmullRom
        } else {
            FilterType::Triangle
        };
        let (w, h) = image.dimensions();
        let scale = (1048576.0 / (w as f64 * h as f64)).sqrt();
        if model == Model::Three && scale < 1.0 {
            image = imageops::resize(
                &image,
                ((w as f64 * scale) as u32).max(1),
                ((h as f64 * scale) as u32).max(1),
                filter,
            );
        }
        let ((cols, rows), (tw, th)) = layout(image.width(), image.height());
        if tw as u64 * th as u64 > (TILE * TILE) as u64 {
            return Err(Error::InvalidRequest(
                "image aspect ratio exceeds patch budget".into(),
            ));
        }
        let mut result = Self::default();
        result.markup.push_str("<|image_start|>");
        if cols * rows > 1 {
            let large = imageops::resize(&image, cols * TILE, rows * TILE, filter);
            for row in 0..rows {
                for col in 0..cols {
                    result
                        .markup
                        .push_str(&format!("<|img_row_{}_col_{}|>", row + 1, col + 1));
                    result.append(
                        &imageops::crop_imm(&large, col * TILE, row * TILE, TILE, TILE).to_image(),
                    );
                }
            }
            result.markup.push_str("<|img_thumbnail|>");
        }
        result.append(&imageops::resize(&image, tw, th, filter));
        result.markup.push_str("<|image_end|>");
        Ok(result)
    }

    fn append(&mut self, image: &RgbImage) {
        let (pw, ph) = (image.width() / PATCH, image.height() / PATCH);
        self.shapes.extend([ph as i64, pw as i64]);
        self.markup
            .push_str(&"<image>".repeat((ph * pw / 4) as usize));
        let offset = self.pixels.len();
        self.pixels.resize(offset + 1024 * 768, 0.);
        let start = self.mask.len();
        self.mask.resize(start + 1024, 0);
        self.mask[start..start + (ph * pw) as usize].fill(1);
        for (x, y, pixel) in image.enumerate_pixels() {
            let patch = y / PATCH * pw + x / PATCH;
            let index = offset + (patch * 768 + (y % PATCH * PATCH + x % PATCH) * 3) as usize;
            for (c, value) in pixel.0.into_iter().enumerate() {
                self.pixels[index + c] = (value as f32 - 127.5) / 127.5;
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/local/vision.rs"]
mod tests;

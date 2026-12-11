//! Local RapidOCR recognition for captured screenshots.

use anyhow::{Context, Result};
use rapidocr_core::{
    config::PipelineConfig,
    model::{model_set_by_name, ModelCache, ModelDownloadMode},
    types::OcrLine,
    RapidOcr,
};
use std::sync::OnceLock;

use crate::capture::Bitmap;

fn runtime_path() -> Result<std::path::PathBuf> {
    let path = std::env::current_exe().context("Cannot locate application executable")?
        .parent().context("Cannot locate application directory")?
        .join("onnxruntime.dll");
    anyhow::ensure!(path.is_file(), "OCR runtime is missing: {}", path.display());
    Ok(path)
}

fn init_runtime() -> Result<()> {
    static RESULT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    RESULT.get_or_init(|| {
        runtime_path()
            .and_then(|path| ort::init_from(path).context("Could not load OCR runtime"))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }).as_ref().map_err(|err| anyhow::anyhow!(err.clone())).copied()
}

fn prepare_image(image: image::RgbImage) -> image::RgbImage {
    // ponytail: cap 2x enlargement at 16 million pixels to bound memory use.
    if u64::from(image.width()) * u64::from(image.height()) <= 4_000_000 {
        image::imageops::resize(&image, image.width() * 2, image.height() * 2, image::imageops::FilterType::Nearest)
    } else {
        image
    }
}

fn format_lines(lines: Vec<OcrLine>) -> String {
    let mut boxes: Vec<_> = lines.into_iter().filter(|line| !line.text.trim().is_empty()).map(|line| {
        let points = line.bbox.points;
        let left = points.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
        let right = points.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max);
        let top = points.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
        let bottom = points.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
        (left, right, top, bottom, line.text)
    }).collect();
    boxes.sort_by(|a, b| ((a.2 + a.3) / 2.0).total_cmp(&((b.2 + b.3) / 2.0)));
    let mut rows: Vec<Vec<(f32, f32, f32, f32, String)>> = Vec::new();
    for item in boxes {
        // ponytail: vertical overlap groups text rows; complex columns or rotated text need layout analysis.
        if let Some(row) = rows.iter_mut().find(|row| {
            let first = &row[0];
            let overlap = first.3.min(item.3) - first.2.max(item.2);
            overlap > 0.0 && overlap >= (first.3 - first.2).min(item.3 - item.2) * 0.5
        }) {
            row.push(item);
        } else {
            rows.push(vec![item]);
        }
    }
    rows.into_iter().map(|mut row| {
        row.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut text = String::new();
        let mut previous: Option<(f32, f32)> = None;
        for (left, right, top, bottom, part) in row {
            if let Some((prev_right, prev_height)) = previous {
                if left - prev_right > prev_height.min(bottom - top) * 0.2
                    && !text.ends_with(char::is_whitespace) && !part.starts_with(char::is_whitespace) {
                    text.push(' ');
                }
            }
            text.push_str(&part);
            previous = Some((right, bottom - top));
        }
        text
    }).collect::<Vec<_>>().join("\r\n")
}

pub fn recognize(bmp: Bitmap) -> Result<String> {
    anyhow::ensure!(bmp.width > 0 && bmp.height > 0, "Invalid bitmap dimensions");
    let pixels = (bmp.width as usize).checked_mul(bmp.height as usize)
        .context("Bitmap dimensions overflow")?;
    anyhow::ensure!(pixels.checked_mul(4) == Some(bmp.data.len()), "Invalid bitmap data");
    let rgb: Vec<u8> = bmp.data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    let image = image::RgbImage::from_raw(bmp.width as u32, bmp.height as u32, rgb)
        .context("Invalid bitmap data")?;

    let image = prepare_image(image);

    init_runtime()?;

    let model_dir = dirs::data_local_dir().context("Cannot locate local application data")?
        .join("Rec-R").join("ocr-models");
    let cache = ModelCache::new(model_dir);
    let model_set = model_set_by_name("ppocrv5-ch-mobile").context("OCR model set not found")?;
    let pipeline = PipelineConfig::without_cls();
    cache.ensure_model_set_for_pipeline(model_set, pipeline, ModelDownloadMode::Missing)
        .context("Could not prepare OCR models (first use requires internet)")?;
    let mut ocr = RapidOcr::from_config(cache.config_for(model_set).with_pipeline(pipeline))?;
    let mut text = format_lines(ocr.run_image(&image)?.lines);
    // ponytail: only try whole-image recognition for short, wide selections when detection found nothing;
    // multiline selections need detected boxes to preserve all lines.
    if text.trim().is_empty() && bmp.height <= 80 && bmp.width >= bmp.height.saturating_mul(3) {
        let single_line = PipelineConfig::new(false, false, true);
        let mut recognizer = RapidOcr::from_config(cache.config_for(model_set).with_pipeline(single_line))?;
        text = recognizer.run_image(&image)?.lines.into_iter()
            .filter(|line| line.score >= 0.9)
            .map(|line| line.text).collect::<Vec<_>>().join("\r\n");
    }
    anyhow::ensure!(!text.trim().is_empty(), "No text recognized; clipboard was not changed");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Run with `cargo test compare_ocr_models -- --ignored --nocapture` after
    // placing onnxruntime.dll beside the test binary and downloading both models.
    #[test]
    #[ignore = "requires OCR runtime and model files"]
    fn compare_ocr_models() {
        init_runtime().unwrap();
        let cache = ModelCache::new(dirs::data_local_dir().unwrap().join("Rec-R").join("ocr-models"));
        let pipeline = PipelineConfig::without_cls();
        let cases = [
            ("small", "你好世界2026设置与关于Windows11"),
            ("mixed", "截图识别测试RapidOCR复制文字HelloWorld123"),
            ("dark", "深色模式文字识别文件编辑保存2026"),
        ];
        for name in ["ppocrv5-ch-mobile", "ppocrv6-small"] {
            let model = model_set_by_name(name).unwrap();
            cache.ensure_model_set_for_pipeline(model, pipeline, ModelDownloadMode::Missing).unwrap();
            let mut ocr = RapidOcr::from_config(cache.config_for(model).with_pipeline(pipeline)).unwrap();
            for (case, expected) in cases {
                let image = image::open(format!("tests/fixtures/ocr/{case}.png")).unwrap().to_rgb8();
                for scale in [1, 2] {
                    let input = if scale == 2 { prepare_image(image.clone()) } else { image.clone() };
                    let start = std::time::Instant::now();
                    let result = ocr.run_image(&input).unwrap().lines.into_iter().map(|line| line.text).collect::<String>();
                    let normalized: String = result.chars().filter(|c| !c.is_whitespace()).collect();
                    println!("{name} {case} {scale}x {:?}: expected={expected:?}, actual={normalized:?}", start.elapsed());
                    if name == "ppocrv5-ch-mobile" && scale == 2 {
                        assert_eq!(normalized, expected);
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "requires OCR runtime and model files"]
    fn recognizes_short_text() {
        let image = image::open("tests/fixtures/ocr/short.png").unwrap().to_rgba8();
        let (width, height) = image.dimensions();
        let data = image.pixels().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let result = recognize(Bitmap { width: width as i32, height: height as i32, data }).unwrap();
        assert_eq!(result, "ABC8X2LM");
    }

    #[test]
    fn formats_boxes_as_rows() {
        use rapidocr_core::types::Quad;
        let line = |x, y, w, h, text| OcrLine::new(Quad::from_xyxy(x, y, x + w, y + h), text, 1.0);
        let boxes = vec![line(40.0, 2.0, 30.0, 12.0, "world"), line(0.0, 0.0, 30.0, 14.0, "hello"),
            line(0.0, 20.0, 12.0, 12.0, "你"), line(13.0, 20.0, 12.0, 12.0, "好")];
        assert_eq!(format_lines(boxes), "hello world\r\n你好");
    }

    #[test]
    fn enlargement_is_bounded() {
        assert_eq!(prepare_image(image::RgbImage::new(10, 20)).dimensions(), (20, 40));
        assert_eq!(prepare_image(image::RgbImage::new(2001, 2000)).dimensions(), (2001, 2000));
    }

    #[test]
    fn rejects_invalid_bitmap_before_recognition() {
        let bmp = Bitmap { width: 10, height: 10, data: vec![] };
        assert!(recognize(bmp).is_err());
    }
}

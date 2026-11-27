use anyhow::{bail, Context, Result};
use serde::Serialize;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::uia::UiRect;
use crate::capture;

#[derive(Debug, Clone, Serialize)]
pub struct ScreenTextItem {
    pub text: String,
    #[serde(rename = "type")]
    pub item_type: &'static str,
    pub rect: UiRect,
}

/// Run Windows.Media.Ocr directly on an in-memory GDI BitBlt BGRA capture (zero temp files).
pub fn extract_screen_text(monitor_idx: usize) -> Result<Vec<ScreenTextItem>> {
    let (w, h, bgra) = capture::capture_raw_bgra(monitor_idx)?;
    if w == 0 || h == 0 || bgra.is_empty() {
        bail!("Captured frame is empty");
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_init = hr.is_ok();
        let res = run_ocr_on_bgra(w, h, &bgra);
        if did_init {
            CoUninitialize();
        }
        res
    }
}

fn run_ocr_on_bgra(w: u32, h: u32, bgra: &[u8]) -> Result<Vec<ScreenTextItem>> {
    let writer = DataWriter::new().context("Creating WinRT DataWriter")?;
    writer
        .WriteBytes(bgra)
        .context("Writing BGRA bytes to DataWriter")?;
    let buffer = writer
        .DetachBuffer()
        .context("Detaching IBuffer from DataWriter")?;

    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        w as i32,
        h as i32,
    )
    .context("Creating SoftwareBitmap from BGRA buffer")?;

    let engine = match OcrEngine::TryCreateFromUserProfileLanguages() {
        Ok(eng) => eng,
        Err(_) => {
            let langs = OcrEngine::AvailableRecognizerLanguages()
                .context("Querying available OCR languages")?;
            let count = langs.Size().unwrap_or(0);
            if count == 0 {
                bail!("No Windows OCR language pack installed");
            }
            let first = langs.GetAt(0).context("Fetching fallback OCR language")?;
            OcrEngine::TryCreateFromLanguage(&first)
                .context("Initializing fallback OCR engine")?
        }
    };

    let result = engine
        .RecognizeAsync(&bitmap)
        .context("Starting OcrEngine::RecognizeAsync")?
        .get()
        .context("Awaiting OCR result")?;

    let mut items = Vec::new();
    let lines = result.Lines().context("Reading OCR lines")?;
    let line_count = lines.Size().unwrap_or(0);

    for li in 0..line_count {
        let Ok(line) = lines.GetAt(li) else {
            continue;
        };
        let Ok(words) = line.Words() else {
            continue;
        };
        let word_count = words.Size().unwrap_or(0);
        for wi in 0..word_count {
            let Ok(word) = words.GetAt(wi) else {
                continue;
            };
            let text = word.Text().map(|s| s.to_string()).unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let rect = word
                .BoundingRect()
                .map(|r| UiRect {
                    x: r.X.round() as i32,
                    y: r.Y.round() as i32,
                    w: r.Width.round().max(1.0) as i32,
                    h: r.Height.round().max(1.0) as i32,
                })
                .unwrap_or(UiRect {
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 0,
                });
            items.push(ScreenTextItem {
                text,
                item_type: "OCR",
                rect,
            });
        }
    }

    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_test_text_bgra(alpha: u8) -> (u32, u32, Vec<u8>) {
        // 5x7 bitmap glyphs for "HELLO 2026"
        const GLYPHS: &[(char, [u8; 7])] = &[
            ('H', [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001]),
            ('E', [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111]),
            ('L', [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111]),
            ('O', [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110]),
            (' ', [0, 0, 0, 0, 0, 0, 0]),
            ('2', [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111]),
            ('0', [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110]),
            ('6', [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110]),
        ];
        let text = "HELLO 2026";
        let scale = 6u32;
        let w = 480u32;
        let h = 120u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for px in buf.chunks_exact_mut(4) {
            px[0] = 255;
            px[1] = 255;
            px[2] = 255;
            px[3] = alpha;
        }
        let ox = 36u32;
        let oy = 36u32;
        for (ci, ch) in text.chars().enumerate() {
            if let Some((_, rows)) = GLYPHS.iter().find(|(c, _)| *c == ch) {
                for (ry, &bits) in rows.iter().enumerate() {
                    for rx in 0..5u32 {
                        if (bits >> (4 - rx)) & 1 == 1 {
                            for sy in 0..scale {
                                for sx in 0..scale {
                                    let x = ox + (ci as u32) * 7 * scale + rx * scale + sx;
                                    let y = oy + (ry as u32) * scale + sy;
                                    let idx = ((y * w + x) * 4) as usize;
                                    buf[idx] = 0;
                                    buf[idx + 1] = 0;
                                    buf[idx + 2] = 0;
                                    buf[idx + 3] = alpha;
                                }
                            }
                        }
                    }
                }
            }
        }
        (w, h, buf)
    }

    #[test]
    fn ocr_recognizes_bgra_with_and_without_alpha() {
        let (w, h, bgra_255) = draw_test_text_bgra(255);
        let (w0, h0, bgra_0) = draw_test_text_bgra(0);
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let did_init = hr.is_ok();
            let res255 = run_ocr_on_bgra(w, h, &bgra_255).expect("OCR failed on alpha=255");
            let res0 = run_ocr_on_bgra(w0, h0, &bgra_0).expect("OCR failed on alpha=0");
            if did_init {
                CoUninitialize();
            }
            println!("OCR alpha=255 items: {:?}", res255.iter().map(|i| &i.text).collect::<Vec<_>>());
            println!("OCR alpha=0   items: {:?}", res0.iter().map(|i| &i.text).collect::<Vec<_>>());
            assert!(!res255.is_empty(), "Expected OCR text from alpha=255 image");
            assert!(!res0.is_empty(), "Expected OCR text from alpha=0 GDI image");
        }
    }
}

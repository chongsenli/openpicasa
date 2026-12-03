//! macOS 的 HEIF 解码回归：走系统 ImageIO，不对 `heic` crate 有任何依赖。
//!
//! 用一张 96×64 的真 HEIC（`tests/fixtures/tiny.heic`）钉住三件事：
//! ① 能解；② 尺寸对；③ 缩略图接口真的按长边缩放。
#![cfg(target_os = "macos")]

use picasa_imaging::{decode, macos_heif_thumb, thumb_from_bytes};
use std::path::PathBuf;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.heic")
}

#[test]
fn decodes_a_heic_file_through_imageio() {
    let img = decode(&fixture()).expect("ImageIO 应该能解这张 HEIC");
    assert_eq!((img.width(), img.height()), (96, 64));
    // 内容不是一片纯色（否则「解出来了」可能只是空白缓冲）。
    let first = *img.get_pixel(0, 0);
    assert!(img.pixels().any(|p| *p != first), "解出来的图不该是纯色");
}

#[test]
fn thumbnail_respects_the_requested_edge() {
    let bytes = std::fs::read(fixture()).unwrap();
    let thumb = macos_heif_thumb(&bytes, 32).expect("缩略图接口应该可用");
    let edge = thumb.width().max(thumb.height());
    assert!(edge <= 32, "长边 {edge} 超过了 32");
    assert!(edge >= 16, "缩略图不该缩到只剩几个像素：{edge}");
}

#[test]
fn thumbnail_pipeline_uses_the_system_decoder_end_to_end() {
    let bytes = std::fs::read(fixture()).unwrap();
    let (jpeg, w, h) = thumb_from_bytes(&bytes, 48).expect("缩略图管线应该能处理 HEIC");
    assert!(w.max(h) <= 48, "缩略图长边 {w}x{h} 超过 48");
    assert!(!jpeg.is_empty());
    // JPEG 头：FF D8 ... FF D9
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
}

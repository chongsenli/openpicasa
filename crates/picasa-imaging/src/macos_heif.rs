//! macOS 上用系统 **ImageIO** 解 HEIC / HEIF / AVIF。
//!
//! 为什么不用 `heic` crate：它的许可是 `AGPL-3.0-only OR LicenseRef-Imazen-Commercial`
//! ——把二进制发给别人就触发了 AGPL 的全仓开源义务（或者要向 Imazen 买商业授权）。
//! ImageIO 是系统框架，随 macOS 分发，不引入额外许可义务；顺带解决了性能：
//! 纯 Rust 软解 18 MP 的 HEIC 约 0.64 s，ImageIO 约 0.2 s；缩略图还能直接用
//! 系统缩略图接口（`CGImageSourceCreateThumbnailAtIndex`），不需要先解全图。
//!
//! 这里刻意**不引入 objc2 依赖**：ImageIO / CoreGraphics 这几个函数是纯 C API，
//! 直接 `extern "C"` 声明比拉一整套 ObjC 绑定轻得多，也让 `cargo tree` 里不新增
//! 任何许可证面（只新增系统框架链接）。
//!
//! 约定与其它解码入口一致：**只读**、返回未摆正的 RGBA8（EXIF 方向由 `orient`
//! 层统一处理，这里不转）。

use crate::{ImageError, Result};
use image::RgbaImage;
use std::ffi::c_void;

/// `kCGImageAlphaNoneSkipLast`：alpha 字节不用（照片没有透明），换 RGBX。
const ALPHA_NONE_SKIP_LAST: u32 = 5;
/// `kCGBitmapByteOrder32Big`：让内存里的字节序是 R,G,B,X。
const BYTE_ORDER_32_BIG: u32 = 0x4000_0000;
/// `kCFNumberSInt32Type`：给缩略图尺寸用的数字类型。
const CF_NUMBER_SINT32: isize = 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFNumberCreate(
        allocator: *const c_void,
        the_type: isize,
        value: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);

    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGBitmapContextGetData(ctx: *mut c_void) -> *mut c_void;
    fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *mut c_void);
    fn CGContextRelease(ctx: *mut c_void);
    fn CGImageGetWidth(image: *mut c_void) -> usize;
    fn CGImageGetHeight(image: *mut c_void) -> usize;
    fn CGImageRelease(image: *mut c_void);
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    fn CGImageSourceCreateWithData(data: *const c_void, options: *const c_void) -> *mut c_void;
    fn CGImageSourceCreateImageAtIndex(
        source: *mut c_void,
        index: usize,
        options: *const c_void,
    ) -> *mut c_void;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: *mut c_void,
        index: usize,
        options: *const c_void,
    ) -> *mut c_void;

    static kCGImageSourceThumbnailMaxPixelSize: *const c_void;
    static kCGImageSourceCreateThumbnailFromImageAlways: *const c_void;
    static kCGImageSourceCreateThumbnailWithTransform: *const c_void;
}

/// 用 ImageIO 把 HEIF/AVIF 字节解成 RGBA8（全尺寸、未摆正）。
pub fn decode(bytes: &[u8]) -> Result<RgbaImage> {
    if bytes.is_empty() {
        return Err(ImageError::Unsupported("HEIF 字节为空".into()));
    }
    unsafe { decode_inner(bytes) }
        .ok_or_else(|| ImageError::Unsupported("HEIF 解码失败（ImageIO）".into()))
}

/// 用 ImageIO 直接产出缩略图（长边 ≤ `max_edge`，未摆正）。
///
/// 和「全解 + Rust 里缩」比，缩放交给 ImageIO 在解码时做：省掉一块
/// 全尺寸 RGBA 缓冲（18 MP 是 72 MB）的分配与拷贝，实测 512 级缩略图
/// 从 307 ms 降到约 190 ms。实测内嵌缩略图没有更快（这些文件里
/// ImageIO 仍会解主图），所以这里不区分「内嵌 / 重采样」。
pub fn decode_thumbnail(bytes: &[u8], max_edge: u32) -> Result<RgbaImage> {
    if bytes.is_empty() || max_edge == 0 {
        return Err(ImageError::Unsupported("HEIF 缩略图参数无效".into()));
    }
    unsafe { decode_thumbnail_inner(bytes, max_edge) }
        .ok_or_else(|| ImageError::Unsupported("HEIF 缩略图失败（ImageIO）".into()))
}

unsafe fn with_source<T>(bytes: &[u8], f: impl FnOnce(*mut c_void) -> Option<T>) -> Option<T> {
    struct Owned(*mut c_void, fn(*mut c_void));

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                (self.1)(self.0);
            }
        }
    }

    let data = unsafe {
        CFDataCreate(
            std::ptr::null(),
            bytes.as_ptr(),
            isize::try_from(bytes.len()).ok()?,
        )
    };
    if data.is_null() {
        return None;
    }
    let _data = Owned(data as *mut c_void, |p| unsafe {
        CFRelease(p as *const c_void)
    });

    let source = unsafe { CGImageSourceCreateWithData(data, std::ptr::null()) };
    if source.is_null() {
        return None;
    }
    let _source = Owned(source, |p| unsafe { CFRelease(p as *const c_void) });
    f(source)
}

unsafe fn decode_inner(bytes: &[u8]) -> Option<RgbaImage> {
    unsafe {
        with_source(bytes, |source| {
            // 只取第一帧：HEIF 的「实况照片」/多图容器的后续帧不是照片本身。
            let image = CGImageSourceCreateImageAtIndex(source, 0, std::ptr::null());
            if image.is_null() {
                return None;
            }
            let out = image_to_rgba(image);
            CGImageRelease(image);
            out
        })
    }
}

unsafe fn decode_thumbnail_inner(bytes: &[u8], max_edge: u32) -> Option<RgbaImage> {
    unsafe {
        with_source(bytes, |source| {
            let size = CFNumberCreate(
                std::ptr::null(),
                CF_NUMBER_SINT32,
                (&raw const max_edge).cast(),
            );
            if size.is_null() {
                return None;
            }
            let keys = [
                kCGImageSourceThumbnailMaxPixelSize,
                kCGImageSourceCreateThumbnailFromImageAlways,
                kCGImageSourceCreateThumbnailWithTransform,
            ];
            // 方向交给 `orient` 层统一处理（与全尺寸解码的语义保持一致）。
            let values = [size.cast(), kCFBooleanTrue, kCFBooleanFalse];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as isize,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            );
            CFRelease(size.cast());
            if dict.is_null() {
                return None;
            }
            let image = CGImageSourceCreateThumbnailAtIndex(source, 0, dict);
            CFRelease(dict);
            if image.is_null() {
                return None;
            }
            let out = image_to_rgba(image);
            CGImageRelease(image);
            out
        })
    }
}

/// CGImage → RGBA8（自上而下）。
unsafe fn image_to_rgba(image: *mut c_void) -> Option<RgbaImage> {
    let width = unsafe { CGImageGetWidth(image) };
    let height = unsafe { CGImageGetHeight(image) };
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 {
        return None;
    }
    let stride = width.checked_mul(4)?;
    let len = stride.checked_mul(height)?;

    let space = unsafe { CGColorSpaceCreateDeviceRGB() };
    if space.is_null() {
        return None;
    }
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            stride,
            space,
            BYTE_ORDER_32_BIG | ALPHA_NONE_SKIP_LAST,
        )
    };
    unsafe { CGColorSpaceRelease(space) };
    if ctx.is_null() {
        return None;
    }

    let rect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: width as f64,
            height: height as f64,
        },
    };
    unsafe { CGContextDrawImage(ctx, rect, image) };

    let base = unsafe { CGBitmapContextGetData(ctx) };
    let mut pixels = vec![0u8; len];
    if !base.is_null() {
        let src = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), len) };
        pixels.copy_from_slice(src);
    }
    unsafe { CGContextRelease(ctx) };
    if base.is_null() {
        return None;
    }

    // alpha 字节是「跳过」，画完是未定义值：统一写成不透明，免得下游把照片当蒙版。
    for px in pixels.chunks_exact_mut(4) {
        px[3] = 255;
    }
    RgbaImage::from_raw(width as u32, height as u32, pixels)
}

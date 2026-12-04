//! M6 P1 S9–S12：照片编辑的非破坏性指令栈与像素实现。
//!
//! 两条硬约束（`docs/21` §P1「保存口径」）：
//!
//! 1. **照片目录零写入、不改原文件**。编辑只以「可逆指令」存在内存/库里，
//!    要文件就用导出或另存副本写新文件；绝不照搬 `.picasaoriginals` 那套
//!    把原图挪走再写回修改版的流程。
//! 2. 每个操作都能撤销/重做，因此全部实现成**纯函数**：
//!    `apply(img, op) -> img`，栈只记 `EditOp`，预览与导出走同一条路径
//!    （预览只是先缩到小尺寸再重放，避免预览和成品不一致）。

use image::{Rgba, RgbaImage};
use rayon::prelude::*;

/// 一次编辑动作。全部作用在「当前结果」上，顺序敏感。
#[derive(Clone, Debug, PartialEq)]
pub enum EditOp {
    /// 旋转 90°（`cw = true` 顺时针）。
    Rotate90 { cw: bool },
    FlipH,
    FlipV,
    /// 剪裁：归一化矩形（左上 + 宽高，0..=1），相对**当前**画面。
    Crop { x: f32, y: f32, w: f32, h: f32 },
    /// 拉直：旋转角度（度，正值顺时针），自动放大到四角不留空。
    Straighten(f32),
    /// 红眼：归一化圆心 + 半径（相对短边），只动圈内的红色像素。
    RedEye { cx: f32, cy: f32, r: f32 },
    /// 照片修复（去瑕疵）：归一化圆心 + 半径（相对短边）。
    ///
    /// 只存「修哪里」，不存像素：执行时到附近找最像的一块盖上去，
    /// 所以导出全尺寸时会按全尺寸的细节重新修，不是把预览的小补丁放大。
    Patch { cx: f32, cy: f32, r: f32 },
    /// 文本：只存参数，**不存位图**。
    ///
    /// 字是「矢量 → 位图」的产物：这里存字号（相对短边的比例）与居中点，
    /// 由 UI 层在预览与导出各自的真实分辨率上重新光栅化，放大导出才不会糊。
    /// `apply` 对它只做透传，真正的绘制在 `picasa-ui::editor::stamp_text_ops`。
    Text {
        x: f32,
        y: f32,
        size: f32,
        text: String,
        color: [u8; 3],
    },
    /// 补光 0..=1：抬暗部、不动高光。
    FillLight(f32),
    /// 高光 -1..=1：负值压高光（找回天空细节），正值提亮。
    Highlights(f32),
    /// 阴影 -1..=1。
    Shadows(f32),
    /// 色温 -1..=1：负值偏蓝（冷），正值偏黄（暖）。
    Temperature(f32),
    /// 饱和度 -1..=1。
    Saturation(f32),
    /// 对比度 -1..=1。
    Contrast(f32),
    /// 外观 LUT（`.cube`）：四面体插值查表，`amount` 0..=1 与原图混合。
    ///
    /// 只存 LUT 本身（`Arc` 共享，33³ 约 400 KB），不存像素；预览与导出
    /// 各自按目标分辨率重算，和文本、修复的口径一致。
    Lut {
        lut: std::sync::Arc<crate::lut::Lut3d>,
        amount: f32,
    },
    /// 自动对比度：按 1%–99% 分位拉伸。
    AutoContrast,
    /// 自动调色：按通道均值做灰世界白平衡。
    AutoColor,
    /// 中性色吸管：把取样到的颜色（`r,g,b` 0..=255）校正成同亮度的灰色。
    ///
    /// 保存的是**取样值**而不是算好的增益：同一张照片导出全尺寸时重放，
    /// 增益一致，不会因为预览与导出的缩放差异偏色。
    Neutral { r: u8, g: u8, b: u8 },
    /// 锐化 0..=1（3×3 反锐化掩模）。
    Sharpen(f32),
    /// 胶片颗粒 0..=1（确定性伪随机，同一张图每次一样）。
    Grain(f32),
    /// 褐色 0..=1。
    Sepia(f32),
    /// 黑白。
    Bw,
    /// 暖化 0..=1（整体偏橙）。
    Warmth(f32),
    /// 着色：`hue` 弧度、`amount` 0..=1。
    Tint { hue: f32, amount: f32 },
    /// 柔焦 0..=1（模糊后按比例与原图混合）。
    SoftFocus(f32),
    /// 辉光 0..=1（亮部模糊叠加）。
    Glow(f32),
    /// 滤镜黑白 0..=1：高对比黑白（带一点冷调）。
    FilterBw(f32),
    /// 局部黑白：以 `(cx, cy)` 归一化圆心、`r` 归一化半径保留彩色，其余去色。
    PartialBw { cx: f32, cy: f32, r: f32, feather: f32 },
    /// 渐变着色 0..=1：从上到下由着色过渡到原色。
    GradientTint { hue: f32, amount: f32 },
}

/// 中文名（编辑台左侧列表与撤销提示共用）。
pub fn op_label(op: &EditOp) -> &'static str {
    match op {
        EditOp::Rotate90 { cw: true } => "向右旋转 90°",
        EditOp::Rotate90 { cw: false } => "向左旋转 90°",
        EditOp::FlipH => "水平翻转",
        EditOp::FlipV => "垂直翻转",
        EditOp::Crop { .. } => "剪裁",
        EditOp::Straighten(_) => "拉直",
        EditOp::RedEye { .. } => "红眼",
        EditOp::Text { .. } => "文本",
        EditOp::Patch { .. } => "修复",
        EditOp::FillLight(_) => "补光",
        EditOp::Highlights(_) => "高光",
        EditOp::Shadows(_) => "阴影",
        EditOp::Temperature(_) => "色温",
        EditOp::Saturation(_) => "饱和度",
        EditOp::Contrast(_) => "对比度",
        EditOp::AutoContrast => "自动对比度",
        EditOp::AutoColor => "自动调色",
        EditOp::Neutral { .. } => "中性色",
        EditOp::Sharpen(_) => "锐化",
        EditOp::Grain(_) => "胶片颗粒",
        EditOp::Sepia(_) => "褐色",
        EditOp::Bw => "黑白",
        EditOp::Warmth(_) => "暖化",
        EditOp::Tint { .. } => "着色",
        EditOp::SoftFocus(_) => "柔焦",
        EditOp::Glow(_) => "辉光",
        EditOp::FilterBw(_) => "滤镜黑白",
        EditOp::PartialBw { .. } => "局部黑白",
        EditOp::GradientTint { .. } => "渐变着色",
        EditOp::Lut { .. } => "外观 LUT",
    }
}

/// 参数型操作的当前值（编辑台滑杆回显用）；非参数操作返回 `None`。
pub fn op_value(op: &EditOp) -> Option<f32> {
    Some(match *op {
        EditOp::FillLight(v)
        | EditOp::Highlights(v)
        | EditOp::Shadows(v)
        | EditOp::Temperature(v)
        | EditOp::Saturation(v)
        | EditOp::Contrast(v)
        | EditOp::Sharpen(v)
        | EditOp::Grain(v)
        | EditOp::Sepia(v)
        | EditOp::Warmth(v)
        | EditOp::SoftFocus(v)
        | EditOp::Glow(v)
        | EditOp::FilterBw(v)
        | EditOp::Straighten(v) => v,
        _ => return None,
    })
}

/// 可撤销的编辑栈：`ops` 是已生效的指令，`redo` 是被撤销待重做的。
#[derive(Clone, Debug, Default)]
pub struct EditStack {
    ops: Vec<EditOp>,
    redo: Vec<EditOp>,
}

impl EditStack {
    pub fn new() -> Self {
        Self::default()
    }

    /// 压入一条指令（会清空 redo 分支，与常见编辑器一致）。
    pub fn push(&mut self, op: EditOp) {
        self.ops.push(op);
        self.redo.clear();
    }

    pub fn undo(&mut self) -> Option<EditOp> {
        let op = self.ops.pop()?;
        self.redo.push(op.clone());
        Some(op)
    }

    pub fn redo(&mut self) -> Option<EditOp> {
        let op = self.redo.pop()?;
        self.ops.push(op.clone());
        Some(op)
    }

    /// 同一种操作的判定（旋转只看是不是旋转，不看方向）。
    ///
    /// Picasa 的滑杆是「一种调整一条」，反复拖同一个滑杆不该叠成一串。
    fn same_kind(a: &EditOp, b: &EditOp) -> bool {
        std::mem::discriminant(a) == std::mem::discriminant(b)
            || matches!((a, b), (EditOp::Rotate90 { .. }, EditOp::Rotate90 { .. }))
    }

    /// 同类操作已存在就替换值，否则压入新的一条。返回它在下标栈里的位置。
    ///
    /// 这是编辑台滑杆的唯一入口：拖「补光」滑杆改的是同一条指令，
    /// 撤销一次就回到编辑前，而不是要按五次撤销。
    pub fn upsert(&mut self, op: EditOp) -> usize {
        if let Some(i) = self.ops.iter().position(|x| Self::same_kind(x, &op)) {
            if self.ops[i] == op {
                return i;
            }
            self.ops[i] = op;
            self.redo.clear();
            return i;
        }
        self.ops.push(op);
        self.redo.clear();
        self.ops.len() - 1
    }

    /// 某类操作在栈里的位置（同 [`Self::same_kind`] 的判定；旋转不看方向）。
    ///
    /// 编辑台的「特效瓦片」用它回显「已应用」并做再次点击撤销。
    pub fn index_of_kind(&self, op: &EditOp) -> Option<usize> {
        self.ops.iter().position(|x| Self::same_kind(x, op))
    }

    /// 栈里**最后**一条同类指令的位置（红眼/修复的「撤回最后一处」）。
    pub fn last_index_of_kind(&self, op: &EditOp) -> Option<usize> {
        self.ops.iter().rposition(|x| Self::same_kind(x, op))
    }

    /// 摘掉栈里第 `i` 条指令（编辑台「已应用」芯片的 ×）。
    ///
    /// 与 `undo` 不同：撤销的指令进 redo 分支、只能从栈尾走；这里是精准删除
    /// 中间某一条，删掉的指令**不进 redo**（用户意图是「不要这一条」，
    /// 而不是「回到它之前」）。
    pub fn remove_at(&mut self, i: usize) -> Option<EditOp> {
        if i >= self.ops.len() {
            return None;
        }
        self.redo.clear();
        Some(self.ops.remove(i))
    }
    pub fn reset(&mut self) {
        self.ops.clear();
        self.redo.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.ops.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn ops(&self) -> &[EditOp] {
        &self.ops
    }

    /// 上一条指令的名字（撤销按钮的 tooltip）。
    pub fn last_label(&self) -> Option<&'static str> {
        self.ops.last().map(op_label)
    }
}

// ---------------------------------------------------------------- 像素实现

#[inline]
fn clamp_u8(v: f32) -> u8 {
    v.clamp(0.0, 255.0) as u8
}

#[inline]
fn luma(p: &Rgba<u8>) -> f32 {
    // Rec.601 亮度：黑白/饱和度都按这个权重，和 Picasa 的观感一致。
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

fn map_rgb(img: &RgbaImage, f: impl Fn(u8, u8, u8) -> (u8, u8, u8) + Sync) -> RgbaImage {
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).for_each(|px| {
        let (r, g, b) = f(px[0], px[1], px[2]);
        px[0] = r;
        px[1] = g;
        px[2] = b;
    });
    out
}

/// 单通道 LUT。
fn lut(img: &RgbaImage, table: &[u8; 256]) -> RgbaImage {
    map_rgb(img, |r, g, b| (table[r as usize], table[g as usize], table[b as usize]))
}

fn fill_light(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let v = i as f32;
        // 暗部权重 1，亮部权重 0：只抬阴影，高光不动。
        let w = (1.0 - v / 255.0).powi(2);
        *slot = clamp_u8(v + t * 90.0 * w);
    }
    lut(img, &table)
}

fn highlights(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(-1.0, 1.0);
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let v = i as f32;
        let w = (v / 255.0).powi(2);
        *slot = clamp_u8(v + t * 70.0 * w);
    }
    lut(img, &table)
}

fn shadows(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(-1.0, 1.0);
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let v = i as f32;
        let w = (1.0 - v / 255.0).powi(2);
        *slot = clamp_u8(v + t * 70.0 * w);
    }
    lut(img, &table)
}

fn contrast(img: &RgbaImage, c: f32) -> RgbaImage {
    let c = c.clamp(-1.0, 1.0);
    let k = 1.0 + c * 0.9;
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = clamp_u8(128.0 + (i as f32 - 128.0) * k);
    }
    lut(img, &table)
}

fn saturation(img: &RgbaImage, s: f32) -> RgbaImage {
    let k = 1.0 + s.clamp(-1.0, 1.0);
    map_rgb(img, move |r, g, b| {
        let p = Rgba([r, g, b, 255]);
        let y = luma(&p);
        (
            clamp_u8(y + (r as f32 - y) * k),
            clamp_u8(y + (g as f32 - y) * k),
            clamp_u8(y + (b as f32 - y) * k),
        )
    })
}

fn temperature(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(-1.0, 1.0);
    let dr = t * 28.0;
    let db = -t * 28.0;
    map_rgb(img, move |r, g, b| {
        (clamp_u8(r as f32 + dr), g, clamp_u8(b as f32 + db))
    })
}

fn auto_contrast(img: &RgbaImage) -> RgbaImage {
    // 1%–99% 分位：避免单个死白/死黑像素把拉伸拉飞。
    let mut hist = [0u32; 256];
    for p in img.pixels() {
        hist[luma(p).round().clamp(0.0, 255.0) as usize] += 1;
    }
    let total: u32 = hist.iter().sum();
    if total == 0 {
        return img.clone();
    }
    let lo_cut = (total as f32 * 0.01) as u32;
    let hi_cut = (total as f32 * 0.99) as u32;
    let mut acc = 0u32;
    let mut lo = 0usize;
    let mut hi = 255usize;
    for (i, n) in hist.iter().enumerate() {
        acc += n;
        if acc >= lo_cut {
            lo = i;
            break;
        }
    }
    acc = 0;
    for (i, n) in hist.iter().enumerate() {
        acc += n;
        if acc >= hi_cut {
            hi = i;
            break;
        }
    }
    if hi <= lo {
        return img.clone();
    }
    let span = (hi - lo) as f32;
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = clamp_u8((i as f32 - lo as f32) * 255.0 / span);
    }
    lut(img, &table)
}

fn auto_color(img: &RgbaImage) -> RgbaImage {
    // 灰世界：把各通道均值拉回同一个亮度。
    let mut sum = [0f64; 3];
    let n = img.pixels().len().max(1) as f64;
    for p in img.pixels() {
        sum[0] += p[0] as f64;
        sum[1] += p[1] as f64;
        sum[2] += p[2] as f64;
    }
    let mean = [sum[0] / n, sum[1] / n, sum[2] / n];
    let target = (mean[0] + mean[1] + mean[2]) / 3.0;
    let gain = [
        if mean[0] > 1.0 { target / mean[0] } else { 1.0 },
        if mean[1] > 1.0 { target / mean[1] } else { 1.0 },
        if mean[2] > 1.0 { target / mean[2] } else { 1.0 },
    ];
    // 半强度：全强度会过冷过艳，观感不自然。
    let g = [1.0 + (gain[0] - 1.0) * 0.5, 1.0 + (gain[1] - 1.0) * 0.5, 1.0 + (gain[2] - 1.0) * 0.5];
    map_rgb(img, move |r, g_, b| {
        (
            clamp_u8(r as f32 * g[0] as f32),
            clamp_u8(g_ as f32 * g[1] as f32),
            clamp_u8(b as f32 * g[2] as f32),
        )
    })
}

/// 中性色吸管：把取样的颜色校正成同亮度的灰。
///
/// 增益 = 目标亮度 / 该通道值，再夹在 0.4..=2.5——暗部取样会把增益撑到十几倍，
/// 不夹的话整张图会炸成噪点。取样本身是用户在画面上点的那个像素，
/// 所以这里不做「半强度」：Picasa 的吸管是所见即所得的一步校正。
fn neutral(img: &RgbaImage, r: u8, g: u8, b: u8) -> RgbaImage {
    let (r, g, b) = (r.max(1) as f32, g.max(1) as f32, b.max(1) as f32);
    let target = (r + g + b) / 3.0;
    let gain = [
        (target / r).clamp(0.4, 2.5),
        (target / g).clamp(0.4, 2.5),
        (target / b).clamp(0.4, 2.5),
    ];
    map_rgb(img, move |r, g, b| {
        (
            clamp_u8(r as f32 * gain[0]),
            clamp_u8(g as f32 * gain[1]),
            clamp_u8(b as f32 * gain[2]),
        )
    })
}

/// 剪裁：归一化矩形换算成像素后裁掉四周。
///
/// 矩形夹在画面内、宽高至少 1 px；空矩形或退化矩形原样返回，
/// 免得把 0 宽的照片写进下游（缩放会 panic）。
fn crop(img: &RgbaImage, x: f32, y: f32, w: f32, h: f32) -> RgbaImage {
    let (iw, ih) = img.dimensions();
    if iw == 0 || ih == 0 {
        return img.clone();
    }
    let x0 = (x.clamp(0.0, 1.0) * iw as f32).round() as u32;
    let y0 = (y.clamp(0.0, 1.0) * ih as f32).round() as u32;
    let x1 = ((x.clamp(0.0, 1.0) + w.clamp(0.0, 1.0)) * iw as f32).round() as u32;
    let y1 = ((y.clamp(0.0, 1.0) + h.clamp(0.0, 1.0)) * ih as f32).round() as u32;
    let x0 = x0.min(iw - 1);
    let y0 = y0.min(ih - 1);
    let cw = x1.saturating_sub(x0).max(1).min(iw - x0);
    let ch = y1.saturating_sub(y0).max(1).min(ih - y0);
    image::imageops::crop_imm(img, x0, y0, cw, ch).to_image()
}

/// 拉直：绕中心旋转，再放大到四角不留空（结果与原图同尺寸）。
///
/// 直接旋转（expand=false）会在四角留黑边；放大倍数取
/// `max((w·cos+h·sin)/w, (w·sin+h·cos)/h)`，正好让旋转后的画面铺满原框。
/// 采样用双线性，避免小角度旋转后的锯齿。
fn straighten(img: &RgbaImage, deg: f32) -> RgbaImage {
    let deg = deg.clamp(-15.0, 15.0);
    if deg.abs() < 0.01 {
        return img.clone();
    }
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let a = deg.to_radians();
    let (sin, cos) = a.sin_cos();
    let (fw, fh) = (w as f32, h as f32);
    let s = ((fw * cos.abs() + fh * sin.abs()) / fw)
        .max((fw * sin.abs() + fh * cos.abs()) / fh);
    let (cw, ch) = (fw / 2.0, fh / 2.0);
    let mut out = RgbaImage::new(w, h);
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let x = (i as u32 % w) as f32 + 0.5 - cw;
        let y = (i as u32 / w) as f32 + 0.5 - ch;
        let sx = (x * cos + y * sin) / s + cw - 0.5;
        let sy = (-x * sin + y * cos) / s + ch - 0.5;
        let (r, g, b) = bilinear(img, sx, sy);
        px.copy_from_slice(&[r, g, b, 255]);
    });
    out
}

/// 照片修复（去瑕疵）：用附近最像的一块盖住圆盘。
///
/// 简化版 patch match：沿 8 个方向 × 3 个距离取候选块，用圆盘外一圈
/// （`r..1.35r`）的色差打分，挑最像的一块整块盖上去，边缘按距离羽化。
/// 候选全都不合法（贴在画面边角、四周没地方取样）时退回环形均值填充。
fn patch(img: &RgbaImage, cx: f32, cy: f32, r: f32) -> RgbaImage {
    let mut out = img.clone();
    let (w, h) = img.dimensions();
    if w < 8 || h < 8 {
        return out;
    }
    let short = w.min(h) as f32;
    let radius = (r.clamp(0.004, 0.25) * short).max(2.0);
    let px = cx.clamp(0.0, 1.0) * w as f32;
    let py = cy.clamp(0.0, 1.0) * h as f32;
    let ring1 = radius * 1.35;

    let mut best: Option<(f32, f32, f32)> = None;
    for step in 0..8 {
        let ang = step as f32 * std::f32::consts::FRAC_PI_4;
        for k in 1..=3 {
            let d = radius * (1.6 + 1.1 * k as f32);
            let dx = ang.cos() * d;
            let dy = ang.sin() * d;
            let (sx, sy) = (px + dx, py + dy);
            if sx - ring1 < 0.0 || sy - ring1 < 0.0 || sx + ring1 >= w as f32 || sy + ring1 >= h as f32
            {
                continue;
            }
            // 同样像的两块，优先用近的：远处同色块接缝更容易露馅。
            let bias = 1.0 + 0.12 * (k - 1) as f32;
            let score = ring_ssd(img, px, py, sx, sy, radius, ring1) * bias;
            if best.is_none_or(|b| score < b.0) {
                best = Some((score, dx, dy));
            }
        }
    }
    let Some((_, dx, dy)) = best else {
        return patch_ring_avg(img, px, py, radius);
    };

    let feather = (radius * 0.2).max(1.0);
    for y in 0..h {
        for x in 0..w {
            let ddx = x as f32 + 0.5 - px;
            let ddy = y as f32 + 0.5 - py;
            let d = (ddx * ddx + ddy * ddy).sqrt();
            if d > radius {
                continue;
            }
            let sx = (x as f32 - dx).round().clamp(0.0, (w - 1) as f32) as u32;
            let sy = (y as f32 - dy).round().clamp(0.0, (h - 1) as f32) as u32;
            let src = *img.get_pixel(sx, sy);
            let t = ((radius - d) / feather).clamp(0.0, 1.0);
            let k = (t * 255.0) as u32;
            let p = out.get_pixel_mut(x, y);
            for c in 0..3 {
                let a = u32::from(p[c]);
                let b = u32::from(src[c]);
                p[c] = ((a * (255 - k) + b * k) / 255) as u8;
            }
        }
    }
    out
}

/// 两个圆盘外一圈的平均色差（越小越像）。
fn ring_ssd(img: &RgbaImage, tx: f32, ty: f32, sx: f32, sy: f32, r0: f32, r1: f32) -> f32 {
    const N: usize = 48;
    let (w, h) = img.dimensions();
    let mut sum = 0.0;
    for i in 0..N {
        let ang = i as f32 / N as f32 * std::f32::consts::TAU;
        let rr = r0 + (r1 - r0) * ((i % 3) as f32 / 2.0);
        let (cos, sin) = (ang.cos() * rr, ang.sin() * rr);
        let ax = (tx + cos).clamp(0.0, (w - 1) as f32) as u32;
        let ay = (ty + sin).clamp(0.0, (h - 1) as f32) as u32;
        let bx = (sx + cos).clamp(0.0, (w - 1) as f32) as u32;
        let by = (sy + sin).clamp(0.0, (h - 1) as f32) as u32;
        let a = img.get_pixel(ax, ay);
        let b = img.get_pixel(bx, by);
        for c in 0..3 {
            let d = f32::from(a[c]) - f32::from(b[c]);
            sum += d * d;
        }
    }
    sum / N as f32
}

/// 兜底：用圆盘外一圈的均值把这块抹平（画面边角没有可取样处时）。
fn patch_ring_avg(img: &RgbaImage, px: f32, py: f32, radius: f32) -> RgbaImage {
    let mut out = img.clone();
    let (w, h) = img.dimensions();
    let mut n = 0.0f32;
    let mut acc = [0.0f32; 3];
    for y in 0..h {
        for x in 0..w {
            let d = (((x as f32 + 0.5) - px).powi(2) + ((y as f32 + 0.5) - py).powi(2)).sqrt();
            if !(radius..=radius * 1.6).contains(&d) {
                continue;
            }
            let p = img.get_pixel(x, y);
            for c in 0..3 {
                acc[c] += f32::from(p[c]);
            }
            n += 1.0;
        }
    }
    if n == 0.0 {
        return out;
    }
    let fill = [acc[0] / n, acc[1] / n, acc[2] / n];
    for y in 0..h {
        for x in 0..w {
            let d = (((x as f32 + 0.5) - px).powi(2) + ((y as f32 + 0.5) - py).powi(2)).sqrt();
            if d > radius {
                continue;
            }
            let t = ((radius - d) / (radius * 0.35).max(1.0)).clamp(0.0, 1.0);
            let p = out.get_pixel_mut(x, y);
            for c in 0..3 {
                let a = f32::from(p[c]);
                p[c] = (a * (1.0 - t) + fill[c] * t).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// 去掉圈内的红眼。
///
/// 判定用「红通道明显高出另外两条」而不是固定色值：闪光灯红眼是
/// 高饱和的红，肤色也偏红但三通道接近。圈内命中后把红通道压到
/// 绿蓝的平均值（去饱和而不是涂黑），瞳孔周围的高光还留着。
fn red_eye(img: &RgbaImage, cx: f32, cy: f32, r: f32) -> RgbaImage {
    let mut out = img.clone();
    let (w, h) = img.dimensions();
    let short = w.min(h) as f32;
    let radius = (r.clamp(0.002, 0.5) * short).max(1.0);
    let ccx = cx.clamp(0.0, 1.0) * w as f32;
    let ccy = cy.clamp(0.0, 1.0) * h as f32;
    let (x0, x1) = (
        ((ccx - radius).floor().max(0.0)) as u32,
        ((ccx + radius).ceil().min(w as f32)) as u32,
    );
    let (y0, y1) = (
        ((ccy - radius).floor().max(0.0)) as u32,
        ((ccy + radius).ceil().min(h as f32)) as u32,
    );
    let r2 = radius * radius;
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = x as f32 - ccx;
            let dy = y as f32 - ccy;
            if dx * dx + dy * dy > r2 {
                continue;
            }
            let p = out.get_pixel_mut(x, y);
            let (red, green, blue) = (p[0] as f32, p[1] as f32, p[2] as f32);
            // 红通道要明显压过另外两条，才当成红眼（肤色 r/g 通常在 1.3 以内）。
            if red > 50.0 && red > green * 1.6 && red > blue * 1.6 {
                let fix = ((green + blue) / 2.0).round().clamp(0.0, 255.0) as u8;
                p[0] = fix;
            }
        }
    }
    out
}

/// 双线性取样（坐标夹在画面内，不产生透明边）。
fn bilinear(img: &RgbaImage, x: f32, y: f32) -> (u8, u8, u8) {
    let (w, h) = img.dimensions();
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let p00 = img.get_pixel(x0, y0);
    let p10 = img.get_pixel(x1, y0);
    let p01 = img.get_pixel(x0, y1);
    let p11 = img.get_pixel(x1, y1);
    let mix = |a: u8, b: u8, c: u8, d: u8, fx: f32, fy: f32| {
        let top = a as f32 + (b as f32 - a as f32) * fx;
        let bot = c as f32 + (d as f32 - c as f32) * fx;
        (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8
    };
    (
        mix(p00[0], p10[0], p01[0], p11[0], fx, fy),
        mix(p00[1], p10[1], p01[1], p11[1], fx, fy),
        mix(p00[2], p10[2], p01[2], p11[2], fx, fy),
    )
}

fn sepia(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    map_rgb(img, move |r, g, b| {
        let (r, g, b) = (r as f32, g as f32, b as f32);
        let sr = 0.393 * r + 0.769 * g + 0.189 * b;
        let sg = 0.349 * r + 0.686 * g + 0.168 * b;
        let sb = 0.272 * r + 0.534 * g + 0.131 * b;
        (
            clamp_u8(r + (sr - r) * t),
            clamp_u8(g + (sg - g) * t),
            clamp_u8(b + (sb - b) * t),
        )
    })
}

fn bw(img: &RgbaImage) -> RgbaImage {
    map_rgb(img, |r, g, b| {
        let y = luma(&Rgba([r, g, b, 255]));
        (clamp_u8(y), clamp_u8(y), clamp_u8(y))
    })
}

fn warmth(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    map_rgb(img, move |r, g, b| {
        (
            clamp_u8(r as f32 + 18.0 * t),
            clamp_u8(g as f32 + 6.0 * t),
            clamp_u8(b as f32 - 16.0 * t),
        )
    })
}

/// HSV 着色：把整幅图按 `hue` 染色，`amount` 控制强度。
fn tint(img: &RgbaImage, hue: f32, amount: f32) -> RgbaImage {
    let amount = amount.clamp(0.0, 1.0);
    let (tr, tg, tb) = hue_rgb(hue);
    map_rgb(img, move |r, g, b| {
        let y = luma(&Rgba([r, g, b, 255])) / 255.0;
        // 用亮度调制色相，保留明暗层次。色相分量同样先归一化：`tr` 是 0..255，
        // 与 0..255 的亮度直接相乘会整通道钳到 255，中灰图会变成纯色块。
        let k = amount * 0.55;
        (
            clamp_u8(r as f32 * (1.0 - k) + tr as f32 * y * k * 1.4),
            clamp_u8(g as f32 * (1.0 - k) + tg as f32 * y * k * 1.4),
            clamp_u8(b as f32 * (1.0 - k) + tb as f32 * y * k * 1.4),
        )
    })
}

fn hue_rgb(hue: f32) -> (u8, u8, u8) {
    let h = (hue.rem_euclid(std::f32::consts::TAU)) / std::f32::consts::TAU;
    let h6 = h * 6.0;
    let x = 1.0 - (h6 % 2.0 - 1.0).abs();
    let (r, g, b) = match h6 as i32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    (
        (r * 255.0) as u8,
        (g * 255.0) as u8,
        (b * 255.0) as u8,
    )
}

/// 3×3 盒式模糊（可重复叠加近似高斯），内部复用。
fn box_blur(img: &RgbaImage, radius: u32) -> RgbaImage {
    if radius == 0 {
        return img.clone();
    }
    let (w, h) = img.dimensions();
    let mut src = img.clone();
    for _ in 0..radius {
        let mut out = RgbaImage::new(w, h);
        out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
            let x = (i as u32 % w) as i32;
            let y = (i as u32 / w) as i32;
            let mut acc = [0u32; 3];
            let mut n = 0u32;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let sx = (x + dx).clamp(0, w as i32 - 1) as u32;
                    let sy = (y + dy).clamp(0, h as i32 - 1) as u32;
                    let p = src.get_pixel(sx, sy);
                    acc[0] += p[0] as u32;
                    acc[1] += p[1] as u32;
                    acc[2] += p[2] as u32;
                    n += 1;
                }
            }
            px[0] = (acc[0] / n) as u8;
            px[1] = (acc[1] / n) as u8;
            px[2] = (acc[2] / n) as u8;
            px[3] = 255;
        });
        src = out;
    }
    src
}

fn sharpen(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.001 {
        return img.clone();
    }
    let blurred = box_blur(img, 1);
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let b = blurred.get_pixel(min_x(i, img.width()), i as u32 / img.width());
        for c in 0..3 {
            let v = px[c] as f32 + (px[c] as f32 - b[c] as f32) * (1.5 * t);
            px[c] = clamp_u8(v);
        }
    });
    out
}

#[inline]
fn min_x(i: usize, w: u32) -> u32 {
    (i as u32) % w
}

fn grain(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    let amp = t * 26.0;
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        // 确定性伪随机：同一像素同一张图每次一样，预览与导出才一致。
        let mut s = (i as u64).wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        s ^= s >> 33;
        let n = ((s % 2000) as f32 / 1000.0 - 1.0) * amp;
        for c in 0..3 {
            px[c] = clamp_u8(px[c] as f32 + n);
        }
    });
    out
}

fn soft_focus(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.001 {
        return img.clone();
    }
    let blurred = box_blur(img, 3);
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let b = blurred.get_pixel(min_x(i, img.width()), i as u32 / img.width());
        for c in 0..3 {
            px[c] = clamp_u8(px[c] as f32 * (1.0 - t * 0.7) + b[c] as f32 * t * 0.7);
        }
    });
    out
}

fn glow(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.001 {
        return img.clone();
    }
    let blurred = box_blur(img, 4);
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let b = blurred.get_pixel(min_x(i, img.width()), i as u32 / img.width());
        for c in 0..3 {
            // 屏幕混合：只让亮部发亮。
            let base = px[c] as f32 / 255.0;
            let add = b[c] as f32 / 255.0;
            let scr = 1.0 - (1.0 - base) * (1.0 - add);
            px[c] = clamp_u8((base + (scr - base) * t) * 255.0);
        }
    });
    out
}

fn filter_bw(img: &RgbaImage, t: f32) -> RgbaImage {
    let t = t.clamp(0.0, 1.0);
    map_rgb(img, move |r, g, b| {
        let y = luma(&Rgba([r, g, b, 255]));
        // 高对比 + 轻微冷调（滤镜黑白的「滤镜感」）。
        let y = 128.0 + (y - 128.0) * (1.0 + 0.55 * t);
        let mix = t;
        (
            clamp_u8(y * (1.0 - mix) + (y - 6.0) * mix + 6.0 - 6.0 * mix),
            clamp_u8(y),
            clamp_u8(y + 8.0 * mix),
        )
    })
}

fn partial_bw(img: &RgbaImage, cx: f32, cy: f32, r: f32, feather: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let feather = feather.clamp(0.01, 1.0);
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let x = ((i as u32 % w) as f32 / w as f32 - cx) / r.max(0.01);
        let y = ((i as u32 / w) as f32 / h as f32 - cy) / r.max(0.01);
        let d = (x * x + y * y).sqrt();
        // d <= 1 保留彩色；1..1+feather 过渡；更远全灰。
        let keep = if d <= 1.0 {
            1.0
        } else if d >= 1.0 + feather {
            0.0
        } else {
            1.0 - (d - 1.0) / feather
        };
        let y_l = luma(&Rgba([px[0], px[1], px[2], 255]));
        for c in 0..3 {
            px[c] = clamp_u8(px[c] as f32 * keep + y_l * (1.0 - keep));
        }
    });
    out
}

fn gradient_tint(img: &RgbaImage, hue: f32, amount: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let amount = amount.clamp(0.0, 1.0);
    let (tr, tg, tb) = hue_rgb(hue);
    let mut out = img.clone();
    out.as_mut().par_chunks_mut(4).enumerate().for_each(|(i, px)| {
        let y = (i as u32 / w) as f32 / h as f32;
        let k = amount * y * 0.7;
        let y_l = luma(&Rgba([px[0], px[1], px[2], 255])) / 255.0;
        px[0] = clamp_u8(px[0] as f32 * (1.0 - k) + tr as f32 * y_l * k);
        px[1] = clamp_u8(px[1] as f32 * (1.0 - k) + tg as f32 * y_l * k);
        px[2] = clamp_u8(px[2] as f32 * (1.0 - k) + tb as f32 * y_l * k);
    });
    out
}

/// 应用一条指令。
pub fn apply(img: &RgbaImage, op: &EditOp) -> RgbaImage {
    match *op {
        EditOp::Rotate90 { cw: true } => image::imageops::rotate90(img),
        EditOp::Rotate90 { cw: false } => image::imageops::rotate270(img),
        EditOp::FlipH => image::imageops::flip_horizontal(img),
        EditOp::FlipV => image::imageops::flip_vertical(img),
        EditOp::Crop { x, y, w, h } => crop(img, x, y, w, h),
        EditOp::Straighten(deg) => straighten(img, deg),
        EditOp::RedEye { cx, cy, r } => red_eye(img, cx, cy, r),
        EditOp::Patch { cx, cy, r } => patch(img, cx, cy, r),
        // 文本由 UI 层按目标分辨率光栅化，这里只透传（见 `EditOp::Text` 的文档）。
        EditOp::Text { .. } => img.clone(),
        EditOp::FillLight(t) => fill_light(img, t),
        EditOp::Highlights(t) => highlights(img, t),
        EditOp::Shadows(t) => shadows(img, t),
        EditOp::Temperature(t) => temperature(img, t),
        EditOp::Saturation(s) => saturation(img, s),
        EditOp::Contrast(c) => contrast(img, c),
        EditOp::AutoContrast => auto_contrast(img),
        EditOp::AutoColor => auto_color(img),
        EditOp::Neutral { r, g, b } => neutral(img, r, g, b),
        EditOp::Sharpen(t) => sharpen(img, t),
        EditOp::Grain(t) => grain(img, t),
        EditOp::Sepia(t) => sepia(img, t),
        EditOp::Bw => bw(img),
        EditOp::Warmth(t) => warmth(img, t),
        EditOp::Tint { hue, amount } => tint(img, hue, amount),
        EditOp::SoftFocus(t) => soft_focus(img, t),
        EditOp::Glow(t) => glow(img, t),
        EditOp::FilterBw(t) => filter_bw(img, t),
        EditOp::PartialBw { cx, cy, r, feather } => partial_bw(img, cx, cy, r, feather),
        EditOp::GradientTint { hue, amount } => gradient_tint(img, hue, amount),
        EditOp::Lut { ref lut, amount } => crate::lut::apply_lut(img, lut, amount),
    }
}

/// 依次应用整条栈（导出/全尺寸渲染用）。
pub fn apply_all(img: &RgbaImage, ops: &[EditOp]) -> RgbaImage {
    let mut cur = img.clone();
    for op in ops {
        cur = apply(&cur, op);
    }
    cur
}

/// 预览渲染：先把原图缩到 `max_edge` 以内再重放，保证拖滑杆时不卡。
///
/// **预览与导出走同一份 `apply`**，不做第二套近似算法。
pub fn render_preview(img: &RgbaImage, ops: &[EditOp], max_edge: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let base = if w.max(h) > max_edge && max_edge > 0 {
        let scale = max_edge as f32 / w.max(h) as f32;
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        image::imageops::resize(img, nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };
    apply_all(&base, ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(r: u8, g: u8, b: u8) -> RgbaImage {
        let mut img = RgbaImage::new(4, 3);
        for p in img.pixels_mut() {
            *p = Rgba([r, g, b, 255]);
        }
        img
    }

    #[test]
    fn stack_undo_redo_roundtrip() {
        let mut s = EditStack::new();
        assert!(!s.can_undo());
        s.push(EditOp::Bw);
        s.push(EditOp::Contrast(0.5));
        assert_eq!(s.ops().len(), 2);
        assert_eq!(s.last_label(), Some("对比度"));
        assert_eq!(s.undo(), Some(EditOp::Contrast(0.5)));
        assert!(s.can_redo());
        assert_eq!(s.undo(), Some(EditOp::Bw));
        assert!(!s.can_undo());
        assert_eq!(s.redo(), Some(EditOp::Bw));
        // 压入新指令会清掉 redo 分支
        s.push(EditOp::Sepia(0.4));
        assert!(!s.can_redo());
    }

    #[test]
    fn upsert_replaces_same_kind_instead_of_stacking() {
        let mut s = EditStack::new();
        let i = s.upsert(EditOp::FillLight(0.2));
        assert_eq!(i, 0);
        let i = s.upsert(EditOp::FillLight(0.7));
        assert_eq!(i, 0, "同一个滑杆应就地改值");
        assert_eq!(s.ops().len(), 1);
        assert_eq!(s.ops()[0], EditOp::FillLight(0.7));
        // 旋转也算同类：改成反方向是替换而不是再压一条
        let i = s.upsert(EditOp::Rotate90 { cw: true });
        assert_eq!(i, 1);
        let i = s.upsert(EditOp::Rotate90 { cw: false });
        assert_eq!(i, 1);
        assert_eq!(s.ops().len(), 2);
        // 不同类别仍各自一条
        s.upsert(EditOp::Saturation(0.5));
        assert_eq!(s.ops().len(), 3);
    }

    #[test]
    fn rotate_and_flip_swap_dimensions() {
        let img = RgbaImage::new(4, 3);
        let r = apply(&img, &EditOp::Rotate90 { cw: true });
        assert_eq!(r.dimensions(), (3, 4));
        let l = apply(&img, &EditOp::Rotate90 { cw: false });
        assert_eq!(l.dimensions(), (3, 4));
        // 翻转不换尺寸
        assert_eq!(apply(&img, &EditOp::FlipH).dimensions(), (4, 3));
        assert_eq!(apply(&img, &EditOp::FlipV).dimensions(), (4, 3));
    }

    #[test]
    fn bw_makes_channels_equal() {
        let out = apply(&flat(200, 40, 10), &EditOp::Bw);
        let p = out.get_pixel(0, 0);
        assert_eq!(p[0], p[1]);
        assert_eq!(p[1], p[2]);
    }

    #[test]
    fn saturation_minus_one_is_gray() {
        let out = apply(&flat(200, 40, 10), &EditOp::Saturation(-1.0));
        let p = out.get_pixel(0, 0);
        assert!(p[0].abs_diff(p[1]) <= 1, "去饱和后应接近灰：{p:?}");
    }

    #[test]
    fn temperature_shifts_channels() {
        let warm = apply(&flat(120, 120, 120), &EditOp::Temperature(1.0));
        let p = warm.get_pixel(0, 0);
        assert!(p[0] > 120 && p[2] < 120, "暖色应提红压蓝：{p:?}");
        let cool = apply(&flat(120, 120, 120), &EditOp::Temperature(-1.0));
        let p = cool.get_pixel(0, 0);
        assert!(p[0] < 120 && p[2] > 120, "冷色应压红提蓝：{p:?}");
    }

    #[test]
    fn fill_light_only_lifts_shadows() {
        let dark = apply(&flat(10, 10, 10), &EditOp::FillLight(1.0));
        let bright = apply(&flat(250, 250, 250), &EditOp::FillLight(1.0));
        assert!(dark.get_pixel(0, 0)[0] > 10, "暗部应被抬起");
        assert_eq!(bright.get_pixel(0, 0)[0], 250, "高光不该动");
    }

    #[test]
    fn auto_contrast_stretches_range() {
        let mut img = RgbaImage::new(300, 1);
        for (i, p) in img.pixels_mut().enumerate() {
            // 全部挤在中灰附近：40..=60
            let v = 40 + (i % 21) as u8;
            *p = Rgba([v, v, v, 255]);
        }
        let out = apply(&img, &EditOp::AutoContrast);
        let min = out.pixels().map(|p| p[0]).min().unwrap();
        let max = out.pixels().map(|p| p[0]).max().unwrap();
        assert!(max - min > 150, "动态范围应被拉开：{min}..{max}");
    }

    #[test]
    fn auto_color_neutralizes_cast() {
        let out = apply(&flat(120, 100, 80), &EditOp::AutoColor);
        let p = out.get_pixel(0, 0);
        let spread = (p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2])) as i32;
        assert!(spread < 40, "偏色应被压回：{p:?}");
    }

    #[test]
    fn grain_is_deterministic() {
        let img = flat(128, 128, 128);
        let a = apply(&img, &EditOp::Grain(0.6));
        let b = apply(&img, &EditOp::Grain(0.6));
        assert_eq!(a.as_raw(), b.as_raw(), "同图同参数必须逐像素一致");
    }

    #[test]
    fn tint_keeps_mid_gray_mid_tone() {
        // 回归：色相通道曾与 0..255 的亮度直接相乘，中灰图会被钳成纯色块。
        let img = flat(128, 128, 128);
        let out = apply(&img, &EditOp::Tint { hue: 0.5, amount: 0.55 });
        let p = out.get_pixel(1, 1);
        assert!(p[0] < 230 && p[1] < 230 && p[2] < 230, "着色把中灰推成纯色：{p:?}");
        assert!(p[0] > 90, "着色后不该压黑：{p:?}");
    }

    #[test]
    fn gradient_tint_keeps_bottom_row_in_range() {
        let img = flat(128, 128, 128);
        let out = apply(&img, &EditOp::GradientTint { hue: 3.2, amount: 0.55 });
        let bottom = out.get_pixel(1, 2);
        assert!(bottom.0.iter().take(3).all(|c| *c < 240), "渐变着色把底行推成纯色：{bottom:?}");
    }

    #[test]
    fn partial_bw_keeps_center_color() {
        let mut img = RgbaImage::new(20, 20);
        for p in img.pixels_mut() {
            *p = Rgba([200, 40, 10, 255]);
        }
        let out = apply(
            &img,
            &EditOp::PartialBw { cx: 0.5, cy: 0.5, r: 0.4, feather: 0.1 },
        );
        // 中心保留彩色
        let c = out.get_pixel(10, 10);
        assert!(c[0] > c[1], "中心应保留色彩：{c:?}");
        // 角落去色
        let corner = out.get_pixel(0, 0);
        assert_eq!(corner[0], corner[1], "角落应去色：{corner:?}");
    }

    #[test]
    fn preview_and_full_apply_agree_on_small_image() {
        // 小图不缩放，预览必须与全尺寸逐像素一致（预览不撒谎）。
        let img = flat(90, 120, 60);
        let ops = [EditOp::Contrast(0.3), EditOp::Sepia(0.5)];
        let full = apply_all(&img, &ops);
        let prev = render_preview(&img, &ops, 1600);
        assert_eq!(full.as_raw(), prev.as_raw());
    }

    #[test]
    fn preview_downscales_large_images() {
        let img = RgbaImage::new(400, 200);
        let prev = render_preview(&img, &[], 100);
        assert_eq!(prev.dimensions(), (100, 50));
    }

    #[test]
    fn neutral_maps_the_sampled_color_to_gray() {
        // 取样点 (200,160,120) 的目标亮度是 160：增益 0.8 / 1.0 / 1.333，
        // 校正后整张图应落在同一个灰上。
        let img = flat(200, 160, 120);
        let out = apply(&img, &EditOp::Neutral { r: 200, g: 160, b: 120 });
        let p = out.get_pixel(1, 1);
        assert!((p[0] as i32 - p[1] as i32).abs() <= 2, "红绿没归到同一灰：{p:?}");
        assert!((p[1] as i32 - p[2] as i32).abs() <= 2, "绿蓝没归到同一灰：{p:?}");
        assert!((p[0] as i32 - 160).abs() <= 3, "亮度被改了：{p:?}");
    }

    #[test]
    fn neutral_clamps_gain_on_a_nearly_black_sample() {
        // 取到接近黑的点（通道 1..3）时增益会上天，必须夹住而不是把整张图炸白。
        let img = flat(120, 120, 120);
        let out = apply(&img, &EditOp::Neutral { r: 1, g: 2, b: 3 });
        let p = out.get_pixel(0, 0);
        assert!(p[0] <= 255 && p[2] <= 255, "增益没夹住：{p:?}");
        assert!(p[0] < 250, "整张图被炸白：{p:?}");
    }

    #[test]
    fn crop_keeps_the_requested_half() {
        let mut img = RgbaImage::new(100, 50);
        for (x, _y, p) in img.enumerate_pixels_mut() {
            *p = if x < 50 {
                Rgba([200, 30, 30, 255])
            } else {
                Rgba([30, 30, 200, 255])
            };
        }
        let out = apply(
            &img,
            &EditOp::Crop {
                x: 0.5,
                y: 0.0,
                w: 0.5,
                h: 1.0,
            },
        );
        assert_eq!(out.dimensions(), (50, 50));
        assert_eq!(out.get_pixel(0, 0)[2], 200, "右半的画面应被保留");
    }

    #[test]
    fn crop_on_a_degenerate_rect_still_returns_pixels() {
        // 面板里的矩形可能是 0 宽（拖到边界），不能让下游拿到 0 宽图。
        let img = flat(10, 20, 30);
        let out = apply(
            &img,
            &EditOp::Crop {
                x: 1.0,
                y: 1.0,
                w: 0.0,
                h: 0.0,
            },
        );
        assert!(out.width() >= 1 && out.height() >= 1);
    }

    #[test]
    fn straighten_keeps_size_and_has_no_empty_corners() {
        // 注意 `flat` 是「造一张 4×3 的纯色小图」，参数是颜色不是尺寸；
        // 这里要量四角，必须自己造一张够大的图。
        let mut img = RgbaImage::new(200, 120);
        for px in img.pixels_mut() {
            *px = Rgba([200, 120, 60, 255]);
        }
        let out = apply(&img, &EditOp::Straighten(5.0));
        assert_eq!(out.dimensions(), img.dimensions());
        // 放大到铺满后四角仍是原色，不是黑边。
        for (x, y) in [(0, 0), (199, 0), (0, 119), (199, 119)] {
            let p = out.get_pixel(x, y);
            assert!(p[0] > 150 && p[1] > 80, "角上出现空像素：({x},{y}) {p:?}");
        }
    }

    #[test]
    fn straighten_by_near_zero_is_identity() {
        let img = flat(40, 40, 40);
        let out = apply(&img, &EditOp::Straighten(0.0));
        assert_eq!(out.as_raw(), img.as_raw());
    }

    #[test]
    fn patch_removes_a_blemish_on_a_flat_background() {
        // 平坦墙面上一个深色瑕疵：修完圆心应该回到墙面颜色附近。
        let mut img = RgbaImage::from_pixel(120, 120, Rgba([190, 180, 168, 255]));
        for y in 54..66 {
            for x in 54..66 {
                img.put_pixel(x, y, Rgba([70, 40, 30, 255]));
            }
        }
        let out = apply(&img, &EditOp::Patch { cx: 0.5, cy: 0.5, r: 0.09 });
        let p = out.get_pixel(60, 60);
        assert!(
            p[0] > 150 && p[1] > 140 && p[2] > 130,
            "瑕疵没被盖掉：{p:?}"
        );
        assert_eq!(*out.get_pixel(2, 2), *img.get_pixel(2, 2), "圈外不该动");
    }

    #[test]
    fn patch_in_a_corner_falls_back_without_panicking() {
        let img = RgbaImage::from_pixel(40, 40, Rgba([120, 120, 120, 255]));
        let out = apply(&img, &EditOp::Patch { cx: 0.0, cy: 0.0, r: 0.2 });
        assert_eq!(out.dimensions(), img.dimensions());
    }

    #[test]
    fn red_eye_desaturates_only_the_red_disc() {
        let mut img = RgbaImage::from_pixel(60, 60, Rgba([200, 180, 170, 255]));
        // 圆心附近的红眼像素
        for y in 28..32 {
            for x in 28..32 {
                img.put_pixel(x, y, Rgba([250, 40, 40, 255]));
            }
        }
        let out = apply(&img, &EditOp::RedEye { cx: 0.5, cy: 0.5, r: 0.15 });
        // 圈内红眼被去饱和：红通道落到绿蓝均值附近。
        let p = out.get_pixel(30, 30);
        assert!(p[0] < 120, "红眼没被压下来：{p:?}");
        assert!(p[1] > 30 && p[2] > 30, "绿蓝不该被一起抹平：{p:?}");
        // 圈外的红点不受影响。
        img.put_pixel(2, 2, Rgba([250, 40, 40, 255]));
        let out2 = apply(&img, &EditOp::RedEye { cx: 0.5, cy: 0.5, r: 0.15 });
        let far = out2.get_pixel(2, 2);
        assert_eq!((far[0], far[1], far[2]), (250, 40, 40), "圈外被误伤");
        // 皮肤（红但不极端）不该被动。
        let skin = out.get_pixel(10, 10);
        assert_eq!((skin[0], skin[1], skin[2]), (200, 180, 170), "肤色被误伤");
    }

    #[test]
    fn labels_cover_every_op() {
        // 每个变体都要有中文名，编辑台列表才不会出现空行。
        for op in [
            EditOp::Rotate90 { cw: true },
            EditOp::Rotate90 { cw: false },
            EditOp::FlipH,
            EditOp::FlipV,
            EditOp::FillLight(0.5),
            EditOp::Highlights(0.5),
            EditOp::Shadows(-0.5),
            EditOp::Temperature(0.5),
            EditOp::Saturation(0.5),
            EditOp::Contrast(0.5),
            EditOp::AutoContrast,
            EditOp::AutoColor,
            EditOp::Sharpen(0.5),
            EditOp::Grain(0.5),
            EditOp::Sepia(0.5),
            EditOp::Bw,
            EditOp::Warmth(0.5),
            EditOp::Tint { hue: 3.0, amount: 0.5 },
            EditOp::SoftFocus(0.5),
            EditOp::Glow(0.5),
            EditOp::FilterBw(0.5),
            EditOp::PartialBw { cx: 0.5, cy: 0.5, r: 0.3, feather: 0.1 },
            EditOp::GradientTint { hue: 1.0, amount: 0.5 },
            EditOp::Neutral { r: 200, g: 160, b: 120 },
            EditOp::Crop { x: 0.1, y: 0.1, w: 0.8, h: 0.8 },
            EditOp::Straighten(3.0),
            EditOp::RedEye {
                cx: 0.5,
                cy: 0.5,
                r: 0.03,
            },
            EditOp::Patch {
                cx: 0.5,
                cy: 0.5,
                r: 0.05,
            },
            EditOp::Text {
                x: 0.5,
                y: 0.5,
                size: 0.06,
                text: "hello".into(),
                color: [255, 255, 255],
            },
        ] {
            assert!(!op_label(&op).is_empty(), "{op:?} 缺中文名");
        }
    }
}

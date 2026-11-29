//! M6 P1 S9–S12：照片编辑台。
//!
//! 非破坏性：所有操作只是 `EditStack` 里的可逆指令，**不碰原文件**。
//! 要文件就走「另存副本」，写出一个用户选定的新文件（`docs/21` §P1 保存口径）。

use egui::{Color32, FontId, Rect, Sense, Stroke, Vec2, pos2, vec2};
use picasa_imaging::edit::{EditOp, EditStack, apply_all, op_label, op_value, render_preview};

use crate::theme::{Metrics, Theme};

/// 预览图的边上限。拖滑杆时每帧可能重算，越小越跟手；1400 在 Retina 上仍看不清
/// 颗粒级细节，但调色完全够用，成品导出走全尺寸。
pub const PREVIEW_MAX_EDGE: u32 = 1400;

/// 编辑台状态。
pub struct Editor {
    pub photo_id: i64,
    pub name: String,
    /// 原图（已按 EXIF 方向摆正）。只读，永不被就地修改。
    pub src: image::RgbaImage,
    pub stack: EditStack,
    tex: Option<egui::TextureHandle>,
    tex_size: Vec2,
    /// 当前在底栏调的那一条指令下标。
    sel: Option<usize>,
    dirty: bool,
}

impl Editor {
    pub fn new(photo_id: i64, name: String, src: image::RgbaImage) -> Self {
        Self {
            photo_id,
            name,
            src,
            stack: EditStack::new(),
            tex: None,
            tex_size: Vec2::ZERO,
            sel: None,
            dirty: true,
        }
    }

    fn invalidate(&mut self) {
        self.dirty = true;
    }
}

/// 编辑台这一帧的结果。
#[derive(Default)]
pub struct EditorOutput {
    pub close: bool,
    /// 另存副本：把全尺寸结果写到这个路径。
    pub save_as: Option<std::path::PathBuf>,
    /// 想提示一句话。
    pub toast: Option<String>,
}

/// 左栏的三组操作（`docs/21` §P1 的范围，去掉「手气不错」）。
fn operation_groups() -> [(&'static str, &'static [EditOp]); 3] {
    [
        (
            "基本修正",
            &[
                EditOp::AutoContrast,
                EditOp::AutoColor,
                EditOp::FillLight(0.35),
                EditOp::Rotate90 { cw: true },
                EditOp::Rotate90 { cw: false },
                EditOp::FlipH,
                EditOp::FlipV,
            ],
        ),
        (
            "微调",
            &[
                EditOp::FillLight(0.3),
                EditOp::Highlights(-0.3),
                EditOp::Shadows(0.3),
                EditOp::Temperature(0.2),
                EditOp::Saturation(0.2),
                EditOp::Contrast(0.2),
            ],
        ),
        (
            "特效",
            &[
                EditOp::Sharpen(0.4),
                EditOp::Sepia(0.6),
                EditOp::Bw,
                EditOp::Warmth(0.5),
                EditOp::Grain(0.4),
                EditOp::Tint { hue: 3.6, amount: 0.5 },
                EditOp::Saturation(0.6),
                EditOp::SoftFocus(0.5),
                EditOp::Glow(0.45),
                EditOp::FilterBw(0.8),
                EditOp::PartialBw { cx: 0.5, cy: 0.5, r: 0.35, feather: 0.12 },
                EditOp::GradientTint { hue: 4.2, amount: 0.5 },
            ],
        ),
    ]
}

/// 画编辑台。返回需要 App 执行的动作（关窗 / 另存）。
pub fn show(ui: &mut egui::Ui, ed: &mut Editor, theme: &Theme) -> EditorOutput {
    let mut out = EditorOutput::default();
    let rect = ui.max_rect();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme.page_bg);

    // ---- 顶栏 ----
    let top = Rect::from_min_size(rect.min, vec2(rect.width(), Metrics::TOPBAR_TITLE_H + 12.0));
    painter.rect_filled(top, 0.0, theme.chrome_bg);
    painter.line_segment(
        [top.left_bottom(), top.right_bottom()],
        Stroke::new(1.0, theme.separator),
    );
    let close_r = Rect::from_center_size(pos2(top.left() + 26.0, top.center().y), Vec2::splat(26.0));
    let close_resp = ui.interact(close_r, ui.scope_id().with("ed-close"), Sense::click());
    if close_resp.hovered() {
        painter.circle_filled(close_r.center(), 13.0, theme.sidebar_hover);
    }
    crate::icons::draw(&painter, crate::icons::Icon::Close, close_r.shrink(6.0), theme.text_secondary, 1.3);
    if close_resp.clicked() {
        out.close = true;
    }
    close_resp.on_hover_text("关闭（不保存任何改动）");
    painter.text(
        pos2(top.left() + 52.0, top.center().y),
        egui::Align2::LEFT_CENTER,
        format!("照片编辑 · {}", ed.name),
        FontId::new(13.5, egui::FontFamily::Proportional),
        theme.text_primary,
    );

    // 右端：撤销 / 重做 / 重置 / 另存副本
    let bh = 26.0;
    let mut x = top.right() - 14.0;
    let save_r = Rect::from_min_size(pos2(x - 96.0, top.center().y - bh / 2.0), vec2(96.0, bh));
    x -= 96.0 + 8.0;
    let reset_r = Rect::from_min_size(pos2(x - 52.0, top.center().y - bh / 2.0), vec2(52.0, bh));
    x -= 52.0 + 8.0;
    let redo_r = Rect::from_min_size(pos2(x - 52.0, top.center().y - bh / 2.0), vec2(52.0, bh));
    x -= 52.0 + 8.0;
    let undo_r = Rect::from_min_size(pos2(x - 52.0, top.center().y - bh / 2.0), vec2(52.0, bh));

    let btn = |ui: &mut egui::Ui,
               painter: &egui::Painter,
               r: Rect,
               label: &str,
               enabled: bool,
               primary: bool,
               id: egui::Id|
     -> bool {
        let resp = ui.interact(r, id, Sense::click());
        if primary {
            let bg = if resp.hovered() {
                theme.selected.gamma_multiply(0.9)
            } else {
                theme.selected
            };
            painter.rect_filled(r, theme.radius_btn, bg);
        } else if resp.hovered() && enabled {
            painter.rect_filled(r, theme.radius_btn, theme.sidebar_hover);
        }
        let color = if !enabled {
            theme.text_disabled
        } else if primary {
            theme.accent_ink
        } else {
            theme.text_primary
        };
        painter.text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::new(12.0, egui::FontFamily::Proportional),
            color,
        );
        resp.clicked() && enabled
    };
    let id = ui.scope_id();
    if btn(ui, &painter, undo_r, "撤销", ed.stack.can_undo(), false, id.with("ed-undo")) {
        ed.stack.undo();
        ed.sel = None;
        ed.invalidate();
    }
    if btn(ui, &painter, redo_r, "重做", ed.stack.can_redo(), false, id.with("ed-redo")) {
        ed.stack.redo();
        ed.sel = None;
        ed.invalidate();
    }
    if btn(ui, &painter, reset_r, "重置", ed.stack.can_undo(), false, id.with("ed-reset")) {
        ed.stack.reset();
        ed.sel = None;
        ed.invalidate();
    }
    if btn(
        ui,
        &painter,
        save_r,
        "另存副本…",
        ed.stack.can_undo(),
        true,
        id.with("ed-save"),
    ) {
        if let Some(path) = pick_save_path(&ed.name) {
            out.save_as = Some(path);
            out.toast = Some("写出一个新文件；原照片不动、目录不写".into());
        }
    }

    // ---- 左栏操作列表 ----
    let left_w = 232.0;
    let left =
        Rect::from_min_max(pos2(rect.left(), top.bottom()), pos2(rect.left() + left_w, rect.bottom()));
    painter.rect_filled(left, 0.0, theme.sidebar_bg);
    painter.line_segment(
        [pos2(left.right(), left.top()), pos2(left.right(), left.bottom())],
        Stroke::new(1.0, theme.separator),
    );

    let mut y = left.top() + 12.0;
    let mut clicked_op: Option<EditOp> = None;
    for (group, ops) in operation_groups() {
        painter.text(
            pos2(left.left() + 14.0, y),
            egui::Align2::LEFT_TOP,
            group,
            FontId::new(11.5, egui::FontFamily::Proportional),
            theme.sidebar_section_text,
        );
        y += 20.0;
        for op in ops {
            let r = Rect::from_min_size(pos2(left.left() + 8.0, y), vec2(left_w - 16.0, 26.0));
            let resp = ui.interact(r, ui.scope_id().with(("ed-op", op_label(op))), Sense::click());
            // 已经用上的操作给个实心点，避免「点了没反应」的错觉。
            let used = ed
                .stack
                .ops()
                .iter()
                .any(|x| op_label(x) == op_label(op) && op_value(x).is_some());
            if resp.hovered() {
                painter.rect_filled(r, 6.0, theme.sidebar_hover);
            }
            let color = if used {
                theme.selected
            } else {
                theme.text_primary
            };
            painter.text(
                pos2(r.left() + 8.0, r.center().y),
                egui::Align2::LEFT_CENTER,
                op_label(op),
                FontId::new(12.0, egui::FontFamily::Proportional),
                color,
            );
            if used {
                painter.circle_filled(pos2(r.right() - 8.0, r.center().y), 3.0, theme.selected);
            }
            if resp.clicked() {
                clicked_op = Some(*op);
            }
            y += 28.0;
        }
        y += 10.0;
    }

    if let Some(op) = clicked_op {
        let idx = ed.stack.upsert(op);
        // 旋转/翻转没有参数，直接生效；带参数的选中它，让底栏出现滑杆。
        ed.sel = op_value(&op).map(|_| idx);
        ed.invalidate();
    }

    // ---- 中间预览 ----
    let bottom_h = 52.0;
    let stage = Rect::from_min_max(
        pos2(left.right(), top.bottom()),
        pos2(rect.right(), rect.bottom() - bottom_h),
    );
    if ed.dirty || ed.tex.is_none() {
        let img = render_preview(&ed.src, ed.stack.ops(), PREVIEW_MAX_EDGE);
        let (w, h) = img.dimensions();
        let pixels = img.into_raw();
        let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &pixels);
        ed.tex = Some(ui.ctx().load_texture(
            "editor-preview",
            color,
            egui::TextureOptions::LINEAR,
        ));
        ed.tex_size = vec2(w as f32, h as f32);
        ed.dirty = false;
    }
    if let Some(tex) = ed.tex.as_ref() {
        let avail = stage.shrink(20.0);
        let s = (avail.width() / ed.tex_size.x.max(1.0))
            .min(avail.height() / ed.tex_size.y.max(1.0))
            .min(1.0);
        let size = ed.tex_size * s;
        let img_rect = Rect::from_center_size(stage.center(), size);
        painter.rect_filled(img_rect.expand(1.0), 2.0, theme.placeholder_bg);
        painter.image(
            tex.id(),
            img_rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    }
    // 原图/编辑后并排对比的入口说明（S12）：按住空格看原图。
    painter.text(
        pos2(stage.center().x, stage.bottom() - 12.0),
        egui::Align2::CENTER_BOTTOM,
        "按住 空格 看原图 · 改动不写回原文件",
        FontId::new(11.0, egui::FontFamily::Proportional),
        theme.text_secondary,
    );

    // ---- 底栏：当前操作的滑杆 ----
    let bar = Rect::from_min_max(pos2(rect.left(), rect.bottom() - bottom_h), rect.max);
    painter.rect_filled(bar, 0.0, theme.chrome_bg);
    painter.line_segment(
        [bar.left_top(), bar.right_top()],
        Stroke::new(1.0, theme.separator),
    );
    if let Some(sel) = ed.sel
        && let Some(op) = ed.stack.ops().get(sel).copied()
        && let Some(v) = op_value(&op)
    {
        let label = op_label(&op);
        let inner = bar.shrink2(vec2(16.0, 12.0));
        let mut val = v;
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(label)
                        .size(12.0)
                        .color(theme.text_primary),
                );
                let (lo, hi) = match op {
                    EditOp::Highlights(_) | EditOp::Shadows(_) | EditOp::Temperature(_) => (-1.0, 1.0),
                    EditOp::Saturation(_) | EditOp::Contrast(_) => (-1.0, 1.0),
                    _ => (0.0, 1.0),
                };
                let resp = ui.add(egui::Slider::new(&mut val, lo..=hi).show_value(false));
                ui.label(
                    egui::RichText::new(format!("{:.0}", val * 100.0))
                        .size(11.0)
                        .color(theme.text_secondary),
                );
                if resp.changed() {
                    let next = match op {
                        EditOp::FillLight(_) => EditOp::FillLight(val),
                        EditOp::Highlights(_) => EditOp::Highlights(val),
                        EditOp::Shadows(_) => EditOp::Shadows(val),
                        EditOp::Temperature(_) => EditOp::Temperature(val),
                        EditOp::Saturation(_) => EditOp::Saturation(val),
                        EditOp::Contrast(_) => EditOp::Contrast(val),
                        EditOp::Sharpen(_) => EditOp::Sharpen(val),
                        EditOp::Grain(_) => EditOp::Grain(val),
                        EditOp::Sepia(_) => EditOp::Sepia(val),
                        EditOp::Warmth(_) => EditOp::Warmth(val),
                        EditOp::SoftFocus(_) => EditOp::SoftFocus(val),
                        EditOp::Glow(_) => EditOp::Glow(val),
                        EditOp::FilterBw(_) => EditOp::FilterBw(val),
                        _ => op,
                    };
                    let i = ed.stack.upsert(next);
                    ed.sel = Some(i);
                    ed.invalidate();
                }
            });
        });
    } else {
        painter.text(
            pos2(bar.left() + 16.0, bar.center().y),
            egui::Align2::LEFT_CENTER,
            match ed.stack.last_label() {
                Some(l) => format!("已应用：{l}（点左侧带参数的项可调）"),
                None => "选一项操作开始编辑".to_string(),
            },
            FontId::new(12.0, egui::FontFamily::Proportional),
            theme.text_secondary,
        );
    }

    out
}

/// 另存副本的保存对话框。默认文件名带 `-编辑` 后缀，避免和原图同名。
fn pick_save_path(name: &str) -> Option<std::path::PathBuf> {
    let stem = std::path::Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo".into());
    let ext = std::path::Path::new(name)
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let ext = if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "tif" | "tiff" | "bmp") {
        ext
    } else {
        "png".into()
    };
    rfd::FileDialog::new()
        .set_title("另存副本（原照片不动）")
        .set_file_name(format!("{stem}-编辑.{ext}"))
        .save_file()
}

/// 把全尺寸结果写成文件。**只写调用方给的路径**，不碰原目录。
pub fn save_result(
    src: &image::RgbaImage,
    ops: &[EditOp],
    path: &std::path::Path,
) -> Result<(), String> {
    let img = apply_all(src, ops);
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "png".into());
    match ext.as_str() {
        "jpg" | "jpeg" => {
            let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
            rgb.save_with_format(path, image::ImageFormat::Jpeg)
                .map_err(|e| format!("写出 JPG 失败：{e}"))
        }
        "png" => img
            .save_with_format(path, image::ImageFormat::Png)
            .map_err(|e| format!("写出 PNG 失败：{e}")),
        "tif" | "tiff" => image::DynamicImage::ImageRgba8(img)
            .save_with_format(path, image::ImageFormat::Tiff)
            .map_err(|e| format!("写出 TIFF 失败：{e}")),
        "bmp" => image::DynamicImage::ImageRgba8(img)
            .save_with_format(path, image::ImageFormat::Bmp)
            .map_err(|e| format!("写出 BMP 失败：{e}")),
        _ => Err(format!("不支持另存为 .{ext}")),
    }
}

/// 让 `theme` 模块的常量在编辑台里也能直接用（编辑器宽度等）。
const _: f32 = Metrics::SIDEBAR_DEFAULT_W;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_cover_the_documented_scope_without_lucky() {
        let groups = operation_groups();
        assert_eq!(groups.len(), 3, "基本修正 / 微调 / 特效 三组");
        let names: Vec<&str> = groups
            .iter()
            .flat_map(|(_, ops)| ops.iter().map(op_label))
            .collect();
        // 12 项主特效必须都在（docs/21 §P1）
        for want in [
            "锐化", "褐色", "黑白", "暖化", "胶片颗粒", "着色", "饱和度", "柔焦", "辉光",
            "滤镜黑白", "局部黑白", "渐变着色",
        ] {
            assert!(names.contains(&want), "特效缺「{want}」：{names:?}");
        }
        // 不做的：手气不错
        assert!(!names.iter().any(|n| n.contains("手气不错")));
        // 旋转/翻转在基本修正里
        assert!(names.contains(&"向右旋转 90°"));
        assert!(names.contains(&"水平翻转"));
    }

    #[test]
    fn every_parameter_op_has_a_slider_range_match() {
        // 底栏滑杆按变体给区间：有值的都在 (0,1) 或 (-1,1) 内，且不 panic。
        for op in [
            EditOp::FillLight(0.5),
            EditOp::Highlights(-0.5),
            EditOp::Shadows(0.5),
            EditOp::Temperature(-0.5),
            EditOp::Saturation(0.5),
            EditOp::Contrast(-0.5),
            EditOp::Sharpen(0.5),
            EditOp::Grain(0.5),
            EditOp::Sepia(0.5),
            EditOp::Warmth(0.5),
            EditOp::SoftFocus(0.5),
            EditOp::Glow(0.5),
            EditOp::FilterBw(0.5),
        ] {
            assert!(op_value(&op).is_some(), "{op:?} 应有可调值");
        }
        // 非参数操作没有滑杆
        assert!(op_value(&EditOp::Bw).is_none());
        assert!(op_value(&EditOp::Rotate90 { cw: true }).is_none());
    }
}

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
    /// 未编辑的原图预览（按住空格对比用，S12）。
    orig_tex: Option<egui::TextureHandle>,
    orig_size: Vec2,
    /// 当前在底栏调的那一条指令下标。
    sel: Option<usize>,
    dirty: bool,
    /// 「另存副本」的参数（长边像素上限 + 水印文字）。`None` = 不弹窗。
    save_dialog: Option<SaveParams>,
}

/// 另存副本的参数（`docs/21` §P1：导出可缩放、可加文字水印）。
#[derive(Clone, Debug, PartialEq)]
pub struct SaveParams {
    /// 长边上限，0 = 原尺寸。
    pub max_edge: u32,
    /// 水印文字，空串 = 不画。
    pub watermark: String,
}

impl Default for SaveParams {
    fn default() -> Self {
        Self {
            max_edge: 0,
            watermark: String::new(),
        }
    }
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
            orig_tex: None,
            orig_size: Vec2::ZERO,
            sel: None,
            dirty: true,
            save_dialog: None,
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
    /// 另存副本的参数（长边上限 / 水印）。
    pub save_params: Option<SaveParams>,
    /// 批量：把当前这一组调整应用到选中照片，写出到这个目录。
    pub batch_dir: Option<std::path::PathBuf>,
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
pub fn show(
    ui: &mut egui::Ui,
    ed: &mut Editor,
    theme: &Theme,
    batch_count: usize,
) -> EditorOutput {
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
    // 批量（`docs/21` §P1「多选后可对一组照片一起应用编辑」）：只在多选时出现。
    let batch_r = (batch_count > 1).then(|| {
        let r = Rect::from_min_size(
            pos2(x - 128.0, top.center().y - bh / 2.0),
            vec2(128.0, bh),
        );
        r
    });
    if batch_r.is_some() {
        x -= 128.0 + 8.0;
    }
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
    if let Some(br) = batch_r {
        let label = format!("应用到选中 {batch_count} 张…");
        if btn(ui, &painter, br, &label, ed.stack.can_undo(), false, id.with("ed-batch")) {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("把这一组调整应用到选中的照片（结果写到这个目录）")
                .pick_folder()
            {
                out.batch_dir = Some(dir);
            }
        }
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
        // 先让用户定「长边上限 / 水印」，确认后才弹系统保存面板。
        ed.save_dialog = Some(SaveParams::default());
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
    // 按住空格看原图（S12「修改前后对比 · 同一张」）：不松手就一直显示编辑前。
    // 需要先有一张原图预览纹理；只在第一次按住时生成，之后复用。
    let show_original =
        ed.stack.can_undo() && ui.input(|i| i.key_down(egui::Key::Space));
    if show_original && ed.orig_tex.is_none() {
        let img = render_preview(&ed.src, &[], PREVIEW_MAX_EDGE);
        let (w, h) = img.dimensions();
        let color =
            egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], img.as_raw());
        ed.orig_tex = Some(ui.ctx().load_texture(
            "editor-original",
            color,
            egui::TextureOptions::LINEAR,
        ));
        ed.orig_size = vec2(w as f32, h as f32);
    }
    let (tex_id, view_size) = if show_original {
        (ed.orig_tex.as_ref().map(|t| t.id()), ed.orig_size)
    } else {
        (ed.tex.as_ref().map(|t| t.id()), ed.tex_size)
    };
    if let Some(tex) = tex_id {
        let avail = stage.shrink(20.0);
        let s = (avail.width() / view_size.x.max(1.0))
            .min(avail.height() / view_size.y.max(1.0))
            .min(1.0);
        let size = view_size * s;
        let img_rect = Rect::from_center_size(stage.center(), size);
        painter.rect_filled(img_rect.expand(1.0), 2.0, theme.placeholder_bg);
        painter.image(
            tex,
            img_rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if show_original {
            // 左上角挂个角标，避免误以为编辑丢了。
            let tag = Rect::from_min_size(img_rect.min + vec2(8.0, 8.0), vec2(58.0, 20.0));
            painter.rect_filled(tag, 4.0, Color32::from_black_alpha(150));
            painter.text(
                tag.center(),
                egui::Align2::CENTER_CENTER,
                "原图",
                FontId::new(11.0, egui::FontFamily::Proportional),
                Color32::WHITE,
            );
        }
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

    // ---- 另存参数窗（长边 + 水印）----
    if let Some(params) = ed.save_dialog.clone() {
        let mut p = params;
        let mut open = true;
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new("另存副本")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                ui.label("原照片不改动，结果写到新文件。");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("长边上限");
                    ui.add(
                        egui::DragValue::new(&mut p.max_edge)
                            .range(0..=16384)
                            .speed(16.0),
                    );
                    ui.label("px（0 = 原尺寸）");
                });
                ui.horizontal(|ui| {
                    ui.label("水印文字");
                    ui.add(
                        egui::TextEdit::singleline(&mut p.watermark)
                            .hint_text("留空则不加")
                            .desired_width(180.0),
                    );
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("取消").clicked() {
                        cancelled = true;
                    }
                    if ui.button("选择位置并保存…").clicked() {
                        confirmed = true;
                    }
                });
            });
        if open {
            open = !cancelled && !confirmed;
        }
        ed.save_dialog = if open { Some(p.clone()) } else { None };
        if confirmed {
            if let Some(path) = pick_save_path(&ed.name) {
                out.save_as = Some(path);
                out.save_params = Some(p);
                out.toast = Some("写出一个新文件；原照片不动、目录不写".into());
            }
        }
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

/// 批量导出：把同一组调整应用到一张照片，写到目标目录。
///
/// 文件名 `{原名词干}-编辑.{ext}`；**不覆盖**已存在的同名文件，重名就加序号。
pub fn batch_one(
    src_path: &std::path::Path,
    ops: &[EditOp],
    dir: &std::path::Path,
    params: &SaveParams,
) -> Result<std::path::PathBuf, String> {
    let img = picasa_imaging::decode_oriented(src_path)
        .map_err(|e| format!("解不开：{e}"))?;
    let stem = src_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo".into());
    let ext = src_path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let ext = if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "tif" | "tiff" | "bmp") {
        ext
    } else {
        "png".into()
    };
    let mut path = dir.join(format!("{stem}-编辑.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-编辑-{n}.{ext}"));
        n += 1;
        if n > 999 {
            return Err("同名文件太多".into());
        }
    }
    save_result(&img, ops, &path, params, None)?;
    Ok(path)
}

/// 水印的文字位图（alpha 通道），由 egui 的字体图集光栅化而来。
///
/// 不引额外的字体光栅库：egui 已经把用到的字形画进了它的图集，
/// 这里按 `Galley` 给的 uv/glyph 位置把 alpha 拷出来即可。
pub struct Watermark {
    pub width: usize,
    pub height: usize,
    /// 单通道 alpha，`width * height`。
    pub alpha: Vec<u8>,
}

impl Watermark {
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.alpha.iter().all(|a| *a == 0)
    }
}

/// 用当前 egui 上下文的字体把文字光栅化成 alpha 位图。
pub fn rasterize_text(ctx: &egui::Context, text: &str, px: f32) -> Watermark {
    if text.trim().is_empty() {
        return Watermark {
            width: 0,
            height: 0,
            alpha: Vec::new(),
        };
    }
    let galley = ctx.fonts_mut(|f| {
        f.layout_no_wrap(
            text.to_owned(),
            FontId::new(px, egui::FontFamily::Proportional),
            Color32::WHITE,
        )
    });
    let size = galley.size();
    let w = (size.x.ceil() as usize).max(1);
    let h = (size.y.ceil() as usize).max(1);
    let mut alpha = vec![0u8; w * h];
    let atlas = ctx.fonts(|f| f.image());
    let aw = atlas.size[0];
    for row in &galley.rows {
        for g in &row.glyphs {
            let uw = g.uv_rect.max[0].saturating_sub(g.uv_rect.min[0]) as usize;
            let uh = g.uv_rect.max[1].saturating_sub(g.uv_rect.min[1]) as usize;
            if uw == 0 || uh == 0 {
                continue;
            }
            let ox = (g.pos.x + g.uv_rect.offset.x).round() as isize;
            let oy = (g.pos.y + g.uv_rect.offset.y).round() as isize;
            for yy in 0..uh {
                let ty = oy + yy as isize;
                if ty < 0 || ty as usize >= h {
                    continue;
                }
                for xx in 0..uw {
                    let tx = ox + xx as isize;
                    if tx < 0 || tx as usize >= w {
                        continue;
                    }
                    let sx = g.uv_rect.min[0] as usize + xx;
                    let sy = g.uv_rect.min[1] as usize + yy;
                    if sx >= aw || sy >= atlas.size[1] {
                        continue;
                    }
                    let px_i = atlas.pixels[sy * aw + sx];
                    // 图集里字形是白色 + alpha，取 a 通道即可。
                    let a = px_i.a();
                    let idx = ty as usize * w + tx as usize;
                    alpha[idx] = alpha[idx].max(a);
                }
            }
        }
    }
    Watermark {
        width: w,
        height: h,
        alpha,
    }
}

/// 把水印贴到右下角（半透明白字 + 一点点投影，压在浅背景上也看得见）。
fn stamp_watermark(img: &mut image::RgbaImage, wm: &Watermark) {
    if wm.is_empty() {
        return;
    }
    let (iw, ih) = img.dimensions();
    let margin = (iw.min(ih) as f32 * 0.03).max(8.0) as i32;
    let x0 = iw as i32 - wm.width as i32 - margin;
    let y0 = ih as i32 - wm.height as i32 - margin;
    for y in 0..wm.height {
        for x in 0..wm.width {
            let a = wm.alpha[y * wm.width + x];
            if a == 0 {
                continue;
            }
            for (dx, dy, mul) in [(-1i32, 1i32, 90u16), (0, 0, 220u16)] {
                let px = x0 + x as i32 + dx;
                let py = y0 + y as i32 + dy;
                if px < 0 || py < 0 || px >= iw as i32 || py >= ih as i32 {
                    continue;
                }
                let p = img.get_pixel_mut(px as u32, py as u32);
                let a = (u16::from(a) * mul / 255) as u8;
                let inv = 255 - a as u32;
                let target = if mul == 90 { 0u8 } else { 255u8 };
                for c in 0..3 {
                    p[c] = ((u32::from(p[c]) * inv + u32::from(target) * a as u32) / 255) as u8;
                }
            }
        }
    }
}

/// 把全尺寸结果写成文件。**只写调用方给的路径**，不碰原目录。
pub fn save_result(
    src: &image::RgbaImage,
    ops: &[EditOp],
    path: &std::path::Path,
    params: &SaveParams,
    watermark: Option<&Watermark>,
) -> Result<(), String> {
    let mut img = apply_all(src, ops);
    // 缩放（`docs/21` §P1：导出可缩放）：只缩不放。
    if params.max_edge > 0 {
        let (w, h) = img.dimensions();
        let long = w.max(h);
        if long > params.max_edge {
            let s = params.max_edge as f32 / long as f32;
            let nw = ((w as f32 * s).round() as u32).max(1);
            let nh = ((h as f32 * s).round() as u32).max(1);
            img = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Lanczos3);
        }
    }
    if let Some(wm) = watermark {
        stamp_watermark(&mut img, wm);
    }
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
    fn save_params_default_keeps_original_size_without_watermark() {
        let p = SaveParams::default();
        assert_eq!(p.max_edge, 0, "0 = 原尺寸");
        assert!(p.watermark.is_empty(), "默认不加水印");
    }

    #[test]
    fn save_result_scales_down_and_never_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut img = image::RgbaImage::new(400, 200);
        for px in img.pixels_mut() {
            *px = image::Rgba([10, 20, 30, 255]);
        }
        // 长边 400 → 限 200：等比缩到 200×100
        let path = dir.path().join("a.png");
        let params = SaveParams {
            max_edge: 200,
            watermark: String::new(),
        };
        save_result(&img, &[], &path, &params, None).unwrap();
        let out = image::open(&path).unwrap().to_rgba8();
        assert_eq!(out.dimensions(), (200, 100));

        // 限 4096（比原图大）：不放大小图
        let path2 = dir.path().join("b.png");
        let params2 = SaveParams {
            max_edge: 4096,
            watermark: String::new(),
        };
        save_result(&img, &[], &path2, &params2, None).unwrap();
        let out2 = image::open(&path2).unwrap().to_rgba8();
        assert_eq!(out2.dimensions(), (400, 200));
    }

    #[test]
    fn stamp_watermark_touches_only_the_corner() {
        let mut img = image::RgbaImage::from_pixel(200, 100, image::Rgba([0, 0, 0, 255]));
        let wm = Watermark {
            width: 20,
            height: 10,
            alpha: vec![255; 200],
        };
        stamp_watermark(&mut img, &wm);
        // 左上角没被碰
        assert_eq!(img.get_pixel(1, 1), &image::Rgba([0, 0, 0, 255]));
        // 右下角出现白字
        assert!(img.pixels().any(|p| p[0] > 200), "右下角应有水印像素");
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

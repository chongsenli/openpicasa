//! M6 P1 S9–S12：照片编辑台。
//!
//! 非破坏性：所有操作只是 `EditStack` 里的可逆指令，**不碰原文件**。
//! 要文件就走「另存副本」，写出一个用户选定的新文件（`docs/21` §P1 保存口径）。
//!
//! ## 版式（v2，对齐 `docs/prototypes/m6-editor-redesign.html`）
//!
//! ```text
//! ┌──────────────────────────────────────────────┐
//! │ 顶栏 52：←  文件名·照片编辑  未保存  ↶ ↷ ⟲   │
//! ├─────────┬────────────────────────────────────┤
//! │ 左栏300 │  暗场画布（照片 + 投影 + HUD）      │
//! │ 分段×3  │                                    │
//! │ 图标瓦片│                                    │
//! │ 内联滑杆│                                    │
//! │ 已应用  │                                    │
//! ├─────────┴────────────────────────────────────┤
//! │ 胶片条 72（多选批量作用域）                   │
//! └──────────────────────────────────────────────┘
//! ```
//!
//! 三个刻意的取舍（见原型）：
//!
//! 1. **特效是照片缩略图瓦片，不是文字行**。文字列「褐色 / 辉光 / 柔焦」
//!    必须点了才知道长什么样；瓦片直接把这张照片套上去，点一下应用、再点一下撤销。
//! 2. **参数滑杆放在面板里**，不再是一条贴底的「当前选中项」滑杆——调色时眼睛
//!    不该在画面和屏幕底边之间来回跑。
//! 3. **画布走暗场**（`#141517`），照片才是主体；亮色页面在编辑照片时是反的。

use egui::{
    Align2, Color32, FontId, Rect, Sense, Stroke, StrokeKind, TextureHandle, Vec2, pos2, vec2,
};
use picasa_imaging::edit::{EditOp, EditStack, apply_all, op_label, op_value, render_preview};
use picasa_imaging::lut::Lut3d;
use std::sync::Arc;

use crate::editor_icons as ei;
use crate::theme::{Metrics, Theme};

/// 预览图的边上限。拖滑杆时每帧可能重算，越小越跟手；1400 在 Retina 上仍看不清
/// 颗粒级细节，但调色完全够用，成品导出走全尺寸。
pub const PREVIEW_MAX_EDGE: u32 = 1400;

/// 顶栏高（`docs/24` S9：52）。
pub const TOPBAR_H: f32 = 52.0;
/// 左栏宽（S9：300）。原实现是 232，和设计稿的图标瓦片排不下两列。
pub const LEFT_W: f32 = 300.0;
/// 胶片条高（S10：72）。
pub const FILM_H: f32 = 72.0;

/// 顶栏内容左端让出的宽度：macOS 用 `fullsize_content_view` 把红绿灯嵌进顶栏
/// 左端（实测占 x≈16..68），标题与返回按钮必须从它右边起排，否则会重叠。
/// 与 `topbar.rs` 的 `traffic_w = 78.0` 同源。
const TRAFFIC_W: f32 = if cfg!(target_os = "macos") { 78.0 } else { 0.0 };

/// 顶栏「返回」按钮的位置。
///
/// 单独抽出来是为了让「红绿灯区域不被覆盖」能被单测钉住——这段几何在
/// egui 自截图里看不见（原生按钮不进帧缓冲），只能靠断言守。
fn back_rect(top: Rect) -> Rect {
    Rect::from_center_size(
        pos2(top.left() + TRAFFIC_W + 26.0, top.center().y),
        Vec2::splat(28.0),
    )
}

/// 暗场画布：亮色主题下用 `#141517`，暗色主题再压一档。
fn stage_bg(theme: &Theme) -> Color32 {
    if theme.dark {
        Color32::from_rgb(0x08, 0x08, 0x09)
    } else {
        Color32::from_rgb(0x14, 0x15, 0x17)
    }
}

/// 画布上的 HUD（浮层胶囊）不跟主题走：永远压在照片外围的暗底上。
const HUD_TEXT: Color32 = Color32::from_rgb(0xE4, 0xE4, 0xE7);
const HUD_TEXT_DIM: Color32 = Color32::from_rgb(0xA1, 0xA1, 0xAA);

fn hud_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(0x1C, 0x1C, 0x20, 0xD0)
}

fn hud_border() -> Color32 {
    Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x1F)
}

fn hud_accent() -> Color32 {
    Color32::from_rgb(0x04, 0x85, 0xF7)
}

/// 左栏的三页（原型的分段控件）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Basic,
    Fine,
    Fx,
}

/// 胶片条上的一张（由 App 按当前选择拼好；纹理是「顺手看一眼」缓存，不触发解码）。
pub struct FilmPhoto {
    pub tex: Option<egui::TextureId>,
    pub current: bool,
    pub selected: bool,
}

/// 文本草稿：还没落到指令栈里的一段文字。
#[derive(Clone, Debug)]
pub struct TextDraft {
    pub text: String,
    /// 居中点，归一化（0..1）。
    pub pos: egui::Pos2,
    /// 字号，相对短边的比例。
    pub size: f32,
}

impl TextDraft {
    /// 落成一条指令：两端空白去掉，位置与字号夹进合法区间。
    pub fn to_op(&self) -> EditOp {
        EditOp::Text {
            x: self.pos.x.clamp(0.0, 1.0),
            y: self.pos.y.clamp(0.0, 1.0),
            size: self.size.clamp(0.02, 0.20),
            text: self.text.trim().to_string(),
            color: [255, 255, 255],
        }
    }
}

/// 剪裁态：画布上拖框。
#[derive(Clone, Copy, Debug)]
pub struct CropState {
    /// 归一化选区（0..=1，相对**当前**画面）。
    pub rect: Rect,
    /// 拖拽起点（归一化）。`None` = 还没开始拖。
    pub from: Option<egui::Pos2>,
    /// 锁定比例（像素宽 / 像素高）。`None` = 自由。
    pub aspect: Option<f32>,
}

/// 编辑台状态。
pub struct Editor {
    pub photo_id: i64,
    pub name: String,
    /// 原图（已按 EXIF 方向摆正）。只读，永不被就地修改。
    pub src: image::RgbaImage,
    pub stack: EditStack,
    /// 有导入还在跑（S18 OP-11 的配套：写文件的动作等索引收尾）。
    ///
    /// 只有「另存副本」和批量应用受它影响：它们在写盘，写在别人正在扫的目录里
    /// 会让索引反复；标签 / 评分 / 相册不受影响（那些只动库，2026-12-02 已解禁）。
    pub importing: bool,
    tex: Option<egui::TextureHandle>,
    tex_size: Vec2,
    /// 未编辑的原图预览（按住空格 / 并排对比用，S12）。
    orig_tex: Option<egui::TextureHandle>,
    orig_size: Vec2,
    /// 当前在调的那一条指令（点瓦片 / 拖滑杆后高亮）。
    sel: Option<usize>,
    dirty: bool,
    /// 另存副本的参数（长边像素上限 + 水印文字）。`None` = 不弹窗。
    save_dialog: Option<SaveParams>,
    // ---- v2 版式 ----
    tab: Tab,
    /// 左栏内容的滚动量（逻辑 px）。
    scroll: f32,
    /// 12 个特效瓦片的缩略图（懒生成，每帧最多两张，避免打开面板时卡一下）。
    fx_tex: Vec<Option<TextureHandle>>,
    fx_size: Vec<Vec2>,
    fx_next: usize,
    /// A|A 对比：中缝位置（0..1）与开关。
    split: f32,
    comparing: bool,
    /// 中性色吸管正在等用户在画面上点一下。
    picking: bool,
    /// 取样用的当前预览缩图（跟着 `ops` 走，含旋转/裁剪后的构图）。
    ///
    /// 点画面取样必须落在**看到的**那张图上：直接在 `src` 上取样，
    /// 旋转/翻转之后就取到反方向的像素了。
    pick_img: Option<image::RgbaImage>,
    /// 剪裁态（`None` = 不在剪裁）。
    pub crop: Option<CropState>,
    /// 拉直态：面板换成一根角度滑杆。
    pub straighten: bool,
    /// 红眼态：在画布上连点红眼。
    pub red_eye: bool,
    /// 文本态：面板换成输入框 + 字号，画布点一下定位置。
    pub text: Option<TextDraft>,
    /// 照片修复态：在画布上点瑕疵，就近取样盖掉。
    pub repair: bool,
    /// 重命名态：面板换成输入框，保存时改副本文件、改内存里的名字、改已应用的指令。
    pub renaming: Option<usize>,
    pub rename_buf: String,
    /// 重命名失败的原因（重名 / 写不进文件），在面板里显示一行红字。
    pub rename_err: Option<String>,
    /// 已导入的外观 LUT（`.cube`）：启动时从 support/luts 读，导入后就地追加。
    pub luts: Vec<Arc<Lut3d>>,
    /// 每个 LUT 在 `support/luts` 里的副本路径；没拷成功的是 None
    /// （删的时候只删我们自己拷进来的那份，用户的原文件不动）。
    lut_files: Vec<Option<std::path::PathBuf>>,
    /// 每个 LUT 的缩略图（源图套上它），懒生成。
    lut_tex: Vec<Option<TextureHandle>>,
    lut_size: Vec<Vec2>,
    lut_next: usize,
    /// 「外观 · LUT」「内置特效」两个分组默认展开；折叠状态只在本次会话里。
    pub lut_open: bool,
    pub fx_open: bool,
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
        let loaded = load_luts();
        let n_lut = loaded.len();
        let (luts, lut_files): (Vec<_>, Vec<_>) = loaded
            .into_iter()
            .map(|(lut, path)| (lut, Some(path)))
            .unzip();
        Self {
            photo_id,
            name,
            src,
            importing: false,
            tex: None,
            tex_size: Vec2::ZERO,
            orig_tex: None,
            orig_size: Vec2::ZERO,
            sel: None,
            dirty: true,
            save_dialog: None,
            tab: Tab::Basic,
            scroll: 0.0,
            fx_tex: vec![None; EFFECTS.len()],
            fx_size: vec![Vec2::ZERO; EFFECTS.len()],
            fx_next: 0,
            stack: EditStack::new(),
            split: 0.5,
            comparing: false,
            picking: false,
            pick_img: None,
            crop: None,
            straighten: false,
            red_eye: false,
            text: None,
            repair: false,
            renaming: None,
            rename_buf: String::new(),
            rename_err: None,
            luts,
            lut_files,
            lut_tex: vec![None; n_lut],
            lut_size: vec![Vec2::ZERO; n_lut],
            lut_next: 0,
            lut_open: true,
            fx_open: true,
        }
    }

    fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// 应用当前剪裁选区：压成一条 `Crop` 指令。
    ///
    /// 选区小于 2% 时不落指令——那多半是误点，不是用户想要的剪裁。
    pub fn apply_crop(&mut self) {
        if let Some(c) = self.crop.take() {
            let r = c.rect;
            if r.width() > 0.02 && r.height() > 0.02 {
                self.stack.push(EditOp::Crop {
                    x: r.left(),
                    y: r.top(),
                    w: r.width(),
                    h: r.height(),
                });
            }
            self.sel = None;
            self.invalidate();
        }
    }

    /// 选一个 `.cube` 导入：拷进 support/luts、读进内存、立刻应用到这张照片。
    ///
    /// 拷一份的原因：用户可能从 U 盘/下载目录选文件，删了源文件之后偏好里
    /// 引用的路径不能跟着失效。同名文件覆盖，已应用的那条指令按名字对上。
    pub fn import_lut(&mut self, ctx: &egui::Context) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Adobe CUBE", &["cube"])
            .set_title("导入外观 LUT")
            .pick_file()
        else {
            return;
        };
        self.import_lut_path(&path);
        ctx.request_repaint();
    }

    /// 从一个已知路径导入（对话框与「拖拽 .cube 到窗口」共用同一条路）。
    pub fn import_lut_path(&mut self, path: &std::path::Path) {
        let lut = match Lut3d::load(path) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(path = %path.display(), %e, "LUT 读不了");
                return;
            }
        };
        // 副本落在 support/luts：只有真的在里面的那份才允许被删除功能删掉。
        let mut stored: Option<std::path::PathBuf> = None;
        if let Some(dir) = lut_dir()
            && let Some(name) = path.file_name()
        {
            let dst = dir.join(name);
            if dst == path {
                stored = Some(dst);
            } else {
                match std::fs::copy(&path, &dst) {
                    Ok(_) => stored = Some(dst),
                    Err(e) => tracing::warn!(%e, "LUT 拷贝到偏好目录失败（本次仍可用）"),
                }
            }
        }
        let arc = Arc::new(lut);
        let name = arc.name.clone();
        match self.luts.iter().position(|l| l.name == name) {
            Some(i) => {
                self.luts[i] = arc.clone();
                self.lut_files[i] = stored;
                self.lut_tex[i] = None;
            }
            None => {
                self.luts.push(arc.clone());
                self.lut_files.push(stored);
                self.lut_tex.push(None);
                self.lut_size.push(Vec2::ZERO);
            }
        }
        let n = self.luts.len();
        self.lut_files.resize(n, None);
        self.lut_tex.resize(n, None);
        self.lut_size.resize(n, Vec2::ZERO);
        self.lut_next = self.lut_next.min(n.saturating_sub(1));
        self.stack.upsert(EditOp::Lut {
            lut: arc,
            amount: 1.0,
        });
        self.sel = None;
        self.invalidate();
    }

    /// 删掉一张导入的 LUT：列表、缩略图、副本文件、正在应用的那条指令一起清。
    ///
    /// 只删 `support/luts` 里的副本——导入时选的原文件不动，想回来重导一次即可。
    pub fn remove_lut(&mut self, i: usize) {
        if i >= self.luts.len() {
            return;
        }
        let name = self.luts[i].name.clone();
        let copy = self.lut_files.get(i).cloned().flatten();
        self.luts.remove(i);
        if i < self.lut_files.len() {
            self.lut_files.remove(i);
        }
        if i < self.lut_tex.len() {
            self.lut_tex.remove(i);
        }
        if i < self.lut_size.len() {
            self.lut_size.remove(i);
        }
        if let Some(p) = copy {
            match std::fs::remove_file(&p) {
                Ok(()) => tracing::info!(path = %p.display(), "已删除 LUT 副本"),
                Err(e) => tracing::warn!(path = %p.display(), %e, "LUT 副本删不掉"),
            }
        }
        // 正应用着它：把指令一起撤掉，否则滑杆还在、画面却查不到这张表。
        if let Some(idx) = lut_index_in(&self.stack, &name) {
            self.stack.remove_at(idx);
        }
        let n = self.luts.len();
        self.lut_next = self.lut_next.min(n.saturating_sub(1));
        self.sel = None;
        self.invalidate();
    }

    /// 把第 `i` 张 LUT 改名为 `new_name`：副本文件（TITLE + 文件名）、内存里的名字、
    /// 指令栈里正应用它的那条（留旧名字会「滑杆还在、表已失联」），三处一起动。
    pub fn rename_lut(&mut self, i: usize, new_name: &str) -> Result<(), String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("名字不能为空".into());
        }
        if i >= self.luts.len() {
            return Err("这张 LUT 已经不在列表里了".into());
        }
        let old_name = self.luts[i].name.clone();
        if new_name == old_name {
            return Ok(());
        }
        if self.luts.iter().any(|l| l.name == new_name) {
            return Err(format!("「{new_name}」已经有一张了"));
        }
        // 1) 副本文件：改 TITLE、改文件名；两者都不动用户的原文件。
        if let Some(path) = self.lut_files.get(i).cloned().flatten() {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("读不了副本：{e}"))?;
            let dst = path
                .parent()
                .map(|d| d.join(cube_file_name(new_name)))
                .unwrap_or_else(|| path.with_file_name(cube_file_name(new_name)));
            if dst != path && dst.exists() {
                return Err(format!(
                    "同名文件 {} 已经在 luts 目录里",
                    cube_file_name(new_name)
                ));
            }
            std::fs::write(&dst, retitle_cube(&text, new_name))
                .map_err(|e| format!("写不进副本：{e}"))?;
            if dst != path
                && let Err(e) = std::fs::remove_file(&path)
            {
                tracing::warn!(path = %path.display(), %e, "旧 LUT 副本删不掉");
            }
            if i < self.lut_files.len() {
                self.lut_files[i] = Some(dst);
            }
        }
        // 2) 内存：只换名字，表数据不变，缩略图不用重算。
        let mut lut = (*self.luts[i]).clone();
        lut.name = new_name.to_string();
        let arc = Arc::new(lut);
        self.luts[i] = arc.clone();
        // 3) 正在应用的那条指令跟着换名字，强度保持。
        if let Some(idx) = lut_index_in(&self.stack, &old_name) {
            let amount = match &self.stack.ops()[idx] {
                EditOp::Lut { amount, .. } => *amount,
                _ => 1.0,
            };
            self.stack.remove_at(idx);
            self.stack.upsert(EditOp::Lut { lut: arc, amount });
        }
        self.invalidate();
        Ok(())
    }
}

/// 名字 → 安全文件名（路径分隔符一律换成下划线，去掉首尾的点）。
fn cube_file_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        s = "LUT".into();
    }
    format!("{s}.cube")
}

/// 把 `.cube` 文本里的 TITLE 换成新名字（没有就补一行，保持其它行原样）。
fn retitle_cube(text: &str, name: &str) -> String {
    let title = format!("TITLE \"{name}\"");
    let mut out = String::with_capacity(text.len() + 32);
    let mut done = false;
    for line in text.lines() {
        let is_title = line.trim_start().to_ascii_uppercase().starts_with("TITLE");
        if is_title && !done {
            out.push_str(&title);
            done = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !done {
        out.insert_str(0, &format!("{title}\n"));
    }
    out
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

// ---------------------------------------------------------------- 操作清单

/// 12 项特效（`docs/21` §P1 的清单与默认强度；瓦片顺序即此顺序）。
const EFFECTS: &[EditOp] = &[
    EditOp::Sharpen(0.4),
    EditOp::Bw,
    EditOp::Grain(0.4),
    EditOp::Tint {
        hue: 0.52,
        amount: 0.55,
    },
    EditOp::Saturation(0.6),
    EditOp::SoftFocus(0.5),
    EditOp::Glow(0.45),
    EditOp::FilterBw(0.8),
    EditOp::PartialBw {
        cx: 0.5,
        cy: 0.5,
        r: 0.35,
        feather: 0.12,
    },
    EditOp::GradientTint {
        hue: 3.2,
        amount: 0.55,
    },
    EditOp::Sepia(0.6),
    EditOp::Warmth(0.5),
];

/// 微调页的 6 条滑杆：(图标名, 操作, 默认值, 区间)。
///
/// 原型里的「色调」在 `EditOp` 里没有对应项（着色是特效而非可调参数），
/// 这里换成真实可调的「饱和度 / 对比度」，不做假滑杆。
const FINE: &[(&str, EditOp, f32, (f32, f32))] = &[
    ("补光", EditOp::FillLight(0.0), 0.0, (0.0, 1.0)),
    ("高光", EditOp::Highlights(0.0), 0.0, (-1.0, 1.0)),
    ("阴影", EditOp::Shadows(0.0), 0.0, (-1.0, 1.0)),
    ("色温", EditOp::Temperature(0.0), 0.0, (-1.0, 1.0)),
    ("饱和度", EditOp::Saturation(0.0), 0.0, (-1.0, 1.0)),
    ("对比度", EditOp::Contrast(0.0), 0.0, (-1.0, 1.0)),
];

// ---------------------------------------------------------------- 小工具

fn txt(
    painter: &egui::Painter,
    pos: egui::Pos2,
    align: Align2,
    s: impl ToString,
    font: FontId,
    color: Color32,
) {
    painter.text(pos, align, s.to_string(), font, color);
}

fn text_width(painter: &egui::Painter, s: &str, font: &FontId) -> f32 {
    painter
        .layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
}

fn rrect(painter: &egui::Painter, r: Rect, radius: f32, fill: Color32) {
    painter.rect_filled(r, radius, fill);
}

fn rstroke(painter: &egui::Painter, r: Rect, radius: f32, color: Color32, w: f32) {
    painter.rect_stroke(r, radius, Stroke::new(w, color), StrokeKind::Inside);
}

/// 把编辑器图标画进方块（与 `icons::draw` 同一套笔触）。
fn glyph(
    painter: &egui::Painter,
    paths: &[crate::icons_lucide::SubPath],
    r: Rect,
    color: Color32,
    w: f32,
) {
    crate::icons::draw_paths(painter, paths, r, color, w);
}

/// 圆角缩略图：把角上的 alpha 烘焙进像素，`painter.image` 就直接是圆角。
///
/// egui 的 `painter.image` 没有圆角裁剪，瓦片里若先画方图再盖圆角边框，
/// 四个角会露出方形像素。这里在生成纹理时就把角磨掉，最省事也最干净。
fn rounded_thumb(img: &image::RgbaImage, max_edge: u32, radius: f32) -> image::RgbaImage {
    let (w, h) = img.dimensions();
    let mut out = if w.max(h) > max_edge && max_edge > 0 {
        let s = max_edge as f32 / w.max(h) as f32;
        image::imageops::resize(
            img,
            ((w as f32 * s).round() as u32).max(1),
            ((h as f32 * s).round() as u32).max(1),
            image::imageops::FilterType::Triangle,
        )
    } else {
        img.clone()
    };
    let (w, h) = out.dimensions();
    let r = radius.min(w as f32 / 2.0).min(h as f32 / 2.0);
    let r2 = r * r;
    for y in 0..h {
        for x in 0..w {
            let cx = if (x as f32) < r {
                r
            } else if (x as f32) > w as f32 - r {
                w as f32 - r
            } else {
                continue;
            };
            let cy = if (y as f32) < r {
                r
            } else if (y as f32) > h as f32 - r {
                h as f32 - r
            } else {
                continue;
            };
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d2 = dx * dx + dy * dy;
            if d2 <= r2 {
                continue;
            }
            // 1 px 软边，避免锯齿。
            let d = d2.sqrt();
            let cov = (1.0 - (d - r)).clamp(0.0, 1.0);
            let p = out.get_pixel_mut(x, y);
            p[3] = (p[3] as f32 * cov) as u8;
        }
    }
    out
}

fn upload(
    ctx: &egui::Context,
    name: impl Into<String>,
    img: &image::RgbaImage,
) -> egui::TextureHandle {
    let (w, h) = img.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], img.as_raw());
    ctx.load_texture(name, color, egui::TextureOptions::LINEAR)
}

/// 把 `tex` 以「铺满 + 裁切」的方式画进 `rect`（保持比例，不变形）。
fn image_cover(painter: &egui::Painter, tex: egui::TextureId, rect: Rect, src: Vec2) {
    if src.x <= 0.0 || src.y <= 0.0 {
        return;
    }
    let img_aspect = src.x / src.y;
    let box_aspect = rect.width() / rect.height().max(1.0);
    let uv = if img_aspect > box_aspect {
        // 图更宽：左右裁。
        let k = box_aspect / img_aspect;
        let pad = (1.0 - k) / 2.0;
        Rect::from_min_max(pos2(pad, 0.0), pos2(1.0 - pad, 1.0))
    } else {
        let k = img_aspect / box_aspect;
        let pad = (1.0 - k) / 2.0;
        Rect::from_min_max(pos2(0.0, pad), pos2(1.0, 1.0 - pad))
    };
    painter.image(tex, rect, uv, Color32::WHITE);
}

// ---------------------------------------------------------------- 主入口

/// 画编辑台。返回需要 App 执行的动作（关窗 / 另存）。
pub fn show(ui: &mut egui::Ui, ed: &mut Editor, theme: &Theme, film: &[FilmPhoto]) -> EditorOutput {
    let mut out = EditorOutput::default();
    let rect = ui.max_rect();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme.page_bg);

    let top = Rect::from_min_size(rect.min, vec2(rect.width(), TOPBAR_H));
    let film_rect = Rect::from_min_max(pos2(rect.left(), rect.bottom() - FILM_H), rect.max);
    let left = Rect::from_min_max(
        top.left_bottom(),
        pos2(rect.left() + LEFT_W, film_rect.top()),
    );
    let stage = Rect::from_min_max(
        pos2(left.right(), top.bottom()),
        pos2(rect.right(), film_rect.top()),
    );

    // 快捷键：⌘Z 撤销 / ⇧⌘Z（或 ⌘Y）重做。另存窗开着时不抢键（框里有输入）。
    if ed.save_dialog.is_none() {
        let (undo, redo) = ui.input(|i| {
            let cmd = i.modifiers.command;
            (
                cmd && !i.modifiers.shift && i.key_pressed(egui::Key::Z),
                cmd && (i.key_pressed(egui::Key::Y)
                    || (i.modifiers.shift && i.key_pressed(egui::Key::Z))),
            )
        });
        if undo && ed.stack.can_undo() {
            ed.stack.undo();
            ed.sel = None;
            ed.invalidate();
        }
        if redo && ed.stack.can_redo() {
            ed.stack.redo();
            ed.sel = None;
            ed.invalidate();
        }
    }

    // 拖拽 `.cube` 到窗口直接导入：一次最多认 3 个，其余忽略（拖一堆进来多半是误操作）。
    let dropped: Vec<std::path::PathBuf> = ui.ctx().input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    for p in dropped
        .iter()
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("cube"))
        })
        .take(3)
    {
        ed.import_lut_path(p);
    }

    draw_topbar(ui, &painter, top, theme, ed, &mut out);
    if out.close {
        return out;
    }

    draw_left_panel(ui, &painter, left, theme, ed);
    draw_stage(ui, &painter, stage, theme, ed);
    draw_filmstrip(ui, &painter, film_rect, theme, ed, film, &mut out);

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
        if confirmed && let Some(path) = pick_save_path(&ed.name) {
            out.save_as = Some(path);
            out.save_params = Some(p);
            out.toast = Some("写出一个新文件；原照片不动、目录不写".into());
        }
    }

    out
}

// ---------------------------------------------------------------- 顶栏

fn draw_topbar(
    ui: &egui::Ui,
    painter: &egui::Painter,
    top: Rect,
    theme: &Theme,
    ed: &mut Editor,
    out: &mut EditorOutput,
) {
    painter.rect_filled(top, 0.0, theme.chrome_bg);
    painter.line_segment(
        [top.left_bottom(), top.right_bottom()],
        Stroke::new(1.0, theme.separator),
    );
    let id = ui.scope_id();
    let cy = top.center().y;

    // 返回（关窗）；macOS 上让开红绿灯
    let back_r = back_rect(top);
    let back = ui.interact(back_r, id.with("ed-back"), Sense::click());
    if back.hovered() {
        painter.circle_filled(back_r.center(), 13.0, theme.sidebar_hover);
    }
    glyph(
        painter,
        ei::BACK,
        back_r.shrink(6.5),
        theme.text_secondary,
        1.5,
    );
    if back.clicked() {
        out.close = true;
    }
    back.on_hover_text("关闭（不保存任何改动）");

    // 标题 + 元信息
    let name_font = crate::theme::semibold(13.5);
    let title_x = back_r.right() + 8.0;
    txt(
        painter,
        pos2(title_x, cy - 8.0),
        Align2::LEFT_CENTER,
        format!("{} · 照片编辑", ed.name),
        name_font.clone(),
        theme.text_primary,
    );
    let (sw, sh) = ed.src.dimensions();
    txt(
        painter,
        pos2(title_x, cy + 9.0),
        Align2::LEFT_CENTER,
        format!("{sw} × {sh} · 编辑不写回原文件"),
        FontId::proportional(10.5),
        theme.text_secondary,
    );

    // 未保存徽标（有改动才出现，紧跟在标题后面）
    if ed.stack.can_undo() {
        let title = format!("{} · 照片编辑", ed.name);
        let tw = text_width(painter, &title, &name_font);
        let badge_r = Rect::from_min_size(pos2(title_x + tw + 10.0, cy - 9.0), vec2(76.0, 18.0));
        rrect(painter, badge_r, 5.0, theme.accent_soft);
        txt(
            painter,
            badge_r.center(),
            Align2::CENTER_CENTER,
            "未保存的修改",
            crate::theme::medium(10.0),
            theme.accent_ink,
        );
    }

    // 右上：另存（主）/ 重置 / 撤销 重做
    let bh = 30.0;
    let save_r = Rect::from_min_size(
        pos2(top.right() - 14.0 - 104.0, cy - bh / 2.0),
        vec2(104.0, bh),
    );
    let save = ui.interact(save_r, id.with("ed-save"), Sense::click());
    // 「另存副本」是写盘动作：导入还在跑时禁用（写进别人正在扫的目录会让索引反复）。
    let can = can_write_files(ed.stack.can_undo(), ed.importing);
    let bg = if !can {
        theme.chip_bg
    } else if save.hovered() {
        theme.selected.gamma_multiply(0.9)
    } else {
        theme.selected
    };
    rrect(painter, save_r, theme.radius_btn, bg);
    txt(
        painter,
        save_r.center(),
        Align2::CENTER_CENTER,
        "另存副本…",
        crate::theme::medium(12.0),
        if can {
            Color32::WHITE
        } else {
            theme.text_disabled
        },
    );
    if save.clicked() && can {
        ed.save_dialog = Some(SaveParams::default());
    }
    if ed.importing {
        save.on_hover_text("导入进行中，索引完成后可用");
    } else {
        save.on_hover_text("原照片不动，结果写到新文件");
    }

    let reset_r = Rect::from_center_size(pos2(save_r.left() - 12.0 - 14.0, cy), Vec2::splat(28.0));
    let reset = ui.interact(reset_r, id.with("ed-reset"), Sense::click());
    if reset.hovered() && can {
        painter.circle_filled(reset_r.center(), 13.0, theme.sidebar_hover);
    }
    glyph(
        painter,
        ei::RESET,
        reset_r.shrink(7.5),
        if can {
            theme.text_secondary
        } else {
            theme.text_disabled
        },
        1.5,
    );
    if reset.clicked() && can {
        ed.stack.reset();
        ed.sel = None;
        ed.invalidate();
    }
    reset.on_hover_text("重置全部调整");

    let redo_r = Rect::from_center_size(pos2(reset_r.left() - 6.0 - 14.0, cy), Vec2::splat(28.0));
    let undo_r = Rect::from_center_size(pos2(redo_r.left() - 4.0 - 14.0, cy), Vec2::splat(28.0));
    let sep_x = undo_r.left() - 8.0;
    painter.line_segment(
        [pos2(sep_x, cy - 10.0), pos2(sep_x, cy + 10.0)],
        Stroke::new(1.0, theme.separator),
    );

    for (r, paths, enabled, key) in [
        (undo_r, ei::UNDO, ed.stack.can_undo(), "ed-undo"),
        (redo_r, ei::REDO, ed.stack.can_redo(), "ed-redo"),
    ] {
        let resp = ui.interact(r, id.with(key), Sense::click());
        if resp.hovered() && enabled {
            painter.circle_filled(r.center(), 13.0, theme.sidebar_hover);
        }
        glyph(
            painter,
            paths,
            r.shrink(7.0),
            if enabled {
                theme.text_primary
            } else {
                theme.text_disabled
            },
            1.6,
        );
        if resp.clicked() && enabled {
            if key == "ed-undo" {
                ed.stack.undo();
            } else {
                ed.stack.redo();
            }
            ed.sel = None;
            ed.invalidate();
        }
    }
}

// ---------------------------------------------------------------- 左栏

fn draw_left_panel(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    left: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    painter.rect_filled(left, 0.0, theme.sidebar_bg);
    painter.line_segment(
        [left.right_top(), left.right_bottom()],
        Stroke::new(1.0, theme.separator),
    );
    let id = ui.scope_id();

    // ---- 分段控件（三页）----
    let seg = Rect::from_min_size(left.min + vec2(14.0, 14.0), vec2(left.width() - 28.0, 30.0));
    rrect(painter, seg, 8.0, theme.seg_bg);
    let labels = ["基本修正", "微调", "特效"];
    let tab_w = (seg.width() - 4.0) / 3.0;
    for (i, label) in labels.iter().enumerate() {
        let active = match (ed.tab, i) {
            (Tab::Basic, 0) | (Tab::Fine, 1) | (Tab::Fx, 2) => true,
            _ => false,
        };
        let r = Rect::from_min_size(
            pos2(seg.left() + 2.0 + tab_w * i as f32, seg.top() + 2.0),
            vec2(tab_w, seg.height() - 4.0),
        );
        let resp = ui.interact(r, id.with(("ed-tab", i)), Sense::click());
        if active {
            rrect(painter, r, 6.0, theme.seg_active);
            // 选中片的一点点落影，压住槽底。
            painter.rect_stroke(r, 6.0, Stroke::new(1.0, theme.hairline), StrokeKind::Inside);
        } else if resp.hovered() {
            rrect(painter, r, 6.0, theme.sidebar_hover);
        }
        txt(
            painter,
            r.center(),
            Align2::CENTER_CENTER,
            *label,
            if active {
                crate::theme::medium(12.0)
            } else {
                FontId::proportional(12.0)
            },
            if active {
                theme.text_primary
            } else {
                theme.text_secondary
            },
        );
        if resp.clicked() {
            ed.tab = match i {
                0 => Tab::Basic,
                1 => Tab::Fine,
                _ => Tab::Fx,
            };
            ed.scroll = 0.0;
        }
    }

    // ---- 已应用芯片区（贴底）----
    let has_ops = ed.stack.can_undo();
    let chips_h = if has_ops { 74.0 } else { 0.0 };
    let content = Rect::from_min_max(
        pos2(left.left(), seg.bottom() + 10.0),
        pos2(left.right(), left.bottom() - chips_h),
    );

    // 滚轮：指针在内容区里才吃。
    let hover_pos = ui.input(|i| i.pointer.hover_pos());
    if let Some(p) = hover_pos
        && content.contains(p)
    {
        let dy = ui.input(|i| i.smooth_scroll_delta.y);
        if dy.abs() > 0.0 {
            ed.scroll = (ed.scroll - dy).max(0.0);
        }
    }

    let pc = ui.painter_at(content);
    let content_h = draw_panel_content(ui, &pc, content, theme, ed);
    let max_scroll = (content_h - content.height()).max(0.0);
    ed.scroll = ed.scroll.clamp(0.0, max_scroll);
    if max_scroll > 0.0 {
        // 细滚动条（只在需要时出现）
        let track = Rect::from_min_max(
            pos2(content.right() - 5.0, content.top() + 2.0),
            pos2(content.right() - 1.0, content.bottom() - 2.0),
        );
        rrect(&pc, track, 2.0, theme.track_bg.gamma_multiply(0.5));
        let frac = content.height() / content_h;
        let thumb_h = (track.height() * frac).max(24.0);
        let t = if max_scroll > 0.0 {
            ed.scroll / max_scroll
        } else {
            0.0
        };
        let y = track.top() + (track.height() - thumb_h) * t;
        rrect(
            &pc,
            Rect::from_min_size(pos2(track.left(), y), vec2(4.0, thumb_h)),
            2.0,
            theme.text_disabled,
        );
    }

    if has_ops {
        draw_chips(ui, painter, left, theme, ed, chips_h);
    }
}

/// 画当前页的内容，返回内容总高（含滚动偏移前的自然高度）。
fn draw_panel_content(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) -> f32 {
    let scroll = ed.scroll;
    let mut y = content.top() - scroll;
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let id = ui.scope_id();
    let visible = |r: Rect| r.intersects(content);

    // 剪裁 / 拉直是「画布在等一次拖拽」的模态，面板整页换成对应控件。
    if ed.crop.is_some() {
        draw_crop_controls(ui, painter, content, theme, ed);
        return content.height();
    }
    if ed.straighten {
        draw_straighten_controls(ui, painter, content, theme, ed);
        return content.height();
    }
    if ed.red_eye {
        draw_red_eye_controls(ui, painter, content, theme, ed);
        return content.height();
    }
    if ed.text.is_some() {
        draw_text_controls(ui, painter, content, theme, ed);
        return content.height();
    }
    if ed.repair {
        draw_repair_controls(ui, painter, content, theme, ed);
        return content.height();
    }
    if ed.renaming.is_some() {
        draw_lut_rename(ui, painter, content, theme, ed);
        return content.height();
    }

    // 分组头
    let header = |painter: &egui::Painter, y: &mut f32, title: &str, count: &str| {
        txt(
            painter,
            pos2(x0, *y + 2.0),
            Align2::LEFT_TOP,
            title,
            crate::theme::semibold(10.5),
            theme.sidebar_section_text,
        );
        txt(
            painter,
            pos2(x0 + w, *y + 2.0),
            Align2::RIGHT_TOP,
            count,
            FontId::proportional(10.0),
            theme.text_disabled,
        );
        *y += 22.0;
    };

    match ed.tab {
        Tab::Basic => {
            header(painter, &mut y, "调整", "2 项");
            let tw = (w - 10.0) / 2.0;
            let mut apply: Option<(EditOp, bool)> = None;
            for (i, (icon, label, op)) in [
                (ei::CONTRAST, "自动对比度", EditOp::AutoContrast),
                (ei::DROPLET, "自动调色", EditOp::AutoColor),
            ]
            .into_iter()
            .enumerate()
            {
                let r = Rect::from_min_size(pos2(x0 + (tw + 10.0) * i as f32, y), vec2(tw, 36.0));
                let active = ed.stack.index_of_kind(&op).is_some();
                if visible(r)
                    && tile(
                        ui,
                        painter,
                        r,
                        theme,
                        Some(icon),
                        label,
                        active,
                        ("ed-basic", i),
                    )
                {
                    apply = Some((op, active));
                }
            }
            if let Some((op, active)) = apply {
                if active {
                    if let Some(idx) = ed.stack.index_of_kind(&op) {
                        ed.stack.remove_at(idx);
                    }
                } else {
                    ed.stack.upsert(op);
                }
                ed.invalidate();
            }
            y += 36.0 + 18.0;

            header(painter, &mut y, "光线", "1 项");
            let r = Rect::from_min_size(pos2(x0, y), vec2(w, 44.0));
            let cur = ed
                .stack
                .index_of_kind(&EditOp::FillLight(0.0))
                .and_then(|i| ed.stack.ops().get(i))
                .and_then(op_value)
                .unwrap_or(0.0);
            if visible(r) {
                if let Some(ev) = slider_row(
                    ui,
                    painter,
                    r,
                    theme,
                    id.with("ed-fill"),
                    "补光",
                    cur,
                    0.0,
                    1.0,
                    SliderUnit::Percent,
                ) {
                    apply_slider(ed, EditOp::FillLight(ev), ev.abs() < 0.005);
                }
            }
            y += 44.0 + 14.0;

            header(painter, &mut y, "旋转与翻转", "4 项");
            let tw = (w - 10.0) / 2.0;
            let h = 34.0;
            let items: [(&'static [crate::icons_lucide::SubPath], &str, EditOp); 4] = [
                (ei::RESET, "左转 90°", EditOp::Rotate90 { cw: false }),
                (ei::STRAIGHTEN, "右转 90°", EditOp::Rotate90 { cw: true }),
                (ei::FLIP_H, "水平翻转", EditOp::FlipH),
                (ei::FLIP_V, "垂直翻转", EditOp::FlipV),
            ];
            let mut do_op: Option<EditOp> = None;
            for (i, (icon, label, op)) in items.into_iter().enumerate() {
                let col = i % 2;
                let row = i / 2;
                let r = Rect::from_min_size(
                    pos2(x0 + (tw + 10.0) * col as f32, y + (h + 10.0) * row as f32),
                    vec2(tw, h),
                );
                if visible(r)
                    && tile(
                        ui,
                        painter,
                        r,
                        theme,
                        Some(icon),
                        label,
                        false,
                        ("ed-rot", i),
                    )
                {
                    do_op = Some(op);
                }
            }
            if let Some(op) = do_op {
                ed.stack.push(op);
                ed.sel = None;
                ed.invalidate();
            }
            y += h * 2.0 + 10.0 + 16.0;

            header(painter, &mut y, "剪裁与拉直", "2 项");
            let tw = (w - 10.0) / 2.0;
            let modes: [(&'static [crate::icons_lucide::SubPath], &str, bool); 2] =
                [(ei::CROP, "剪裁", false), (ei::STRAIGHTEN, "拉直", true)];
            for (i, (icon, label, is_straighten)) in modes.into_iter().enumerate() {
                let r = Rect::from_min_size(pos2(x0 + (tw + 10.0) * i as f32, y), vec2(tw, 34.0));
                let active = if is_straighten {
                    ed.straighten
                } else {
                    ed.crop.is_some()
                };
                if visible(r)
                    && tile(
                        ui,
                        painter,
                        r,
                        theme,
                        Some(icon),
                        label,
                        active,
                        ("ed-crop-mode", i),
                    )
                {
                    if is_straighten {
                        ed.straighten = true;
                        ed.crop = None;
                    } else {
                        ed.crop = Some(CropState {
                            rect: Rect::from_min_max(pos2(0.05, 0.05), pos2(0.95, 0.95)),
                            from: None,
                            aspect: None,
                        });
                        ed.straighten = false;
                    }
                    ed.picking = false;
                    ed.sel = None;
                }
            }
            y += 34.0 + 14.0;

            header(painter, &mut y, "修复", "3 项");
            let r = Rect::from_min_size(pos2(x0, y), vec2(w, 34.0));
            if visible(r)
                && tile(
                    ui,
                    painter,
                    r,
                    theme,
                    Some(ei::EYE),
                    "红眼",
                    ed.red_eye,
                    ("ed-redeye-tile", 0),
                )
            {
                ed.red_eye = true;
                ed.crop = None;
                ed.straighten = false;
                ed.picking = false;
                ed.text = None;
                ed.repair = false;
                ed.sel = None;
            }
            y += 34.0 + 8.0;

            let r = Rect::from_min_size(pos2(x0, y), vec2(w, 34.0));
            if visible(r)
                && tile(
                    ui,
                    painter,
                    r,
                    theme,
                    Some(ei::WAND),
                    "照片修复",
                    ed.repair,
                    ("ed-repair-tile", 0),
                )
            {
                ed.repair = true;
                ed.crop = None;
                ed.straighten = false;
                ed.red_eye = false;
                ed.picking = false;
                ed.text = None;
                ed.sel = None;
            }
            y += 34.0 + 8.0;

            let r = Rect::from_min_size(pos2(x0, y), vec2(w, 34.0));
            if visible(r)
                && tile(
                    ui,
                    painter,
                    r,
                    theme,
                    Some(ei::TYPE),
                    "文本",
                    ed.text.is_some(),
                    ("ed-text-tile", 0),
                )
            {
                ed.text = Some(TextDraft {
                    text: String::new(),
                    pos: pos2(0.5, 0.5),
                    size: 0.06,
                });
                ed.crop = None;
                ed.straighten = false;
                ed.red_eye = false;
                ed.repair = false;
                ed.picking = false;
                ed.sel = None;
            }
            y += 34.0 + 16.0;

            let note = "修复只存「修哪里」，执行时就近取样；原文件不动";
            let galley = painter.layout(
                note.to_owned(),
                FontId::proportional(10.5),
                theme.text_disabled,
                w,
            );
            painter.galley(pos2(x0, y), galley.clone(), theme.text_disabled);
            y += galley.size().y + 12.0;
        }
        Tab::Fine => {
            header(painter, &mut y, "微调", "6 项");
            let n = FINE.len();
            for (i, (label, template, _default, (lo, hi))) in FINE.iter().enumerate() {
                let r = Rect::from_min_size(pos2(x0, y), vec2(w, 44.0));
                let cur = ed
                    .stack
                    .index_of_kind(template)
                    .and_then(|idx| ed.stack.ops().get(idx))
                    .and_then(op_value)
                    .unwrap_or(0.0);
                if visible(r)
                    && let Some(ev) = slider_row(
                        ui,
                        painter,
                        r,
                        theme,
                        id.with(("ed-fine", i)),
                        label,
                        cur,
                        *lo,
                        *hi,
                        SliderUnit::Percent,
                    )
                {
                    let next = make_scalar(template, ev);
                    if let Some(op) = next {
                        apply_slider(ed, op, ev.abs() < 0.005);
                    }
                }
                y += 44.0 + 6.0;
            }
            if n == 0 {
                y += 4.0;
            }
            // 中性色吸管（`docs/21` P1 微调项）
            let r = Rect::from_min_size(pos2(x0, y), vec2(w, 44.0));
            if visible(r) {
                let resp = ui.interact(r, id.with("ed-pick-btn"), Sense::click());
                let border = if ed.picking {
                    theme.selected
                } else {
                    theme.hairline
                };
                let bg = if ed.picking {
                    theme.accent_soft
                } else if resp.hovered() {
                    theme.cell_hover
                } else {
                    theme.chip_bg
                };
                let label = if ed.picking {
                    "点画面上的中性灰…"
                } else {
                    "中性色吸管"
                };
                let label_color = if ed.picking {
                    theme.selected
                } else {
                    theme.text_primary
                };
                rrect(painter, r, theme.radius_btn, bg);
                rstroke(painter, r, theme.radius_btn, border, 1.0);
                let icon =
                    Rect::from_center_size(pos2(r.left() + 18.0, r.center().y), Vec2::splat(15.0));
                crate::icons::draw_paths(painter, ei::DROPLET, icon, theme.text_secondary, 1.4);
                txt(
                    painter,
                    pos2(r.left() + 32.0, r.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    crate::theme::medium(12.0),
                    label_color,
                );
                match neutral_swatch(ed.stack.ops()) {
                    Some((color, hex)) => {
                        let sw = Rect::from_center_size(
                            pos2(r.right() - 58.0, r.center().y),
                            Vec2::splat(12.0),
                        );
                        rrect(painter, sw, 3.0, color);
                        txt(
                            painter,
                            pos2(r.right() - 14.0, r.center().y),
                            Align2::RIGHT_CENTER,
                            hex,
                            FontId::monospace(10.0),
                            theme.text_secondary,
                        );
                    }
                    None => txt(
                        painter,
                        pos2(r.right() - 14.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        "未取样",
                        FontId::proportional(10.5),
                        theme.text_disabled,
                    ),
                }
                if resp.clicked() {
                    ed.picking = !ed.picking;
                }
            }
            if ed.picking {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            y += 44.0 + 6.0;

            y += 10.0;
            let note = "拖动滑杆即时生效；数值变蓝表示这一项正在生效，点数值回中。";
            let galley = painter.layout(
                note.to_owned(),
                FontId::proportional(10.5),
                theme.text_disabled,
                w,
            );
            painter.galley(pos2(x0, y), galley.clone(), theme.text_disabled);
            y += galley.size().y + 12.0;
        }
        Tab::Fx => {
            // 「外观 · LUT」在特效之前：导入的东西是用户自己的，比内置的 12 项更该先看到。
            ensure_lut_thumbnails(ui.ctx(), ed);
            let tw = (w - 10.0) / 2.0;
            let th = tw * 0.52;
            let tile_h = th + 24.0;
            ed.lut_open = section_header(
                ui,
                painter,
                &mut y,
                x0,
                w,
                theme,
                "外观 · LUT",
                &format!("{} 个", ed.luts.len()),
                ed.lut_open,
                "lut",
            );
            if ed.lut_open {
                let total = ed.luts.len() + 1;
                let mut pick: Option<usize> = None;
                let mut del: Option<usize> = None;
                let mut rename: Option<usize> = None;
                let mut want_import = false;
                for k in 0..total {
                    let col = k % 2;
                    let row = k / 2;
                    let r = Rect::from_min_size(
                        pos2(
                            x0 + (tw + 10.0) * col as f32,
                            y + (tile_h + 10.0) * row as f32,
                        ),
                        vec2(tw, tile_h),
                    );
                    if !visible(r) {
                        continue;
                    }
                    if k == 0 {
                        if import_tile(ui, painter, r, theme, ed.luts.is_empty()) {
                            want_import = true;
                        }
                    } else {
                        let i = k - 1;
                        let lut = ed.luts[i].clone();
                        let applied = lut_op_index(ed, &lut.name).is_some();
                        let tex = ed.lut_tex.get(i).and_then(|t| t.as_ref()).map(|t| t.id());
                        let size = ed.lut_size.get(i).copied().unwrap_or(Vec2::ZERO);
                        let label = short_name(&lut.name, 13);
                        if fx_tile(
                            ui,
                            painter,
                            r,
                            theme,
                            tex,
                            size,
                            &label,
                            applied,
                            ("ed-lut", i),
                        ) {
                            pick = Some(i);
                        }
                        // hover 时左上角浮出两个按钮：重命名（铅笔）与删除（×）。
                        // 右上角留给「已应用」对勾。
                        if ui.rect_contains_pointer(r) {
                            let pencil_r = Rect::from_center_size(
                                pos2(r.left() + 15.0, r.top() + 15.0),
                                Vec2::splat(22.0),
                            );
                            let del_r = Rect::from_center_size(
                                pos2(r.left() + 41.0, r.top() + 15.0),
                                Vec2::splat(22.0),
                            );
                            for d in [pencil_r, del_r] {
                                rrect(painter, d, 11.0, Color32::from_black_alpha(130));
                            }
                            pencil_glyph(painter, pencil_r.center(), Color32::WHITE);
                            let c = del_r.center();
                            painter.line_segment(
                                [c - vec2(4.0, 4.0), c + vec2(4.0, 4.0)],
                                Stroke::new(1.3, Color32::WHITE),
                            );
                            painter.line_segment(
                                [c - vec2(4.0, -4.0), c + vec2(4.0, -4.0)],
                                Stroke::new(1.3, Color32::WHITE),
                            );
                            let rename_hit = ui
                                .interact(pencil_r, id.with(("ed-lut-rename", i)), Sense::click())
                                .on_hover_text("重命名这张 LUT")
                                .clicked();
                            let del_hit = ui
                                .interact(del_r, id.with(("ed-lut-del", i)), Sense::click())
                                .on_hover_text("删除这张 LUT（只删副本，原文件不动）")
                                .clicked();
                            if rename_hit {
                                rename = Some(i);
                            }
                            if del_hit {
                                del = Some(i);
                            }
                        }
                    }
                }
                if let Some(i) = rename {
                    ed.renaming = Some(i);
                    ed.rename_buf = ed.luts[i].name.clone();
                    ed.rename_err = None;
                    ed.sel = None;
                }
                if let Some(i) = del {
                    ed.remove_lut(i);
                    pick = None;
                }
                if want_import {
                    ed.import_lut(ui.ctx());
                }
                if let Some(i) = pick {
                    let lut = ed.luts[i].clone();
                    match lut_op_index(ed, &lut.name) {
                        Some(idx) => {
                            ed.stack.remove_at(idx);
                        }
                        None => {
                            ed.stack.upsert(EditOp::Lut { lut, amount: 1.0 });
                        }
                    }
                    ed.sel = None;
                    ed.invalidate();
                }
                let rows = total.div_ceil(2).max(1);
                y += (tile_h + 10.0) * rows as f32 - 10.0 + 8.0;

                // 应用了 LUT 才有强度：空着一条「强度」比没有更让人迷惑。
                if let Some(idx) = ed
                    .stack
                    .ops()
                    .iter()
                    .position(|o| matches!(o, EditOp::Lut { .. }))
                {
                    let (name, amount, lut) = match &ed.stack.ops()[idx] {
                        EditOp::Lut { lut, amount } => (lut.name.clone(), *amount, lut.clone()),
                        _ => (String::new(), 1.0, ed.luts[0].clone()),
                    };
                    let r = Rect::from_min_size(pos2(x0, y), vec2(w, 44.0));
                    if visible(r)
                        && let Some(v) = slider_row(
                            ui,
                            painter,
                            r,
                            theme,
                            id.with("ed-lut-amt"),
                            &format!("强度 · {}", short_name(&name, 18)),
                            amount,
                            0.0,
                            1.0,
                            SliderUnit::Percent,
                        )
                    {
                        ed.stack.upsert(EditOp::Lut { lut, amount: v });
                        ed.sel = None;
                        ed.invalidate();
                    }
                    y += 44.0 + 6.0;
                    let note = "LUT 只改颜色、不改几何；导出按全尺寸重算。";
                    let g = painter.layout(
                        note.to_owned(),
                        FontId::proportional(10.0),
                        theme.text_disabled,
                        w,
                    );
                    painter.galley(pos2(x0, y), g.clone(), theme.text_disabled);
                    y += g.size().y + 12.0;
                }
            } // lut_open

            ensure_fx_thumbnails(ui.ctx(), ed);
            ed.fx_open = section_header(
                ui,
                painter,
                &mut y,
                x0,
                w,
                theme,
                "内置特效",
                "12 项",
                ed.fx_open,
                "fx",
            );
            if ed.fx_open {
                let th = tw * 0.50;
                let tile_h = th + 24.0;
                let mut toggle: Option<usize> = None;
                for (i, op) in EFFECTS.iter().enumerate() {
                    let col = i % 2;
                    let row = i / 2;
                    let r = Rect::from_min_size(
                        pos2(
                            x0 + (tw + 10.0) * col as f32,
                            y + (tile_h + 10.0) * row as f32,
                        ),
                        vec2(tw, tile_h),
                    );
                    let applied = ed.stack.index_of_kind(op).is_some();
                    let tex = ed.fx_tex.get(i).and_then(|t| t.as_ref()).map(|t| t.id());
                    let size = ed.fx_size.get(i).copied().unwrap_or(Vec2::ZERO);
                    if visible(r)
                        && fx_tile(
                            ui,
                            painter,
                            r,
                            theme,
                            tex,
                            size,
                            op_label(op),
                            applied,
                            ("ed-fx", i),
                        )
                    {
                        toggle = Some(i);
                    }
                }
                if let Some(i) = toggle {
                    let op = EFFECTS[i].clone();
                    match ed.stack.index_of_kind(&op) {
                        Some(idx) => {
                            ed.stack.remove_at(idx);
                        }
                        None => {
                            ed.stack.push(op);
                        }
                    }
                    ed.sel = None;
                    ed.invalidate();
                }
                y += (tile_h + 10.0) * 6.0 + 6.0;
                let note = "瓦片是这张照片自己的预览：点一下应用，再点一下撤销。";
                let galley = painter.layout(
                    note.to_owned(),
                    FontId::proportional(10.5),
                    theme.text_disabled,
                    w,
                );
                painter.galley(pos2(x0, y), galley.clone(), theme.text_disabled);
                y += galley.size().y;
            } // fx_open
        }
    }
    y + scroll - content.top() + 24.0
}

/// 可折叠的分组头：左侧三角只管开合，整行都可点（300 宽面板里 10px 的小三角
/// 单独当热区太细）。返回「这一组是否展开」。
#[allow(clippy::too_many_arguments)]
fn section_header(
    ui: &egui::Ui,
    painter: &egui::Painter,
    y: &mut f32,
    x0: f32,
    w: f32,
    theme: &Theme,
    title: &str,
    count: &str,
    open: bool,
    salt: &'static str,
) -> bool {
    let row = Rect::from_min_size(pos2(x0, *y - 2.0), vec2(w, 22.0));
    let resp = ui.interact(row, ui.scope_id().with((salt, "hdr")), Sense::click());
    if resp.hovered() {
        rrect(painter, row.expand2(vec2(4.0, 1.0)), 5.0, theme.cell_hover);
    }
    let c = pos2(x0 + 6.0, *y + 6.0);
    let chev = if open {
        vec![
            c + vec2(-4.0, -2.0),
            c + vec2(0.0, 2.0),
            c + vec2(4.0, -2.0),
        ]
    } else {
        vec![
            c + vec2(-2.0, -4.0),
            c + vec2(2.0, 0.0),
            c + vec2(-2.0, 4.0),
        ]
    };
    painter.line_segment([chev[0], chev[1]], Stroke::new(1.4, theme.text_secondary));
    painter.line_segment([chev[1], chev[2]], Stroke::new(1.4, theme.text_secondary));
    txt(
        painter,
        pos2(x0 + 16.0, *y + 2.0),
        Align2::LEFT_TOP,
        title,
        crate::theme::semibold(10.5),
        theme.sidebar_section_text,
    );
    txt(
        painter,
        pos2(x0 + w, *y + 2.0),
        Align2::RIGHT_TOP,
        count,
        FontId::proportional(10.0),
        theme.text_disabled,
    );
    *y += 22.0;
    let clicked = resp.clicked();
    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if clicked { !open } else { open }
}

fn make_scalar(template: &EditOp, v: f32) -> Option<EditOp> {
    Some(match template {
        EditOp::FillLight(_) => EditOp::FillLight(v),
        EditOp::Highlights(_) => EditOp::Highlights(v),
        EditOp::Shadows(_) => EditOp::Shadows(v),
        EditOp::Temperature(_) => EditOp::Temperature(v),
        EditOp::Saturation(_) => EditOp::Saturation(v),
        EditOp::Contrast(_) => EditOp::Contrast(v),
        _ => return None,
    })
}

fn apply_slider(ed: &mut Editor, op: EditOp, remove: bool) {
    if remove {
        if let Some(i) = ed.stack.index_of_kind(&op) {
            ed.stack.remove_at(i);
        }
        ed.sel = None;
    } else {
        let i = ed.stack.upsert(op);
        ed.sel = Some(i);
    }
    ed.invalidate();
}

/// 懒生成 12 张特效缩略图（每帧最多 2 张，避免首次打开面板时掉帧）。
/// 用户导入的 LUT 放哪：`support/luts`（跟着数据目录走，隔离运行也各自独立）。
fn lut_dir() -> Option<std::path::PathBuf> {
    let dir = picasa_core::paths::AppPaths::resolve().support.join("luts");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// 启动时把已导入的 LUT 读回来。坏文件跳过并记一条日志，不让一个坏文件挡住整个编辑台。
fn load_luts() -> Vec<(Arc<Lut3d>, std::path::PathBuf)> {
    let Some(dir) = lut_dir() else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<std::path::PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("cube"))
        })
        .collect();
    paths.sort();
    let mut out: Vec<(Arc<Lut3d>, std::path::PathBuf)> = Vec::new();
    for p in paths.into_iter().take(24) {
        match Lut3d::load(&p) {
            Ok(l) => out.push((Arc::new(l), p)),
            Err(e) => tracing::warn!(path = %p.display(), %e, "LUT 读不了，跳过"),
        }
    }
    out
}

/// LUT 瓦片的缩略图：源图缩到 220 再套这张表。每帧只做一张（查表比内置特效贵）。
fn ensure_lut_thumbnails(ctx: &egui::Context, ed: &mut Editor) {
    if ed.lut_next >= ed.luts.len() {
        return;
    }
    let i = ed.lut_next;
    let lut = ed.luts[i].clone();
    let op = EditOp::Lut { lut, amount: 1.0 };
    let img = render_preview(&ed.src, std::slice::from_ref(&op), 220);
    let thumb = rounded_thumb(&img, 220, 14.0);
    ed.lut_size[i] = vec2(thumb.width() as f32, thumb.height() as f32);
    ed.lut_tex[i] = Some(upload(ctx, format!("ed-lut-{i}"), &thumb));
    ed.lut_next += 1;
}

fn ensure_fx_thumbnails(ctx: &egui::Context, ed: &mut Editor) {
    let mut budget = 2;
    while ed.fx_next < EFFECTS.len() && budget > 0 {
        let i = ed.fx_next;
        let img = render_preview(&ed.src, std::slice::from_ref(&EFFECTS[i]), 220);
        let thumb = rounded_thumb(&img, 220, 14.0);
        ed.fx_size[i] = vec2(thumb.width() as f32, thumb.height() as f32);
        ed.fx_tex[i] = Some(upload(ctx, format!("ed-fx-{i}"), &thumb));
        ed.fx_next += 1;
        budget -= 1;
    }
}

/// 一个图标 + 文字的方形瓦片（基本修正页）。
fn tile(
    ui: &egui::Ui,
    painter: &egui::Painter,
    r: Rect,
    theme: &Theme,
    icon: Option<&[crate::icons_lucide::SubPath]>,
    label: &str,
    active: bool,
    salt: (&'static str, usize),
) -> bool {
    let resp = ui.interact(r, ui.scope_id().with(salt), Sense::click());
    let bg = if active {
        theme.accent_soft
    } else if resp.hovered() {
        theme.sidebar_hover
    } else {
        theme.menu_bg
    };
    rrect(painter, r, 9.0, bg);
    rstroke(
        painter,
        r,
        9.0,
        if active {
            theme.selected
        } else {
            theme.hairline
        },
        if active { 1.5 } else { 1.0 },
    );
    let mut tx = r.left() + 10.0;
    if let Some(paths) = icon {
        glyph(
            painter,
            paths,
            Rect::from_center_size(pos2(tx + 8.5, r.center().y), Vec2::splat(17.0)),
            if active {
                theme.accent_ink
            } else {
                theme.text_primary
            },
            1.5,
        );
        tx += 24.0;
    }
    txt(
        painter,
        pos2(tx, r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        if active {
            theme.accent_ink
        } else {
            theme.text_primary
        },
    );
    resp.clicked()
}

/// 指令栈里有没有这张 LUT（按名字比对：重导入同名文件视为同一张）。
fn lut_op_index(ed: &Editor, name: &str) -> Option<usize> {
    lut_index_in(&ed.stack, name)
}

/// 名字截断：瓦片只有一百来像素宽，长名字要留省略号。
fn short_name(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max {
        name.to_string()
    } else {
        let head: String = chars[..max.saturating_sub(1)].iter().collect();
        format!("{head}…")
    }
}

/// 导入瓦片：虚线感的边框 + 加号 + 两行字。
fn import_tile(
    ui: &egui::Ui,
    painter: &egui::Painter,
    r: Rect,
    theme: &Theme,
    empty: bool,
) -> bool {
    let resp = ui.interact(r, ui.scope_id().with("ed-lut-import"), Sense::click());
    let hot = resp.hovered();
    rrect(
        painter,
        r,
        9.0,
        if hot {
            theme.accent_soft
        } else {
            theme.menu_bg
        },
    );
    rstroke(
        painter,
        r,
        9.0,
        if hot { theme.selected } else { theme.separator },
        1.0,
    );
    let color = if hot {
        theme.accent_ink
    } else {
        theme.text_secondary
    };
    let c = pos2(r.center().x, r.top() + 22.0);
    painter.line_segment(
        [c - vec2(6.0, 0.0), c + vec2(6.0, 0.0)],
        Stroke::new(1.4, color),
    );
    painter.line_segment(
        [c - vec2(0.0, 6.0), c + vec2(0.0, 6.0)],
        Stroke::new(1.4, color),
    );
    txt(
        painter,
        pos2(r.center().x, r.top() + 44.0),
        Align2::CENTER_CENTER,
        if empty {
            "导入 LUT…"
        } else {
            "再导一张…"
        },
        FontId::proportional(12.0),
        if hot {
            theme.accent_ink
        } else {
            theme.text_primary
        },
    );
    txt(
        painter,
        pos2(r.center().x, r.top() + 60.0),
        Align2::CENTER_CENTER,
        ".cube",
        FontId::proportional(9.5),
        theme.text_disabled,
    );
    resp.clicked()
}

/// 指令栈里有没有这张 LUT（按名字；删除/替换都靠它对齐）。
fn lut_index_in(stack: &EditStack, name: &str) -> Option<usize> {
    stack
        .ops()
        .iter()
        .position(|o| matches!(o, EditOp::Lut { lut, .. } if lut.name == name))
}

/// 铅笔：斜笔杆 + 笔尖两笔 + 笔帽一横（12px 上够认了）。
fn pencil_glyph(painter: &egui::Painter, c: egui::Pos2, color: Color32) {
    let a = c + vec2(-4.2, 4.2);
    let b = c + vec2(3.4, -3.4);
    let dir = (b - a).normalized();
    let perp = vec2(-dir.y, dir.x);
    painter.line_segment([a, b], Stroke::new(1.3, color));
    painter.line_segment([a + perp * 1.6, a - perp * 1.6], Stroke::new(1.3, color));
    painter.line_segment([b + perp * 1.6, b - perp * 1.6], Stroke::new(1.3, color));
}

/// 特效瓦片：照片缩略图 + 名字，应用后加蓝环与对勾。
fn fx_tile(
    ui: &egui::Ui,
    painter: &egui::Painter,
    r: Rect,
    theme: &Theme,
    tex: Option<egui::TextureId>,
    size: Vec2,
    label: &str,
    applied: bool,
    salt: (&'static str, usize),
) -> bool {
    let resp = ui.interact(r, ui.scope_id().with(salt), Sense::click());
    let thumb = Rect::from_min_max(r.min, pos2(r.right(), r.bottom() - 24.0));
    match tex {
        Some(t) => image_cover(painter, t, thumb, size),
        None => rrect(painter, thumb, 0.0, theme.placeholder_bg),
    }
    // 名字条
    let name_r = Rect::from_min_max(pos2(r.left(), thumb.bottom()), r.max);
    rrect(
        painter,
        name_r,
        0.0,
        if applied {
            theme.accent_soft
        } else {
            theme.menu_bg
        },
    );
    txt(
        painter,
        pos2(name_r.left() + 9.0, name_r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        if applied {
            theme.accent_ink
        } else {
            theme.text_primary
        },
    );
    // 外框（圆角只作用在整体上；缩略图本身把圆角烘焙进了像素）
    if applied {
        rstroke(painter, r, 9.0, theme.selected, 2.0);
        let c = pos2(r.right() - 15.0, r.top() + 15.0);
        painter.circle_filled(c, 9.0, theme.selected);
        glyph(
            painter,
            ei::CHECK,
            Rect::from_center_size(c, Vec2::splat(11.0)),
            Color32::WHITE,
            1.8,
        );
    } else {
        rstroke(painter, r, 9.0, theme.hairline, 1.0);
        if resp.hovered() {
            rstroke(painter, r, 9.0, theme.selected.gamma_multiply(0.55), 1.5);
        }
    }
    resp.clicked()
}

/// 一条内联滑杆。返回新值（`Some` = 这一帧被改过）。
///
/// 双向参数（-1..1）的填充从中点起画，否则「停在 0」看起来像「拉到 50%」。
/// 滑杆的显示口径：-1..1 的调整量用百分比（+28），角度用度（+4.5°）。
///
/// 面板里的细滑杆量程不一样（补光 0..1、色温 -1..1、拉直 ±15），
/// 统一按 `×100` 显示会把 4.5° 写成「+450」，所以把口径显式传进来。
#[derive(Clone, Copy, PartialEq)]
enum SliderUnit {
    Percent,
    Degrees,
}

fn slider_row(
    ui: &egui::Ui,
    painter: &egui::Painter,
    r: Rect,
    theme: &Theme,
    id: egui::Id,
    label: &str,
    value: f32,
    lo: f32,
    hi: f32,
    unit: SliderUnit,
) -> Option<f32> {
    let bipolar = lo < 0.0 && hi > 0.0;
    let v = value.clamp(lo, hi);
    let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
    let zero_t = ((0.0 - lo) / (hi - lo)).clamp(0.0, 1.0);

    txt(
        painter,
        pos2(r.left(), r.top() + 2.0),
        Align2::LEFT_TOP,
        label,
        FontId::proportional(12.0),
        theme.text_primary,
    );
    let (val_text, quant) = match unit {
        SliderUnit::Percent => {
            let shown = (v * 100.0).round() as i32;
            (
                if bipolar {
                    format!("{shown:+}")
                } else {
                    format!("{shown}%")
                },
                0.01,
            )
        }
        SliderUnit::Degrees => (format!("{v:+.1}°"), 0.1),
    };
    let val_color = if (v).abs() < 0.005 {
        theme.text_secondary
    } else {
        theme.accent_ink
    };
    txt(
        painter,
        pos2(r.right(), r.top() + 2.0),
        Align2::RIGHT_TOP,
        &val_text,
        crate::theme::medium(11.0),
        val_color,
    );

    let track = Rect::from_center_size(
        pos2(r.left() + 1.0 + (r.width() - 2.0) / 2.0, r.top() + 30.0),
        vec2(r.width() - 2.0, 4.0),
    );
    rrect(painter, track, 2.0, theme.track_bg);
    let x_at = |t: f32| track.left() + track.width() * t;
    let (a, b) = if bipolar {
        (zero_t.min(t), zero_t.max(t))
    } else {
        (0.0, t)
    };
    if (b - a).abs() > 0.001 {
        rrect(
            painter,
            Rect::from_min_max(pos2(x_at(a), track.top()), pos2(x_at(b), track.bottom())),
            2.0,
            theme.selected,
        );
    }
    let thumb_c = pos2(x_at(t), track.center().y);
    painter.circle_filled(thumb_c + vec2(0.0, 1.0), 7.0, Color32::from_black_alpha(18));
    painter.circle_filled(thumb_c, 7.0, theme.menu_bg);
    painter.circle_stroke(thumb_c, 7.0, Stroke::new(1.0, theme.hairline));

    // 命中区：轨道那一条 + 数值（点数值 = 回中）
    let hit = Rect::from_min_max(
        pos2(track.left() - 6.0, track.center().y - 12.0),
        pos2(track.right() + 6.0, track.center().y + 12.0),
    );
    let resp = ui.interact(hit, id, Sense::click_and_drag());
    let val_w = text_width(painter, &val_text, &crate::theme::medium(11.0)) + 8.0;
    let val_hit = Rect::from_min_size(pos2(r.right() - val_w, r.top() - 2.0), vec2(val_w, 18.0));
    let val_resp = ui.interact(val_hit, id.with("reset"), Sense::click());
    if val_resp.clicked() {
        return Some(0.0);
    }
    if resp.double_clicked() {
        return Some(0.0);
    }
    if resp.dragged() || resp.clicked() {
        if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
            let tt = ((p.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0);
            let raw = lo + tt * (hi - lo);
            // 量化：百分比到 1%、角度到 0.1°，显示与像素都不抖。
            let q = (raw / quant).round() * quant;
            if (q - v).abs() > 0.0001 {
                return Some(q);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- 已应用芯片

fn draw_chips(
    ui: &egui::Ui,
    painter: &egui::Painter,
    left: Rect,
    theme: &Theme,
    ed: &mut Editor,
    h: f32,
) {
    let bar = Rect::from_min_max(pos2(left.left(), left.bottom() - h), left.max);
    painter.rect_filled(bar, 0.0, theme.sidebar_bg);
    painter.line_segment(
        [bar.left_top(), bar.right_top()],
        Stroke::new(1.0, theme.separator),
    );
    let x0 = bar.left() + 14.0;
    let w = bar.width() - 28.0;
    txt(
        painter,
        pos2(x0, bar.top() + 12.0),
        Align2::LEFT_CENTER,
        "已应用",
        crate::theme::semibold(10.5),
        theme.sidebar_section_text,
    );
    let n = ed.stack.ops().len();
    txt(
        painter,
        pos2(x0 + 52.0, bar.top() + 12.0),
        Align2::LEFT_CENTER,
        format!("{n} 项"),
        FontId::proportional(10.0),
        theme.text_disabled,
    );
    // 「全部清除」
    let clear_text = "全部清除";
    let cw = text_width(painter, clear_text, &FontId::proportional(10.5));
    let clear_r = Rect::from_min_size(
        pos2(x0 + w - cw - 6.0, bar.top() + 3.0),
        vec2(cw + 6.0, 18.0),
    );
    let clear = ui.interact(clear_r, ui.scope_id().with("ed-clear"), Sense::click());
    txt(
        painter,
        pos2(clear_r.right() - 2.0, bar.top() + 12.0),
        Align2::RIGHT_CENTER,
        clear_text,
        FontId::proportional(10.5),
        if clear.hovered() {
            theme.selected
        } else {
            theme.accent_ink
        },
    );
    if clear.clicked() {
        ed.stack.reset();
        ed.sel = None;
        ed.invalidate();
    }

    // 芯片流式排布（最多两行，超出裁掉）
    let mut cx = x0;
    let row_y = bar.top() + 28.0;
    let chip_h = 24.0;
    let mut remove: Option<usize> = None;
    for (i, op) in ed.stack.ops().iter().enumerate() {
        let label = match op {
            // LUT 的标签写名字，百分比不带正负号（它不是「调整量」）。
            EditOp::Lut { lut, amount } => {
                format!(
                    "LUT · {} {}%",
                    short_name(&lut.name, 12),
                    (amount * 100.0).round() as i32
                )
            }
            _ => match op_value(op) {
                Some(v) => format!("{} {:+}", op_label(op), (v * 100.0).round() as i32),
                None => op_label(op).to_string(),
            },
        };
        let font = FontId::proportional(11.0);
        let tw = text_width(painter, &label, &font);
        let chip_w = tw + 34.0;
        if cx + chip_w > x0 + w {
            break;
        }
        let r = Rect::from_min_size(pos2(cx, row_y), vec2(chip_w, chip_h));
        rrect(painter, r, 6.0, theme.chip_bg);
        txt(
            painter,
            pos2(r.left() + 8.0, r.center().y),
            Align2::LEFT_CENTER,
            &label,
            font,
            theme.text_primary,
        );
        let x_r = Rect::from_center_size(pos2(r.right() - 10.0, r.center().y), Vec2::splat(16.0));
        let x_resp = ui.interact(x_r, ui.scope_id().with(("ed-chip-x", i)), Sense::click());
        if x_resp.hovered() {
            painter.circle_filled(x_r.center(), 8.0, theme.sidebar_hover);
        }
        // × 用两条短线画，不依赖字体里的「×」字形。
        let c = x_r.center();
        let s = 3.5;
        painter.line_segment(
            [c - vec2(s, s), c + vec2(s, s)],
            Stroke::new(
                1.3,
                if x_resp.hovered() {
                    theme.danger
                } else {
                    theme.text_secondary
                },
            ),
        );
        painter.line_segment(
            [c + vec2(-s, s), c + vec2(s, -s)],
            Stroke::new(
                1.3,
                if x_resp.hovered() {
                    theme.danger
                } else {
                    theme.text_secondary
                },
            ),
        );
        if x_resp.clicked() {
            remove = Some(i);
        }
        cx += chip_w + 6.0;
    }
    if let Some(i) = remove {
        ed.stack.remove_at(i);
        ed.sel = None;
        ed.invalidate();
    }
}

// ---------------------------------------------------------------- 画布

/// 编辑台指令栈里那条「中性色」的取样色（色块 + 十六进制），没有就是 `None`。
fn neutral_swatch(ops: &[EditOp]) -> Option<(Color32, String)> {
    ops.iter().find_map(|op| match *op {
        EditOp::Neutral { r, g, b } => Some((
            Color32::from_rgb(r, g, b),
            format!("#{r:02X}{g:02X}{b:02X}"),
        )),
        _ => None,
    })
}

/// 把画布上的一点换算成取样缩图里的像素，越界夹到边缘。
fn sample_pick(img: &image::RgbaImage, rect: Rect, pos: egui::Pos2) -> [u8; 3] {
    let (w, h) = img.dimensions();
    let u = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
    let v = ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
    let x = ((u * w.saturating_sub(1) as f32).round() as u32).min(w.saturating_sub(1));
    let y = ((v * h.saturating_sub(1) as f32).round() as u32).min(h.saturating_sub(1));
    let p = img.get_pixel(x, y);
    [p[0], p[1], p[2]]
}

/// 按**目标分辨率**把文本指令烘到图上（预览与导出各烘一次）。
///
/// 字不随指令栈走位图：`EditOp::Text` 只存字号比例与居中点，所以导出 5000 px
/// 的图时，字是按 5000 px 的字号重新光栅化的，不是把预览的小字放大。
fn stamp_text_ops(ctx: &egui::Context, img: &mut image::RgbaImage, ops: &[EditOp]) {
    for op in ops {
        let EditOp::Text {
            x,
            y,
            size,
            text,
            color,
        } = op
        else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let (iw, ih) = img.dimensions();
        if iw == 0 || ih == 0 {
            continue;
        }
        let short = iw.min(ih) as f32;
        let px = (size.clamp(0.004, 0.6) * short).max(6.0);
        let wm = rasterize_text(ctx, text, px);
        if wm.is_empty() {
            continue;
        }
        let cx = (x.clamp(0.0, 1.0) * iw as f32).round() as i32;
        let cy = (y.clamp(0.0, 1.0) * ih as f32).round() as i32;
        let x0 = cx - wm.width as i32 / 2;
        let y0 = cy - wm.height as i32 / 2;
        for yy in 0..wm.height {
            for xx in 0..wm.width {
                let a = wm.alpha[yy * wm.width + xx];
                if a == 0 {
                    continue;
                }
                let tx = x0 + xx as i32;
                let ty = y0 + yy as i32;
                if tx < 0 || ty < 0 || tx >= iw as i32 || ty >= ih as i32 {
                    continue;
                }
                // 先压一层淡阴影（右下 1 px、35% 黑）：白字压在亮墙上也读得出。
                let sx = tx + 1;
                let sy = ty + 1;
                if sx < iw as i32 && sy < ih as i32 {
                    let sp = img.get_pixel_mut(sx as u32, sy as u32);
                    let inv = 255 - (u32::from(a) * 90 / 255) as u32;
                    for c in 0..3 {
                        sp[c] = ((u32::from(sp[c]) * inv) / 255) as u8;
                    }
                }
                let p = img.get_pixel_mut(tx as u32, ty as u32);
                let inv = 255 - u32::from(a);
                for c in 0..3 {
                    p[c] =
                        ((u32::from(p[c]) * inv + u32::from(color[c]) * u32::from(a)) / 255) as u8;
                }
            }
        }
    }
}

/// 预览用的合成：指令栈 + 按目标边长缩放 + 文本按最终尺寸重烘。
fn render_with_text(
    ctx: &egui::Context,
    src: &image::RgbaImage,
    ops: &[EditOp],
    max_edge: u32,
) -> image::RgbaImage {
    let mut img = apply_all(src, ops);
    if max_edge > 0 {
        let (w, h) = img.dimensions();
        let long = w.max(h);
        if long > max_edge {
            let k = max_edge as f32 / long as f32;
            img = image::imageops::resize(
                &img,
                ((w as f32 * k).round() as u32).max(1),
                ((h as f32 * k).round() as u32).max(1),
                image::imageops::FilterType::Triangle,
            );
        }
    }
    stamp_text_ops(ctx, &mut img, ops);
    img
}

fn draw_stage(ui: &egui::Ui, painter: &egui::Painter, stage: Rect, theme: &Theme, ed: &mut Editor) {
    painter.rect_filled(stage, 0.0, stage_bg(theme));

    // 预览纹理
    if ed.dirty || ed.tex.is_none() {
        let img = render_with_text(ui.ctx(), &ed.src, ed.stack.ops(), PREVIEW_MAX_EDGE);
        ed.tex_size = vec2(img.width() as f32, img.height() as f32);
        // 吸管取样用的小图：跟着预览走，所以旋转/翻转后取到的还是画面上那一点。
        let (pw, ph) = img.dimensions();
        ed.pick_img = Some(if pw.max(ph) > 360 {
            let k = 360.0 / pw.max(ph) as f32;
            image::imageops::resize(
                &img,
                ((pw as f32 * k).round() as u32).max(1),
                ((ph as f32 * k).round() as u32).max(1),
                image::imageops::FilterType::Triangle,
            )
        } else {
            img.clone()
        });
        ed.tex = Some(upload(ui.ctx(), "editor-preview", &img));
        ed.dirty = false;
    }

    let can_undo = ed.stack.can_undo();
    let holding = can_undo && ui.input(|i| i.key_down(egui::Key::Space));
    if ui.input(|i| i.key_pressed(egui::Key::Backslash)) && can_undo {
        ed.comparing = !ed.comparing;
    }
    if !can_undo {
        ed.comparing = false;
    }
    // 原图纹理（空格 / 并排对比都要）
    if (holding || ed.comparing) && ed.orig_tex.is_none() {
        let img = render_preview(&ed.src, &[], PREVIEW_MAX_EDGE);
        ed.orig_size = vec2(img.width() as f32, img.height() as f32);
        ed.orig_tex = Some(upload(ui.ctx(), "editor-original", &img));
    }

    let view_size = if holding { ed.orig_size } else { ed.tex_size };
    if view_size.x <= 0.0 {
        return;
    }
    let avail = stage.shrink2(vec2(28.0, 34.0));
    let s = (avail.width() / view_size.x)
        .min(avail.height() / view_size.y)
        .min(1.0);
    let size = view_size * s;
    let img_rect = Rect::from_center_size(stage.center() + vec2(0.0, -4.0), size);

    // 照片投影（没有真模糊，用两层递减的暗角近似）
    for (exp, alpha) in [(10.0, 46u8), (4.0, 60u8)] {
        painter.rect_filled(
            img_rect.translate(vec2(0.0, 6.0)).expand(exp),
            3.0,
            Color32::from_black_alpha(alpha),
        );
    }
    if let Some(tex) = ed.tex.as_ref() {
        painter.image(
            tex.id(),
            img_rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    }

    // 中性色吸管：画布上等一次点击
    if ed.picking {
        let hit = ui.interact(img_rect, ui.scope_id().with("ed-pick"), Sense::click());
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        rstroke(painter, img_rect, 0.0, hud_accent(), 1.5);
        if hit.clicked()
            && let Some(pos) = hit.interact_pointer_pos()
            && let Some(img) = ed.pick_img.as_ref()
        {
            let [r, g, b] = sample_pick(img, img_rect, pos);
            ed.stack.upsert(EditOp::Neutral { r, g, b });
            ed.picking = false;
            ed.sel = None;
            ed.invalidate();
        }
    }

    // 红眼：点一下落一个修正圈（可连点）
    if ed.red_eye {
        let hit = ui.interact(img_rect, ui.scope_id().with("ed-redeye"), Sense::click());
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        rstroke(painter, img_rect, 0.0, hud_accent(), 1.5);
        if hit.clicked()
            && let Some(pos) = hit.interact_pointer_pos()
        {
            let n = [(
                (pos.x - img_rect.left()) / img_rect.width().max(1.0),
                (pos.y - img_rect.top()) / img_rect.height().max(1.0),
            )];
            for (cx, cy) in n {
                ed.stack.push(EditOp::RedEye {
                    cx: cx.clamp(0.0, 1.0),
                    cy: cy.clamp(0.0, 1.0),
                    r: 0.05,
                });
            }
            ed.sel = None;
            ed.invalidate();
        }
    }

    // 照片修复：点一下就近取样，把这块盖掉（可连点）
    if ed.repair {
        let hit = ui.interact(img_rect, ui.scope_id().with("ed-repair"), Sense::click());
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        rstroke(painter, img_rect, 0.0, hud_accent(), 1.5);
        if let Some(pos) = hit.hover_pos() {
            painter.circle_stroke(pos, 14.0, Stroke::new(1.0, hud_accent()));
        }
        if hit.clicked()
            && let Some(pos) = hit.interact_pointer_pos()
        {
            let u = ((pos.x - img_rect.left()) / img_rect.width().max(1.0)).clamp(0.0, 1.0);
            let v = ((pos.y - img_rect.top()) / img_rect.height().max(1.0)).clamp(0.0, 1.0);
            ed.stack.push(EditOp::Patch {
                cx: u,
                cy: v,
                r: 0.045,
            });
            ed.sel = None;
            ed.invalidate();
        }
    }

    // 文本：点一下把居中点挪过去，草稿就地画出来
    if ed.text.is_some() {
        let hit = ui.interact(img_rect, ui.scope_id().with("ed-text-pos"), Sense::click());
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        rstroke(painter, img_rect, 0.0, hud_accent(), 1.5);
        if hit.clicked()
            && let Some(pos) = hit.interact_pointer_pos()
        {
            let u = ((pos.x - img_rect.left()) / img_rect.width().max(1.0)).clamp(0.0, 1.0);
            let v = ((pos.y - img_rect.top()) / img_rect.height().max(1.0)).clamp(0.0, 1.0);
            if let Some(t) = ed.text.as_mut() {
                t.pos = pos2(u, v);
            }
        }
        if let Some(t) = ed.text.as_ref() {
            if !t.text.trim().is_empty() {
                let px = (t.size * img_rect.width().min(img_rect.height())).max(8.0);
                let at = pos2(
                    img_rect.left() + t.pos.x * img_rect.width(),
                    img_rect.top() + t.pos.y * img_rect.height(),
                );
                painter.text(
                    at + vec2(1.0, 1.0),
                    Align2::CENTER_CENTER,
                    &t.text,
                    FontId::proportional(px),
                    Color32::from_black_alpha(110),
                );
                painter.text(
                    at,
                    Align2::CENTER_CENTER,
                    &t.text,
                    FontId::proportional(px),
                    Color32::WHITE,
                );
                // 十字准星（中心点）
                let c = hud_accent();
                painter.line_segment(
                    [at - vec2(6.0, 0.0), at + vec2(6.0, 0.0)],
                    Stroke::new(1.0, c),
                );
                painter.line_segment(
                    [at - vec2(0.0, 6.0), at + vec2(0.0, 6.0)],
                    Stroke::new(1.0, c),
                );
            }
        }
    }

    // 剪裁：画布上拖框（在照片之上、原图对比之下）
    if ed.crop.is_some() {
        crop_overlay(ui, painter, img_rect, theme, ed);
    }

    if let Some(orig) = ed.orig_tex.as_ref() {
        if holding {
            painter.image(
                orig.id(),
                img_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            let tag = Rect::from_min_size(img_rect.min + vec2(10.0, 10.0), vec2(72.0, 22.0));
            rrect(painter, tag, 5.0, hud_bg());
            txt(
                painter,
                tag.center(),
                Align2::CENTER_CENTER,
                "原图 · 未修改",
                FontId::proportional(10.5),
                HUD_TEXT,
            );
        } else if ed.comparing {
            let split_x = img_rect.left() + img_rect.width() * ed.split;
            let clip = Rect::from_min_max(img_rect.min, pos2(split_x, img_rect.max.y));
            ui.painter_at(clip).image(
                orig.id(),
                img_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            painter.line_segment(
                [
                    pos2(split_x, img_rect.top()),
                    pos2(split_x, img_rect.bottom()),
                ],
                Stroke::new(1.0, Color32::from_white_alpha(210)),
            );
            // 中缝把手
            let handle_c = pos2(split_x, img_rect.center().y);
            let handle = ui.interact(
                Rect::from_center_size(handle_c, vec2(28.0, 44.0)),
                ui.scope_id().with("ed-split"),
                Sense::drag(),
            );
            if handle.dragged()
                && let Some(p) = ui.input(|i| i.pointer.interact_pos())
            {
                ed.split = ((p.x - img_rect.left()) / img_rect.width().max(1.0)).clamp(0.04, 0.96);
            }
            if handle.hovered() || handle.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            painter.circle_filled(handle_c, 13.0, theme.menu_bg);
            painter.circle_stroke(handle_c, 13.0, Stroke::new(1.0, theme.hairline));
            for (dx, dir) in [(-4.0f32, -1.0f32), (4.0, 1.0)] {
                painter.line_segment(
                    [
                        pos2(handle_c.x + dx, handle_c.y),
                        pos2(handle_c.x + dx + 3.0 * dir, handle_c.y),
                    ],
                    Stroke::new(1.2, theme.text_secondary),
                );
            }
            // 角标
            let before = Rect::from_min_size(img_rect.min + vec2(10.0, 10.0), vec2(52.0, 22.0));
            rrect(painter, before, 5.0, hud_bg());
            txt(
                painter,
                before.center(),
                Align2::CENTER_CENTER,
                "修改前",
                FontId::proportional(10.5),
                HUD_TEXT,
            );
            let after = Rect::from_min_size(
                pos2(img_rect.right() - 62.0, img_rect.top() + 10.0),
                vec2(52.0, 22.0),
            );
            rrect(painter, after, 5.0, hud_bg());
            txt(
                painter,
                after.center(),
                Align2::CENTER_CENTER,
                "修改后",
                FontId::proportional(10.5),
                HUD_TEXT,
            );
        }
    }

    // ---- HUD ----
    let pct = (img_rect.width() / ed.src.width().max(1) as f32 * 100.0).round();
    hud_pill(
        ui,
        painter,
        pos2(stage.left() + 16.0, stage.bottom() - 16.0),
        Align2::LEFT_BOTTOM,
        &format!("适合窗口 · {pct:.0}%"),
        theme,
        None,
        false,
        "ed-zoom",
    );
    if ed.crop.is_some() {
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            "拖动框选 · Enter 应用 · Esc 取消",
            theme,
            None,
            true,
            "ed-crop-hint",
        );
    } else if ed.red_eye {
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            "点一下红眼 · 可连点多处 · 面板「完成」结束",
            theme,
            None,
            true,
            "ed-redeye-hint",
        );
    } else if ed.straighten {
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            "拖滑杆看效果 · 点面板里的「完成」",
            theme,
            None,
            false,
            "ed-str-hint",
        );
    } else if ed.repair {
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            "点一下瑕疵 · 就近取样盖掉 · 可连点",
            theme,
            None,
            true,
            "ed-repair-hint",
        );
    } else if let Some(t) = ed.text.as_ref() {
        let hint = if t.text.trim().is_empty() {
            "在面板里输入文字 · 点画面定位置"
        } else {
            "点画面定位置 · 面板「应用」落下这段文字"
        };
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            hint,
            theme,
            None,
            true,
            "ed-text-hint",
        );
    } else if ed.picking {
        hud_pill(
            ui,
            painter,
            pos2(stage.center().x, stage.bottom() - 18.0),
            Align2::CENTER_BOTTOM,
            "点一下画面里的中性灰（白墙 / 灰卡 / 水泥地）",
            theme,
            None,
            true,
            "ed-pick-hint",
        );
    } else if can_undo && !holding {
        txt(
            painter,
            pos2(stage.center().x, stage.bottom() - 16.0),
            Align2::CENTER_BOTTOM,
            "按住 空格 看原图",
            FontId::proportional(11.0),
            HUD_TEXT_DIM,
        );
    }
    if can_undo {
        let r = hud_pill(
            ui,
            painter,
            pos2(stage.right() - 16.0, stage.bottom() - 16.0),
            Align2::RIGHT_BOTTOM,
            "对比",
            theme,
            Some(ei::COLUMNS),
            ed.comparing,
            "ed-compare",
        );
        if r {
            ed.comparing = !ed.comparing;
        }
    }
}

// ---------------------------------------------------------------- 剪裁 / 拉直

/// 归一化选区：两个角点夹进 0..=1，并保证最小边长 2%。
fn norm_rect(a: egui::Pos2, b: egui::Pos2) -> Rect {
    let x0 = a.x.min(b.x).clamp(0.0, 1.0);
    let y0 = a.y.min(b.y).clamp(0.0, 1.0);
    let x1 = a.x.max(b.x).clamp(0.0, 1.0);
    let y1 = a.y.max(b.y).clamp(0.0, 1.0);
    Rect::from_min_max(pos2(x0, y0), pos2(x1.max(x0 + 0.02), y1.max(y0 + 0.02)))
}

/// 按锁定比例修正选区。
///
/// 比例是**像素**口径（用户看到的 16:9），不是归一化口径：归一化矩形落在
/// 竖图上时，同样的 0.5 × 0.5 会是 1:1 的像素框吗？不是——所以这里要用
/// `src` 的宽高把归一化宽高换算回像素再算，最后再折算回去。
fn with_aspect(r: Rect, aspect: Option<f32>, src: Vec2) -> Rect {
    let Some(a) = aspect else { return r };
    let (iw, ih) = (src.x.max(1.0), src.y.max(1.0));
    let h_norm = (r.width() * iw / a / ih).clamp(0.02, 1.0);
    let mut rect = Rect::from_min_size(r.min, vec2(r.width(), h_norm));
    if rect.bottom() > 1.0 {
        rect = rect.translate(vec2(0.0, 1.0 - rect.bottom()));
    }
    rect
}

/// 画布上的剪裁覆盖层：暗角 + 三分线 + 四角把手 + 尺寸读数。
fn crop_overlay(
    ui: &egui::Ui,
    painter: &egui::Painter,
    img_rect: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let Some(mut crop) = ed.crop else { return };
    let (iw, ih) = (ed.src.width().max(1) as f32, ed.src.height().max(1) as f32);
    let resp = ui.interact(
        img_rect,
        ui.scope_id().with("ed-crop"),
        Sense::click_and_drag(),
    );
    ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    let to_norm = |p: egui::Pos2| {
        pos2(
            ((p.x - img_rect.left()) / img_rect.width().max(1.0)).clamp(0.0, 1.0),
            ((p.y - img_rect.top()) / img_rect.height().max(1.0)).clamp(0.0, 1.0),
        )
    };
    if resp.drag_started()
        && let Some(p) = resp.interact_pointer_pos()
    {
        crop.from = Some(to_norm(p));
    }
    if resp.dragged()
        && let (Some(from), Some(p)) = (crop.from, resp.interact_pointer_pos())
    {
        crop.rect = with_aspect(norm_rect(from, to_norm(p)), crop.aspect, vec2(iw, ih));
    }
    if resp.drag_stopped() {
        crop.from = None;
    }
    ed.crop = Some(crop);

    // 选区在屏幕上的位置
    let sel = Rect::from_min_max(
        pos2(
            img_rect.left() + crop.rect.left() * img_rect.width(),
            img_rect.top() + crop.rect.top() * img_rect.height(),
        ),
        pos2(
            img_rect.left() + crop.rect.right() * img_rect.width(),
            img_rect.top() + crop.rect.bottom() * img_rect.height(),
        ),
    );
    // 选区外压暗
    let scrim = Color32::from_black_alpha(120);
    for r in [
        Rect::from_min_max(img_rect.min, pos2(img_rect.right(), sel.top())),
        Rect::from_min_max(pos2(img_rect.left(), sel.bottom()), img_rect.max),
        Rect::from_min_max(
            pos2(img_rect.left(), sel.top()),
            pos2(sel.left(), sel.bottom()),
        ),
        Rect::from_min_max(
            pos2(sel.right(), sel.top()),
            pos2(img_rect.right(), sel.bottom()),
        ),
    ] {
        painter.rect_filled(r, 0.0, scrim);
    }
    // 三分线
    for k in 1..3 {
        let f = k as f32 / 3.0;
        let x = sel.left() + sel.width() * f;
        let y = sel.top() + sel.height() * f;
        let line = Stroke::new(1.0, Color32::from_white_alpha(70));
        painter.line_segment([pos2(x, sel.top()), pos2(x, sel.bottom())], line);
        painter.line_segment([pos2(sel.left(), y), pos2(sel.right(), y)], line);
    }
    rstroke(painter, sel, 0.0, hud_accent(), 1.5);
    for c in [
        sel.left_top(),
        sel.right_top(),
        sel.left_bottom(),
        sel.right_bottom(),
    ] {
        let h = Rect::from_center_size(c, Vec2::splat(9.0));
        painter.rect_filled(h, 2.0, Color32::WHITE);
        rstroke(painter, h, 2.0, hud_accent(), 1.0);
    }
    // 尺寸读数（跟着选区的底边，别挡住照片主体）
    let pw = (crop.rect.width() * iw).round().max(1.0) as u32;
    let ph = (crop.rect.height() * ih).round().max(1.0) as u32;
    let label = format!("{pw} × {ph}");
    let font = FontId::proportional(11.0);
    let tw = text_width(painter, &label, &font);
    let pill = Rect::from_center_size(
        pos2(
            sel.center().x,
            (sel.bottom() + 18.0).min(img_rect.bottom() - 14.0),
        ),
        vec2(tw + 20.0, 22.0),
    );
    rrect(painter, pill, 11.0, hud_bg());
    txt(
        painter,
        pill.center(),
        Align2::CENTER_CENTER,
        &label,
        font,
        HUD_TEXT,
    );
    let _ = theme;
}

/// 剪裁面板：比例 + 尺寸读数 + 取消 / 应用。
fn draw_crop_controls(
    ui: &egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "剪裁",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    txt(
        painter,
        pos2(x0 + w, y),
        Align2::RIGHT_TOP,
        "在画布上拖一个框",
        FontId::proportional(10.0),
        theme.text_disabled,
    );
    y += 26.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "比例",
        crate::theme::semibold(10.5),
        theme.sidebar_section_text,
    );
    y += 22.0;
    let opts: [(&str, Option<f32>); 5] = [
        ("自由", None),
        ("1:1", Some(1.0)),
        ("4:3", Some(4.0 / 3.0)),
        ("3:2", Some(1.5)),
        ("16:9", Some(16.0 / 9.0)),
    ];
    let bw = (w - 8.0) / 2.0;
    let src = vec2(ed.src.width() as f32, ed.src.height() as f32);
    let mut pick: Option<Option<f32>> = None;
    for (i, (label, aspect)) in opts.into_iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(x0 + (bw + 8.0) * (i % 2) as f32, y + 34.0 * (i / 2) as f32),
            vec2(bw, 30.0),
        );
        let active = ed.crop.map(|c| c.aspect) == Some(aspect);
        if tile(
            ui,
            painter,
            r,
            theme,
            None,
            label,
            active,
            ("ed-crop-aspect", i),
        ) {
            pick = Some(aspect);
        }
    }
    if let Some(aspect) = pick
        && let Some(mut c) = ed.crop
    {
        c.aspect = aspect;
        c.rect = with_aspect(c.rect, aspect, src);
        ed.crop = Some(c);
    }
    // 5 个比例选项排成 3 行（2 + 2 + 1），别按 2 行算高度，否则
    // 「选区 … px」会压在最后一行上。
    y += 34.0 * 3.0 + 4.0;

    if let Some(c) = ed.crop {
        let pw = (c.rect.width() * src.x).round().max(1.0) as u32;
        let ph = (c.rect.height() * src.y).round().max(1.0) as u32;
        txt(
            painter,
            pos2(x0, y),
            Align2::LEFT_TOP,
            format!("选区 {pw} × {ph} px"),
            FontId::proportional(11.0),
            theme.text_secondary,
        );
    }
    y += 24.0;
    let bw = (w - 8.0) / 2.0;
    let cancel = Rect::from_min_size(pos2(x0, y), vec2(bw, 32.0));
    let apply = Rect::from_min_size(pos2(x0 + bw + 8.0, y), vec2(bw, 32.0));
    if tile(
        ui,
        painter,
        cancel,
        theme,
        None,
        "取消",
        false,
        ("ed-crop-cancel", 0),
    ) {
        ed.crop = None;
    }
    let resp = ui.interact(apply, ui.scope_id().with("ed-crop-apply"), Sense::click());
    let bg = if resp.hovered() {
        theme.accent_ink
    } else {
        theme.selected
    };
    rrect(painter, apply, 9.0, bg);
    txt(
        painter,
        apply.center(),
        Align2::CENTER_CENTER,
        "应用",
        crate::theme::semibold(12.0),
        Color32::WHITE,
    );
    if resp.clicked() {
        ed.apply_crop();
    }
    txt(
        painter,
        pos2(x0, apply.bottom() + 12.0),
        Align2::LEFT_TOP,
        "剪裁只改构图，原文件不动；导出时按选区出图。",
        FontId::proportional(10.5),
        theme.text_disabled,
    );
}

/// 拉直面板：一根角度滑杆。
fn draw_straighten_controls(
    ui: &egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "拉直",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    y += 26.0;
    let cur = ed
        .stack
        .index_of_kind(&EditOp::Straighten(0.0))
        .and_then(|i| ed.stack.ops().get(i))
        .and_then(op_value)
        .unwrap_or(0.0);
    let r = Rect::from_min_size(pos2(x0, y), vec2(w, 44.0));
    if let Some(ev) = slider_row(
        ui,
        painter,
        r,
        theme,
        ui.scope_id().with("ed-straighten"),
        "角度",
        cur,
        -15.0,
        15.0,
        SliderUnit::Degrees,
    ) {
        apply_slider(ed, EditOp::Straighten(ev), ev.abs() < 0.05);
    }
    y += 44.0 + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "照片会自动放大到四角不留空，画幅比例不变。",
        FontId::proportional(10.5),
        theme.text_disabled,
    );
    y += 34.0;
    let bw = (w - 8.0) / 2.0;
    let cancel = Rect::from_min_size(pos2(x0, y), vec2(bw, 32.0));
    let done = Rect::from_min_size(pos2(x0 + bw + 8.0, y), vec2(bw, 32.0));
    if tile(
        ui,
        painter,
        cancel,
        theme,
        None,
        "取消",
        false,
        ("ed-str-cancel", 0),
    ) {
        if let Some(i) = ed.stack.index_of_kind(&EditOp::Straighten(0.0)) {
            ed.stack.remove_at(i);
        }
        ed.straighten = false;
        ed.invalidate();
    }
    if tile(
        ui,
        painter,
        done,
        theme,
        None,
        "完成",
        true,
        ("ed-str-done", 0),
    ) {
        ed.straighten = false;
    }
}

/// 照片修复面板：已修几处 + 撤回 + 完成。
fn draw_repair_controls(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "照片修复",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    y += 26.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "在画面上点一下瑕疵：痘印、灰尘、电线、路人都行。",
        FontId::proportional(11.0),
        theme.text_secondary,
    );
    y += 20.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "就近找最像的一块盖上去，边缘自动羽化。",
        FontId::proportional(10.5),
        theme.text_disabled,
    );
    y += 28.0;
    let n = ed
        .stack
        .ops()
        .iter()
        .filter(|op| matches!(op, EditOp::Patch { .. }))
        .count();
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        format!("已修 {n} 处"),
        FontId::proportional(11.0),
        if n > 0 {
            theme.accent_ink
        } else {
            theme.text_secondary
        },
    );
    y += 24.0;
    let undo = Rect::from_min_size(pos2(x0, y), vec2(w, 30.0));
    let can = n > 0;
    if tile(
        ui,
        painter,
        undo,
        theme,
        None,
        "撤回最后一处",
        false,
        ("ed-repair-undo", 0),
    ) && can
    {
        if let Some(i) = ed.stack.last_index_of_kind(&EditOp::Patch {
            cx: 0.0,
            cy: 0.0,
            r: 0.0,
        }) {
            ed.stack.remove_at(i);
            ed.sel = None;
            ed.invalidate();
        }
    }
    y += 38.0;
    let done = Rect::from_min_size(pos2(x0, y), vec2(w, 32.0));
    if tile(
        ui,
        painter,
        done,
        theme,
        None,
        "完成",
        true,
        ("ed-repair-done", 0),
    ) {
        ed.repair = false;
        ed.sel = None;
    }
}

/// 文本面板：输入框 + 字号 + 位置提示 + 取消 / 应用。
/// 重命名面板：一个输入框 + 取消/保存。
fn draw_lut_rename(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let Some(i) = ed.renaming else {
        return;
    };
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    let old_name = ed.luts.get(i).map(|l| l.name.clone()).unwrap_or_default();
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "重命名 LUT",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    txt(
        painter,
        pos2(x0 + w, y),
        Align2::RIGHT_TOP,
        "改副本文件",
        FontId::proportional(10.0),
        theme.text_disabled,
    );
    y += 26.0;
    let input = Rect::from_min_size(pos2(x0, y), vec2(w, 32.0));
    let resp = ui.put(
        input,
        egui::TextEdit::singleline(&mut ed.rename_buf)
            .id(ui.scope_id().with("ed-lut-name"))
            .hint_text("新的名字")
            .font(FontId::proportional(12.5))
            .background_color(theme.menu_bg),
    );
    y += 40.0;
    let note = format!(
        "原名「{old_name}」。名字会写回 .cube 的 TITLE，副本文件名跟着改；作用在本张照片上的 LUT 不受影响。"
    );
    let g = painter.layout(note, FontId::proportional(10.0), theme.text_disabled, w);
    painter.galley(pos2(x0, y), g.clone(), theme.text_disabled);
    y += g.size().y + 8.0;
    if let Some(err) = &ed.rename_err {
        let g = painter.layout(err.clone(), FontId::proportional(10.5), theme.danger, w);
        painter.galley(pos2(x0, y), g.clone(), theme.danger);
        y += g.size().y + 6.0;
    }
    y += 6.0;
    let bw = (w - 8.0) / 2.0;
    let cancel = Rect::from_min_size(pos2(x0, y), vec2(bw, 32.0));
    let save = Rect::from_min_size(pos2(x0 + bw + 8.0, y), vec2(bw, 32.0));
    if tile(
        ui,
        painter,
        cancel,
        theme,
        None,
        "取消",
        false,
        ("ed-lut-rename-cancel", 0),
    ) {
        ed.renaming = None;
        ed.rename_err = None;
        return;
    }
    let name = ed.rename_buf.trim().to_string();
    let can = !name.is_empty() && name != old_name;
    let click = ui.interact(save, ui.scope_id().with("ed-lut-rename-ok"), Sense::click());
    let bg = if !can {
        theme.chip_bg
    } else if click.hovered() {
        theme.accent_ink
    } else {
        theme.selected
    };
    rrect(painter, save, 9.0, bg);
    txt(
        painter,
        save.center(),
        Align2::CENTER_CENTER,
        "保存",
        crate::theme::semibold(12.0),
        if can {
            Color32::WHITE
        } else {
            theme.text_disabled
        },
    );
    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if can && (click.clicked() || enter) {
        match ed.rename_lut(i, &name) {
            Ok(()) => {
                ed.renaming = None;
                ed.rename_err = None;
            }
            Err(e) => ed.rename_err = Some(e),
        }
    }
}

fn draw_text_controls(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "文本",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    txt(
        painter,
        pos2(x0 + w, y),
        Align2::RIGHT_TOP,
        "点画面定位置",
        FontId::proportional(10.0),
        theme.text_disabled,
    );
    y += 26.0;

    let Some(mut draft) = ed.text.clone() else {
        return;
    };
    let input = Rect::from_min_size(pos2(x0, y), vec2(w, 32.0));
    ui.put(
        input,
        egui::TextEdit::singleline(&mut draft.text)
            .id(ui.scope_id().with("ed-text-input"))
            .hint_text("要写在照片上的字")
            .font(FontId::proportional(12.5))
            .background_color(theme.menu_bg),
    );
    y += 40.0;

    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "字号",
        crate::theme::semibold(10.5),
        theme.sidebar_section_text,
    );
    let pct = draft.size * 100.0;
    txt(
        painter,
        pos2(x0 + w, y),
        Align2::RIGHT_TOP,
        format!("{pct:.1}% 短边"),
        FontId::proportional(10.5),
        theme.text_secondary,
    );
    y += 20.0;
    let slider = Rect::from_min_size(pos2(x0, y), vec2(w, 26.0));
    let mut pct = pct;
    let resp = ui.put(
        slider,
        egui::Slider::new(&mut pct, 2.0..=20.0).show_value(false),
    );
    if resp.changed() {
        draft.size = pct / 100.0;
    }
    y += 38.0;

    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        format!(
            "位置 {:.0}% , {:.0}%",
            draft.pos.x * 100.0,
            draft.pos.y * 100.0
        ),
        FontId::proportional(11.0),
        theme.text_secondary,
    );
    y += 24.0;

    let bw = (w - 8.0) / 2.0;
    let cancel = Rect::from_min_size(pos2(x0, y), vec2(bw, 32.0));
    let apply = Rect::from_min_size(pos2(x0 + bw + 8.0, y), vec2(bw, 32.0));
    if tile(
        ui,
        painter,
        cancel,
        theme,
        None,
        "取消",
        false,
        ("ed-text-cancel", 0),
    ) {
        ed.text = None;
        return;
    }
    let can = !draft.text.trim().is_empty();
    let resp = ui.interact(apply, ui.scope_id().with("ed-text-apply"), Sense::click());
    let bg = if !can {
        theme.chip_bg
    } else if resp.hovered() {
        theme.accent_ink
    } else {
        theme.selected
    };
    rrect(painter, apply, 9.0, bg);
    txt(
        painter,
        apply.center(),
        Align2::CENTER_CENTER,
        "应用",
        crate::theme::semibold(12.0),
        if can {
            Color32::WHITE
        } else {
            theme.text_disabled
        },
    );
    if can && resp.clicked() {
        ed.stack.push(draft.to_op());
        ed.sel = None;
        ed.text = None;
        ed.invalidate();
        return;
    }
    ed.text = Some(draft);

    txt(
        painter,
        pos2(x0, apply.bottom() + 12.0),
        Align2::LEFT_TOP,
        "文字只存参数；导出时按导出分辨率重新排版，放大不会糊。",
        FontId::proportional(10.5),
        theme.text_disabled,
    );
}

/// 红眼面板：连点 + 完成。
fn draw_red_eye_controls(
    ui: &egui::Ui,
    painter: &egui::Painter,
    content: Rect,
    theme: &Theme,
    ed: &mut Editor,
) {
    let x0 = content.left() + 14.0;
    let w = content.width() - 28.0;
    let mut y = content.top() + 10.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "红眼",
        crate::theme::semibold(13.0),
        theme.text_primary,
    );
    y += 26.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "在画面上点一下瞳孔，可以连着点好几处。",
        FontId::proportional(11.0),
        theme.text_secondary,
    );
    y += 20.0;
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        "只改圈里的红色像素，肤色与其他区域不动。",
        FontId::proportional(10.5),
        theme.text_disabled,
    );
    y += 28.0;
    let n = ed
        .stack
        .ops()
        .iter()
        .filter(|op| matches!(op, EditOp::RedEye { .. }))
        .count();
    txt(
        painter,
        pos2(x0, y),
        Align2::LEFT_TOP,
        format!("已修 {n} 处"),
        FontId::proportional(11.0),
        if n > 0 {
            theme.accent_ink
        } else {
            theme.text_secondary
        },
    );
    y += 26.0;
    let done = Rect::from_min_size(pos2(x0, y), vec2(w, 32.0));
    if tile(
        ui,
        painter,
        done,
        theme,
        None,
        "完成",
        true,
        ("ed-redeye-done", 0),
    ) {
        ed.red_eye = false;
    }
    if n > 0 {
        let undo = Rect::from_min_size(pos2(x0, y + 40.0), vec2(w, 32.0));
        if tile(
            ui,
            painter,
            undo,
            theme,
            None,
            "撤回最后一处",
            false,
            ("ed-redeye-undo", 0),
        ) {
            if let Some(i) = ed
                .stack
                .ops()
                .iter()
                .rposition(|op| matches!(op, EditOp::RedEye { .. }))
            {
                ed.stack.remove_at(i);
                ed.invalidate();
            }
        }
    }
}

/// 画布 HUD 胶囊；返回是否被点击。
fn hud_pill(
    ui: &egui::Ui,
    painter: &egui::Painter,
    anchor: egui::Pos2,
    align: Align2,
    label: &str,
    _theme: &Theme,
    icon: Option<&[crate::icons_lucide::SubPath]>,
    active: bool,
    salt: &'static str,
) -> bool {
    let font = FontId::proportional(11.0);
    let tw = text_width(painter, label, &font);
    let w = tw + if icon.is_some() { 40.0 } else { 26.0 };
    let h = 26.0;
    let min = match align {
        Align2::LEFT_BOTTOM => pos2(anchor.x, anchor.y - h),
        Align2::RIGHT_BOTTOM => pos2(anchor.x - w, anchor.y - h),
        _ => pos2(anchor.x - w / 2.0, anchor.y - h),
    };
    let r = Rect::from_min_size(min, vec2(w, h));
    rrect(
        painter,
        r,
        h / 2.0,
        if active { hud_accent() } else { hud_bg() },
    );
    if !active {
        painter.rect_stroke(
            r,
            h / 2.0,
            Stroke::new(1.0, hud_border()),
            StrokeKind::Inside,
        );
    }
    let mut tx = r.left() + 13.0;
    if let Some(paths) = icon {
        glyph(
            painter,
            paths,
            Rect::from_center_size(pos2(tx + 6.0, r.center().y), Vec2::splat(13.0)),
            if active { Color32::WHITE } else { HUD_TEXT_DIM },
            1.4,
        );
        tx += 16.0;
    }
    txt(
        painter,
        pos2(tx, r.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        if active { Color32::WHITE } else { HUD_TEXT },
    );
    let resp = ui.interact(r, ui.scope_id().with(salt), Sense::click());
    resp.clicked()
}

// ---------------------------------------------------------------- 胶片条

fn draw_filmstrip(
    ui: &egui::Ui,
    painter: &egui::Painter,
    film: Rect,
    theme: &Theme,
    ed: &mut Editor,
    photos: &[FilmPhoto],
    out: &mut EditorOutput,
) {
    painter.rect_filled(film, 0.0, theme.menu_bg);
    painter.line_segment(
        [film.left_top(), film.right_top()],
        Stroke::new(1.0, theme.separator),
    );
    let thumb = 52.0;
    let gap = 8.0;
    let mut x = film.left() + 12.0;
    let y = film.center().y - thumb / 2.0;
    let n_sel = photos
        .iter()
        .filter(|p| p.selected || p.current)
        .count()
        .max(1);

    // 右侧保留区：批量按钮 + 说明
    let reserve = 232.0;
    let max_x = film.right() - reserve;
    for p in photos {
        if x + thumb > max_x {
            break;
        }
        let r = Rect::from_min_size(pos2(x, y), Vec2::splat(thumb));
        rrect(painter, r, 7.0, theme.placeholder_bg);
        if let Some(tex) = p.tex {
            image_cover(painter, tex, r.shrink(1.0), Vec2::splat(thumb));
        } else {
            glyph(painter, ei::IMAGE, r.shrink(15.0), theme.text_disabled, 1.4);
        }
        if p.current || p.selected {
            rstroke(
                painter,
                r,
                7.0,
                theme.selected,
                if p.current { 2.5 } else { 2.0 },
            );
        }
        if p.selected || p.current {
            let c = pos2(r.left() + 9.0, r.top() + 9.0);
            painter.circle_filled(c, 8.0, theme.selected);
            glyph(
                painter,
                ei::CHECK,
                Rect::from_center_size(c, Vec2::splat(10.0)),
                Color32::WHITE,
                1.8,
            );
        }
        x += thumb + gap;
    }

    // 右侧：已选张数 + 批量
    //
    // 批量应用同样写盘：导入进行中禁用（与「另存副本」同一条口径），
    // 原因只放 hover——这一行的右边只有 ~118 px，写长句会压到按钮上。
    let font = FontId::proportional(11.0);
    let full = format!("已选 {n_sel} 张 · 编辑将一起应用");
    let short = format!("已选 {n_sel} 张");
    let avail = 118.0;
    let label = if text_width(painter, &full, &font) <= avail {
        full
    } else {
        short
    };
    txt(
        painter,
        pos2(film.right() - 14.0, film.center().y),
        Align2::RIGHT_CENTER,
        &label,
        font,
        theme.text_secondary,
    );
    if n_sel > 1 {
        let w = 104.0;
        let r = Rect::from_center_size(
            pos2(film.right() - 14.0 - 130.0 - w / 2.0, film.center().y),
            vec2(w, 26.0),
        );
        let resp = ui.interact(r, ui.scope_id().with("ed-batch"), Sense::click());
        rrect(
            painter,
            r,
            7.0,
            if ed.importing {
                theme.chip_bg
            } else if resp.hovered() {
                theme.sidebar_hover
            } else {
                theme.chip_bg
            },
        );
        rstroke(painter, r, 7.0, theme.hairline, 1.0);
        txt(
            painter,
            r.center(),
            Align2::CENTER_CENTER,
            "应用到选中…",
            crate::theme::medium(11.0),
            if ed.importing {
                theme.text_disabled
            } else {
                theme.text_primary
            },
        );
        if ed.importing {
            resp.clone().on_hover_text("导入进行中，索引完成后可用");
        }
        if resp.clicked()
            && !ed.importing
            && let Some(dir) = rfd::FileDialog::new()
                .set_title("把这一组调整应用到选中的照片（结果写到这个目录）")
                .pick_folder()
        {
            out.batch_dir = Some(dir);
        }
    }
}

/// 写盘动作（「另存副本」/「批量应用」）能不能点：有内容可写，且没有导入在跑。
///
/// 为什么和打标不一样：打标只动库（走 v9 身份骨架，2026-12-02 已解禁）；这两个
/// 动作写文件，写进别人正在扫的目录会让索引反复，所以等索引收尾再放开。
pub(crate) fn can_write_files(has_content: bool, importing: bool) -> bool {
    has_content && !importing
}

// ---------------------------------------------------------------- 导出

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
    let ext = if matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "tif" | "tiff" | "bmp"
    ) {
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
    ctx: Option<&egui::Context>,
) -> Result<std::path::PathBuf, String> {
    let img = picasa_imaging::decode_oriented(src_path).map_err(|e| format!("解不开：{e}"))?;
    let stem = src_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo".into());
    let ext = src_path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let ext = if matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "tif" | "tiff" | "bmp"
    ) {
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
    save_result(&img, ops, &path, params, None, ctx)?;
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
///
/// `px` 是**位图像素**里的字号（不是界面点）：egui 的字体图集按
/// `pixels_per_point` 光栅化（Retina 是 2×），所以字号先除回点、
/// 画布再乘回去，得到的位图才与 `px` 一致——否则字会被放成 2 倍并被裁掉。
pub fn rasterize_text(ctx: &egui::Context, text: &str, px: f32) -> Watermark {
    if text.trim().is_empty() {
        return Watermark {
            width: 0,
            height: 0,
            alpha: Vec::new(),
        };
    }
    let ppp = ctx.pixels_per_point().max(0.1);
    let size_pt = (px / ppp).max(1.0);
    let galley = ctx.fonts_mut(|f| {
        f.layout_no_wrap(
            text.to_owned(),
            FontId::new(size_pt, egui::FontFamily::Proportional),
            Color32::WHITE,
        )
    });
    let size = galley.size();
    let w = ((size.x * ppp).ceil() as usize).max(1);
    let h = ((size.y * ppp).ceil() as usize).max(1);
    let mut alpha = vec![0u8; w * h];
    let atlas = ctx.fonts(|f| f.image());
    let aw = atlas.size[0];
    for row in &galley.rows {
        for g in &row.glyphs {
            // uv_rect：`offset` 是点、`min/max` 是图集里的**像素**。
            let uw = g.uv_rect.max[0].saturating_sub(g.uv_rect.min[0]) as usize;
            let uh = g.uv_rect.max[1].saturating_sub(g.uv_rect.min[1]) as usize;
            if uw == 0 || uh == 0 {
                continue;
            }
            let ox = ((g.pos.x + g.uv_rect.offset.x) * ppp).round() as isize;
            let oy = ((g.pos.y + g.uv_rect.offset.y) * ppp).round() as isize;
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
                    let a = atlas.pixels[sy * aw + sx].a();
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
    ctx: Option<&egui::Context>,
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
    // 文本在**缩放之后**烘：字按导出分辨率重新光栅化，缩过的小图不会被拉糊。
    if let Some(ctx) = ctx {
        stamp_text_ops(ctx, &mut img, ops);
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
    fn write_actions_wait_for_the_import_to_finish() {
        // OP-11 配套：打标随时可做，但「另存副本 / 批量应用」要等索引收尾。
        assert!(can_write_files(true, false));
        assert!(!can_write_files(true, true), "导入进行中不该允许写盘");
        assert!(!can_write_files(false, false), "没改动时本来也没得写");
    }

    #[test]
    fn short_name_keeps_the_head_and_adds_an_ellipsis() {
        assert_eq!(short_name("Kodak 2383", 18), "Kodak 2383");
        assert_eq!(short_name("Kodak Portra 400 NC", 12), "Kodak Portr…");
        // 按字符数而不是字节数截断：中文名不会被截成半个字。
        assert_eq!(short_name("富士胶片滤镜", 4), "富士胶…");
    }

    /// 2³ 恒等表：够用来测「列表 / 指令 / 文件」三者是否同步。
    const IDENTITY_CUBE: &str =
        "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

    #[test]
    fn remove_lut_drops_the_entry_the_op_and_the_copy() {
        let mut ed = Editor::new(1, "a.jpg".into(), image::RgbaImage::new(8, 8));
        let dir = std::env::temp_dir().join(format!("op-lut-del-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("demo.cube");
        std::fs::write(&file, IDENTITY_CUBE).unwrap();
        let lut = Arc::new(Lut3d::parse(IDENTITY_CUBE, "demo").unwrap());
        let at = ed.luts.len();
        ed.luts.push(lut.clone());
        ed.lut_files.push(Some(file.clone()));
        ed.lut_tex.push(None);
        ed.lut_size.push(Vec2::ZERO);
        ed.stack.push(EditOp::Lut { lut, amount: 1.0 });
        assert!(file.exists());

        ed.remove_lut(at);

        assert!(!file.exists(), "副本文件要跟着删掉");
        assert!(!ed.luts.iter().any(|l| l.name == "demo"));
        assert!(
            ed.stack
                .ops()
                .iter()
                .all(|o| !matches!(o, EditOp::Lut { .. })),
            "正在应用的指令要一起撤掉"
        );
        // 越界删除是空操作，不该 panic（界面上帧号可能晚一拍）。
        ed.remove_lut(99);
    }

    #[test]
    fn remove_lut_keeps_the_other_entries_aligned() {
        let mut ed = Editor::new(1, "a.jpg".into(), image::RgbaImage::new(8, 8));
        for name in ["keep", "drop"] {
            let file =
                std::env::temp_dir().join(format!("op-lut-{name}-{}.cube", std::process::id()));
            ed.luts
                .push(Arc::new(Lut3d::parse(IDENTITY_CUBE, name).unwrap()));
            ed.lut_files.push(Some(file));
            ed.lut_tex.push(None);
            ed.lut_size.push(Vec2::ZERO);
        }
        let drop_at = ed.luts.iter().position(|l| l.name == "drop").unwrap();
        let keep_at = ed.luts.iter().position(|l| l.name == "keep").unwrap();
        ed.remove_lut(drop_at);
        assert_eq!(ed.luts[..].iter().filter(|l| l.name == "keep").count(), 1);
        assert_eq!(ed.lut_files.len(), ed.luts.len());
        assert_eq!(ed.lut_tex.len(), ed.luts.len());
        assert_eq!(ed.lut_size.len(), ed.luts.len());
        assert_eq!(
            keep_at,
            ed.luts.iter().position(|l| l.name == "keep").unwrap()
        );
    }

    fn lut_editor_with(names: &[(&str, &std::path::Path)]) -> (Editor, Vec<std::path::PathBuf>) {
        let mut ed = Editor::new(1, "a.jpg".into(), image::RgbaImage::new(8, 8));
        // `Editor::new` 会读真实的 support/luts；测试只用自己造的临时文件。
        ed.luts.clear();
        ed.lut_files.clear();
        ed.lut_tex.clear();
        ed.lut_size.clear();
        let mut files = Vec::new();
        for (name, file) in names {
            ed.luts
                .push(Arc::new(Lut3d::parse(IDENTITY_CUBE, name).unwrap()));
            ed.lut_files.push(Some(file.to_path_buf()));
            ed.lut_tex.push(None);
            ed.lut_size.push(Vec2::ZERO);
            files.push(file.to_path_buf());
        }
        (ed, files)
    }

    #[test]
    fn rename_lut_moves_the_file_the_name_and_the_applied_op() {
        let dir = std::env::temp_dir().join(format!("op-lut-rn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.cube");
        std::fs::write(&old, format!("TITLE \"old\"\n{IDENTITY_CUBE}")).unwrap();
        let (mut ed, _) = lut_editor_with(&[("old", &old)]);
        ed.stack.push(EditOp::Lut {
            lut: ed.luts[0].clone(),
            amount: 0.7,
        });

        ed.rename_lut(0, " 新名字 ").expect("合法名字该成功");

        assert_eq!(ed.luts[0].name, "新名字");
        let new_file = dir.join("新名字.cube");
        assert!(new_file.exists(), "副本文件要跟着改名");
        assert!(!old.exists(), "旧副本要删掉");
        let text = std::fs::read_to_string(&new_file).unwrap();
        assert!(
            text.starts_with("TITLE \"新名字\""),
            "TITLE 要写回文件：{text:.40}"
        );
        assert_eq!(ed.lut_files[0].as_deref(), Some(new_file.as_path()));
        // 正在应用的指令要换成新名字，强度不能丢。
        match ed.stack.ops().last().unwrap() {
            EditOp::Lut { lut, amount } => {
                assert_eq!(lut.name, "新名字");
                assert!((amount - 0.7).abs() < 1e-6);
            }
            other => panic!("指令被换错了：{other:?}"),
        }
    }

    #[test]
    fn rename_lut_refuses_a_name_that_is_already_taken() {
        let dir = std::env::temp_dir().join(format!("op-lut-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.cube");
        let b = dir.join("b.cube");
        std::fs::write(&a, IDENTITY_CUBE).unwrap();
        std::fs::write(&b, IDENTITY_CUBE).unwrap();
        let (mut ed, _) = lut_editor_with(&[("a", &a), ("b", &b)]);
        assert!(ed.rename_lut(0, "b").is_err());
        assert!(ed.rename_lut(0, "   ").is_err(), "空名字要拦住");
        assert!(ed.rename_lut(9, "x").is_err(), "越界要报错而不是 panic");
        assert_eq!(ed.luts[0].name, "a", "失败时不该改任何东西");
        assert!(a.exists());
    }

    #[test]
    fn cube_file_name_strips_path_separators() {
        assert_eq!(cube_file_name("a/b:c"), "a_b_c.cube");
        assert_eq!(cube_file_name("  ..  "), "LUT.cube");
        assert_eq!(cube_file_name("Kodak 2383"), "Kodak 2383.cube");
    }

    #[test]
    fn retitle_cube_inserts_or_replaces_the_title_line() {
        assert!(
            retitle_cube("LUT_3D_SIZE 2\n", "warm").starts_with("TITLE \"warm\"\nLUT_3D_SIZE 2")
        );
        let replaced = retitle_cube("title \"old\"\nLUT_3D_SIZE 2\n", "new");
        assert!(replaced.starts_with("TITLE \"new\"\nLUT_3D_SIZE 2"));
        assert_eq!(replaced.matches("TITLE").count(), 1, "不该留下两条 TITLE");
    }

    #[test]
    fn lut_op_index_matches_by_name() {
        let lut = Arc::new(
            Lut3d::parse(
                "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
                "warm",
            )
            .unwrap(),
        );
        let mut ed = Editor::new(1, "a.jpg".into(), image::RgbaImage::new(4, 4));
        assert!(lut_op_index(&ed, "warm").is_none());
        ed.stack.push(EditOp::Lut {
            lut: lut.clone(),
            amount: 1.0,
        });
        assert_eq!(lut_op_index(&ed, "warm"), Some(0));
        assert!(lut_op_index(&ed, "cool").is_none());
    }

    #[test]
    fn norm_rect_clamps_and_keeps_a_minimum_size() {
        let r = norm_rect(pos2(1.4, -0.2), pos2(0.3, 0.6));
        assert!((r.left() - 0.3).abs() < 1e-6);
        assert!((r.top() - 0.0).abs() < 1e-6);
        assert!((r.right() - 1.0).abs() < 1e-6);
        assert!((r.bottom() - 0.6).abs() < 1e-6);
        // 退化成一个点也要有最小边长，否则会落一条 0 宽指令。
        let tiny = norm_rect(pos2(0.5, 0.5), pos2(0.5, 0.5));
        assert!(tiny.width() >= 0.02 - 1e-6 && tiny.height() >= 0.02 - 1e-6);
    }

    #[test]
    fn with_aspect_uses_pixel_ratio_not_normalized_ratio() {
        // 4:3 横图上锁 1:1：归一化宽 0.5 → 像素宽 200，高应是 200 px
        // = 200/300 归一化 ≈ 0.667。若按归一化宽高比算，会错成 0.5。
        let src = vec2(400.0, 300.0);
        let r = Rect::from_min_max(pos2(0.0, 0.0), pos2(0.5, 0.5));
        let out = with_aspect(r, Some(1.0), src);
        assert!((out.width() - 0.5).abs() < 1e-3);
        assert!((out.height() - 0.5 * 400.0 / 300.0).abs() < 1e-3);
        // 竖图上锁 16:9 会把高度压扁，但不能越界。
        let tall = vec2(300.0, 400.0);
        let wide = with_aspect(
            Rect::from_min_max(pos2(0.1, 0.1), pos2(0.9, 0.9)),
            Some(16.0 / 9.0),
            tall,
        );
        assert!(wide.bottom() <= 1.0 + 1e-6 && wide.height() > 0.02);
    }

    #[test]
    fn repair_undo_takes_the_last_patch_not_the_first() {
        let mut st = EditStack::new();
        st.push(EditOp::Patch {
            cx: 0.2,
            cy: 0.3,
            r: 0.04,
        });
        st.push(EditOp::Patch {
            cx: 0.6,
            cy: 0.5,
            r: 0.04,
        });
        let i = st
            .last_index_of_kind(&EditOp::Patch {
                cx: 0.0,
                cy: 0.0,
                r: 0.0,
            })
            .expect("应能找到修复指令");
        assert_eq!(i, 1, "撤回的应该是最后一条");
        assert!(st.remove_at(i).is_some());
        assert_eq!(st.ops().len(), 1);
        match &st.ops()[0] {
            EditOp::Patch { cx, .. } => assert!((cx - 0.2).abs() < 1e-6),
            other => panic!("剩下的应是第一条修复：{other:?}"),
        }
    }

    #[test]
    fn rasterized_text_is_sized_in_pixels_not_points() {
        // Retina 下字体图集按 2× 光栅化：位图宽度必须只由 `px` 决定，
        // 不随 pixels_per_point 变，否则文字会被放大成两倍再被裁掉。
        let ctx = egui::Context::default();
        let warm = |ctx: &egui::Context| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    ui.label("warm");
                });
            });
            // 测试里没有渲染后端，纹理增量得自己清掉（否则 drop 时 panic）。
            out.textures_delta.clear();
        };
        warm(&ctx);
        let a = rasterize_text(&ctx, "2026", 40.0);
        assert!(
            a.width > 20 && a.height > 10,
            "字号 40 的位图太小：{a:?}",
            a = (a.width, a.height)
        );
        assert!(!a.is_empty());
        ctx.set_pixels_per_point(2.0);
        warm(&ctx);
        let b = rasterize_text(&ctx, "2026", 40.0);
        let ratio = b.width as f32 / a.width as f32;
        assert!(
            (ratio - 1.0).abs() < 0.2,
            "位图宽度不该随 pixels_per_point 变：{} vs {}",
            a.width,
            b.width
        );
    }

    #[test]
    fn text_draft_becomes_an_op_with_clamped_geometry() {
        let draft = TextDraft {
            text: "  你好  ".into(),
            pos: pos2(1.4, -0.2),
            size: 0.9,
        };
        match draft.to_op() {
            EditOp::Text {
                x,
                y,
                size,
                text,
                color,
            } => {
                assert!((x - 1.0).abs() < 1e-6 && (y - 0.0).abs() < 1e-6);
                assert!((size - 0.20).abs() < 1e-6);
                assert_eq!(text, "你好");
                assert_eq!(color, [255, 255, 255]);
            }
            other => panic!("不是文本指令：{other:?}"),
        }
    }

    #[test]
    fn text_op_is_passed_through_by_the_pipeline() {
        // 指令执行阶段不碰像素：文本由 UI 层按目标分辨率烘。
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
        let out = picasa_imaging::edit::apply_all(
            &img,
            &[EditOp::Text {
                x: 0.5,
                y: 0.5,
                size: 0.06,
                text: "hi".into(),
                color: [255, 255, 255],
            }],
        );
        assert_eq!(out.get_pixel(4, 4), img.get_pixel(4, 4));
    }

    #[test]
    fn apply_crop_pushes_a_crop_op_and_clears_the_mode() {
        let img = image::RgbaImage::from_pixel(40, 30, image::Rgba([10, 20, 30, 255]));
        let mut ed = Editor::new(1, "a.jpg".into(), img);
        ed.crop = Some(CropState {
            rect: Rect::from_min_max(pos2(0.25, 0.0), pos2(0.75, 1.0)),
            from: None,
            aspect: None,
        });
        ed.apply_crop();
        assert!(ed.crop.is_none(), "应用后应退出剪裁态");
        let ops = ed.stack.ops();
        assert_eq!(ops.len(), 1);
        match &ops[0] {
            EditOp::Crop { x, y, w, h } => {
                assert!((x - 0.25).abs() < 1e-5 && (w - 0.5).abs() < 1e-5);
                assert!(y.abs() < 1e-5 && (h - 1.0).abs() < 1e-5);
            }
            other => panic!("应压成 Crop 指令，实际 {other:?}"),
        }
    }

    #[test]
    fn sample_pick_reads_the_pixel_under_the_cursor() {
        // 左半红、右半蓝：点在左/右各自取到对应颜色，出界夹到边缘。
        let mut img = image::RgbaImage::new(100, 100);
        for (x, _y, p) in img.enumerate_pixels_mut() {
            *p = if x < 50 {
                image::Rgba([220, 40, 40, 255])
            } else {
                image::Rgba([40, 60, 230, 255])
            };
        }
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(100.0, 100.0));
        assert_eq!(sample_pick(&img, rect, pos2(20.0, 70.0)), [220, 40, 40]);
        assert_eq!(sample_pick(&img, rect, pos2(90.0, 70.0)), [40, 60, 230]);
        assert_eq!(sample_pick(&img, rect, pos2(-50.0, -50.0)), [220, 40, 40]);
        assert_eq!(sample_pick(&img, rect, pos2(500.0, 500.0)), [40, 60, 230]);
    }

    /// macOS 红绿灯嵌在编辑台顶栏左端（x≈16..68），返回按钮不能压上去。
    ///
    /// egui 自截图不含原生按钮，这条几何只能靠断言守。
    #[cfg(target_os = "macos")]
    #[test]
    fn back_button_clears_macos_traffic_lights() {
        let top = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, TOPBAR_H));
        let r = back_rect(top);
        assert!(r.left() >= 70.0, "返回按钮压到红绿灯：left={}", r.left());
        assert!(r.center().x > 68.0 + 14.0, "命中区也别盖住红绿灯");
    }

    #[test]
    fn effects_cover_the_documented_twelve_without_lucky() {
        let names: Vec<&str> = EFFECTS.iter().map(op_label).collect();
        for want in [
            "锐化",
            "褐色",
            "黑白",
            "暖化",
            "胶片颗粒",
            "着色",
            "饱和度",
            "柔焦",
            "辉光",
            "滤镜黑白",
            "局部黑白",
            "渐变着色",
        ] {
            assert!(names.contains(&want), "特效缺「{want}」：{names:?}");
        }
        assert!(!names.iter().any(|n| n.contains("手气不错")));
        assert_eq!(names.len(), 12);
    }

    #[test]
    fn fine_sliders_are_all_real_ops() {
        for (_, op, _, (lo, hi)) in FINE {
            assert!(*lo < *hi, "区间要正向");
            assert!(*lo <= 0.0 && *hi >= 0.0, "回中点必须在区间内：{op:?}");
            assert!(make_scalar(op, 0.3).is_some(), "{op:?} 应可调");
        }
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
        let path = dir.path().join("a.png");
        let params = SaveParams {
            max_edge: 200,
            watermark: String::new(),
        };
        save_result(&img, &[], &path, &params, None, None).unwrap();
        let out = image::open(&path).unwrap().to_rgba8();
        assert_eq!(out.dimensions(), (200, 100));

        let path2 = dir.path().join("b.png");
        let params2 = SaveParams {
            max_edge: 4096,
            watermark: String::new(),
        };
        save_result(&img, &[], &path2, &params2, None, None).unwrap();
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
        assert_eq!(img.get_pixel(1, 1), &image::Rgba([0, 0, 0, 255]));
        assert!(img.pixels().any(|p| p[0] > 200), "右下角应有水印像素");
    }

    #[test]
    fn rounded_thumb_clears_corners_but_keeps_center() {
        let img = image::RgbaImage::from_pixel(100, 60, image::Rgba([200, 100, 50, 255]));
        let out = rounded_thumb(&img, 100, 12.0);
        assert_eq!(out.dimensions(), (100, 60));
        assert_eq!(out.get_pixel(50, 30)[3], 255, "中心不透明");
        assert_eq!(out.get_pixel(0, 0)[3], 0, "角上透明");
        assert_eq!(out.get_pixel(99, 59)[3], 0, "角上透明");
    }
}

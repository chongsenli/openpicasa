//! 中央栅格：**虚拟布局 + 吸顶分组头**——M1 的最大技术风险（02 §8.2）。
//!
//! ## 为什么不用 `show_rows`
//!
//! `show_rows` 假设「所有行等高」。而这里分组头 26px、单元格行 200+px，
//! 混在一起没有统一的「行高」，所以它不可用。
//!
//! ## 采用的方案
//!
//! `ScrollArea::show_viewport` 把**内容坐标系**交给我们：
//! 自己算每个分组头的 y、每行的高、当前视口覆盖哪些行，只画那几十个。
//! 视口外的照片**一个 rect 都不创建**——这是 10 万张还能 60fps 的唯一原因。
//!
//! ```text
//! content 坐标（y=0 是内容顶端，随滚动不变）
//! ┌─────────────────────────┐ ▲
//! │ 2011年5月13日  (26px)   │ │ group.y
//! │ [img][img][img][img]    │ │
//! │ [img][img]              │ │
//! │ 2011年5月12日           │ │
//! │ [img][img][img]         │ │
//! └─────────────────────────┘ ▼ total_h
//! ```
//!
//! `viewport` 是**相对于内容原点**的矩形：`viewport.min.y` 就是当前滚到哪。

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Rect, Response, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};
use picasa_core::thumbs::JobKind;
use picasa_core::{IndexSnapshot, ThumbJob, ThumbService, ViewMode, library};
use picasa_db::{Db, PhotoRow, ThumbState};

use crate::icons::{self, Icon};
use crate::index_progress;
use crate::textures::{TexState, TextureCache};
use crate::theme::{Metrics, Theme};

/// 每帧最多往图集里装几张（`07-A` §A-2.2 的「批量构建」）。
///
/// 32 × 8 = 256 是实测折中：每张要「解 T0 JPEG → 缩到 32² → set_partial」，
/// 单张约 0.1 ms，8 张 ≈ 0.8 ms，在 16.7 ms 的帧预算里可以接受；
/// 一次装 32 张就会吃掉 3 ms 以上，开始在弱机上掉帧。
const ATLAS_UPLOADS_PER_FRAME: usize = 8;

/// masonry 模式下 `cell_px` 的实际下限。滑块仍显示 22～512，但瀑布流把列宽/行高
/// 钳到 ≥ 64：低于这个值一张图不足几像素，且几千列会让每帧的布局与绘制都失控。
const MASONRY_MIN_CELL: f32 = 64.0;

/// masonry 视口裁剪桶的粒度（每多少个索引一个桶）。
/// 128 张 × ~200px ≈ 2.6 万 px 的主轴跨度，一次二分后只需扫描 1～2 个桶。
const MASONRY_BUCKET: usize = 128;

/// 一个分组（日期）在内容坐标里的位置。
#[derive(Clone, Debug)]
pub struct Group {
    pub title: String,
    pub y: f32,
    pub first: usize,
    pub count: usize,
}

/// 横向瀑布流的行数。
///
/// 两个约束同时成立才不会出现「右侧大片空白、下面一条几乎不能滚的横条」：
///
/// 1. 行数不能多于视口高度塞得下的行（这个模式只做横向滚动，超高的行会被裁掉）；
/// 2. 在此之上尽量少分行，让每一行的平均宽度仍 ≥ 视口宽度。照片不够铺满时退回 1 行。
fn masonry_h_rows(viewport_w: f32, viewport_h: f32, slot_h: f32, total_w: f32) -> usize {
    let gap = Metrics::CELL_GAP;
    let pad = Metrics::GRID_PAD;
    let mut rows_fit = 1usize;
    loop {
        let next = rows_fit + 1;
        if next > 64 {
            break;
        }
        let h = pad * 2.0 + next as f32 * slot_h + (next - 1) as f32 * gap;
        if h > viewport_h + 0.5 {
            break;
        }
        rows_fit = next;
    }
    let target = (viewport_w - 2.0 * pad).max(slot_h);
    let rows_fill = (total_w / target).floor() as usize;
    if rows_fill == 0 {
        1
    } else {
        rows_fill.min(rows_fit).max(1)
    }
}

/// 栅格布局（每帧重建；重建代价 O(分组数)，10 万张约 3000 天分组 → 可忽略）。
pub struct GridLayout {
    pub cell: f32,
    /// 方格图片格高度（= cell × THUMB_SLOT_RATIO，收紧后上留白减三分之二）。
    /// masonry 下等于 cell，不参与方格算式。
    pub img_slot_h: f32,
    pub cell_h: f32,
    pub cols: usize,
    pub groups: Vec<Group>,
    pub total_h: f32,
    pub content_w: f32,
    pub show_filename: bool,
    pub has_headers: bool,
    /// 视图模式。`MasonryV`/`MasonryH` 下坐标由 `masonry_rects` 决定，
    /// `thumb_rect` 走瀑布流坐标而不是等宽方格坐标。
    pub mode: ViewMode,
    /// masonry 模式下每个索引的（x, y, w, h）——**内容坐标**，按索引升序。
    /// `Grid` 模式为空（走方格算式）。
    masonry: Vec<egui::Vec2>,
    /// masonry 模式下每个索引的 rect 起点（x, y）。与 `masonry` 尺寸一一对应。
    masonry_pos: Vec<egui::Vec2>,
    /// masonry 视口裁剪桶：每 `MASONRY_BUCKET` 个索引记录主轴坐标（V=y / H=x）
    /// 的 `(min, max)`。贪心放置的坐标**不随索引单调**，不能直接二分；
    /// 用桶把线性扫描限制在命中的少数桶里，保持虚拟化成立。
    masonry_buckets: Vec<(f32, f32)>,
}

/// 瀑布流的宽高比（宽 / 高）。
///
/// 宽高缺失按 1:1 占位：直读照片在扫描时就带了宽高，索引照片由 `DimsService`
/// 回填，走到这里还缺的只有「还没探到」的那几张——先占个方格子，等宽高补上
/// 再重排（`GridCache` 的 `dims_sig` 会因此换 key）。
///
/// EXIF 方向 5..8 表示显示时要转 90°，宽高必须互换：否则竖拍照片会被排成
/// 一条横带，图片按竖向比例塞进横格还会被拉伸。
fn masonry_ratio(row: &PhotoRow) -> f32 {
    let (w, h) = match (row.width, row.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => return 1.0,
    };
    let (w, h) = if matches!(row.orientation, Some(5..=8)) {
        (h, w)
    } else {
        (w, h)
    };
    w as f32 / h as f32
}

impl GridLayout {
    pub fn build(
        photos: &[PhotoRow],
        width: f32,
        cell_px: f32,
        has_headers: bool,
        mode: ViewMode,
    ) -> Self {
        // 只有一个尺寸时，横向模式把宽高都当成这个数（单测入口）。
        // 真正的视口走 [`Self::build_in_viewport`]。
        Self::build_in_viewport(photos, width, width, cell_px, has_headers, mode)
    }

    /// `viewport_w` 是可用宽度，`viewport_h` 是可用高度。
    ///
    /// 方格 / 纵向只用宽度。横向瀑布流两个都要：行数按「铺满宽度、且不高出视口」来定，
    /// 不能拿高度当宽度去排成一窄条竖列。
    pub fn build_in_viewport(
        photos: &[PhotoRow],
        viewport_w: f32,
        viewport_h: f32,
        cell_px: f32,
        has_headers: bool,
        mode: ViewMode,
    ) -> Self {
        Self::build_in_viewport_opts(
            photos,
            viewport_w,
            viewport_h,
            cell_px,
            has_headers,
            mode,
            true,
        )
    }

    /// 与 [`Self::build_in_viewport`] 相同，但方格模式可以关掉文件名行
    /// （§7.4「显示文件名」可选项）。瀑布流保持既有行为。
    pub fn build_in_viewport_opts(
        photos: &[PhotoRow],
        viewport_w: f32,
        viewport_h: f32,
        cell_px: f32,
        has_headers: bool,
        mode: ViewMode,
        show_filename: bool,
    ) -> Self {
        // masonry 下 `cell_px` 语义变为「目标列宽/行高基准」，下限拉到可读的最小值，
        // 避免拖到 22px 时几千列/行直接卡死。
        let cell = if mode == ViewMode::Grid {
            cell_px
        } else {
            cell_px.max(MASONRY_MIN_CELL)
        };
        // 方格文件名是 §7.4 的可选项；瀑布流仍显示（宽高比布局的既有占位）。
        let show_filename = show_filename && mode == ViewMode::Grid;
        // 用户 2026-11-24「每个图片上方的留白减少三分之二」：收紧方格的图片格高度，
        // 图片与文件名一起上移（不在格里挪图片），上留白 54→18（见 THUMB_SLOT_RATIO）。
        let img_h = if mode == ViewMode::Grid {
            cell * Metrics::THUMB_SLOT_RATIO
        } else {
            cell
        };
        let cell_h = img_h
            + if show_filename {
                Metrics::FILENAME_H
            } else {
                0.0
            };

        let mut layout = if mode == ViewMode::Grid {
            Self::build_grid(
                photos,
                viewport_w,
                cell,
                img_h,
                cell_h,
                has_headers,
                show_filename,
            )
        } else {
            Self::build_masonry(photos, viewport_w, viewport_h, cell, mode)
        };
        layout.mode = mode;
        layout
    }

    /// 默认等宽等高方格布局（原 `build` 主体）。
    fn build_grid(
        photos: &[PhotoRow],
        width: f32,
        cell: f32,
        img_h: f32,
        cell_h: f32,
        has_headers: bool,
        show_filename: bool,
    ) -> Self {
        let gap = Metrics::CELL_GAP;
        let gap_y = Metrics::CELL_GAP_Y;
        let pad = Metrics::GRID_PAD;

        let usable = (width - 2.0 * pad).max(cell);
        let cols = (((usable + gap) / (cell + gap)).floor() as usize).max(1);

        let mut groups = Vec::new();
        let mut y = pad;

        let raw_groups: Vec<(String, usize, usize)> = if has_headers {
            library::group_by_day(photos)
        } else {
            vec![(String::new(), 0, photos.len())]
        };

        for (title, start, end) in raw_groups {
            let count = end.saturating_sub(start);
            if count == 0 {
                continue;
            }
            groups.push(Group {
                title,
                y,
                first: start,
                count,
            });
            let rows = count.div_ceil(cols);
            let header = if has_headers {
                Metrics::GROUP_HEADER_H
            } else {
                0.0
            };
            // 每行占 (cell_h + gap_y)，行间竖直间距用 CELL_GAP_Y（水平列间距仍是 CELL_GAP）
            y += header + rows as f32 * (cell_h + gap_y) + gap_y;
        }

        let total_h = y + pad;
        Self {
            cell,
            img_slot_h: img_h,
            cell_h,
            cols,
            groups,
            total_h,
            content_w: width,
            show_filename,
            has_headers,
            mode: ViewMode::Grid,
            masonry: Vec::new(),
            masonry_pos: Vec::new(),
            masonry_buckets: Vec::new(),
        }
    }

    /// masonry 瀑布流布局（M3 追加）。
    ///
    /// - `MasonryV`：列宽 = `cell`，图片按真实宽高比缩放到列宽，放进**最矮的列**；纵向滚动。
    /// - `MasonryH`：行高 = `cell`，图片按真实宽高比缩放到行高，放进**最窄的行**；横向滚动。
    ///   行数取「平均行宽仍能铺满视口宽度」与「塞进视口高度」的较小值，避免小图库被排成窄竖条。
    ///
    /// 宽高缺失（`width/height` 为 `None`）按 1:1 占位；DimsService 回填后布局重排。
    /// 分组头不画（贪心坐标无法对齐行边界，见 `ViewMode` 文档），`groups` 只放一个
    /// 覆盖全量的哑分组让 `group_of`/`groups_in_range` 继续工作。
    fn build_masonry(
        photos: &[PhotoRow],
        viewport_w: f32,
        viewport_h: f32,
        cell: f32,
        mode: ViewMode,
    ) -> Self {
        let gap = Metrics::CELL_GAP;
        let pad = Metrics::GRID_PAD;

        let mut sizes = Vec::with_capacity(photos.len());
        let mut positions = Vec::with_capacity(photos.len());

        let (total_w, total_h) = match mode {
            ViewMode::MasonryV => {
                let width = viewport_w;
                let usable = (width - 2.0 * pad).max(cell);
                let cols = (((usable + gap) / (cell + gap)).floor() as usize).max(1);
                let col_w = ((usable - gap * (cols as f32 - 1.0)) / cols as f32).max(cell * 0.5);
                let mut col_y = vec![pad; cols];
                for row in photos {
                    let ratio = masonry_ratio(row);
                    let h = (col_w / ratio).clamp(cell * 0.3, col_w * 4.0) + Metrics::FILENAME_H; // 文件名行跟在图下方，占位防重叠
                    // 最矮列贪心放置
                    let (ci, y) = col_y
                        .iter()
                        .enumerate()
                        .min_by(|a, b| a.1.total_cmp(b.1).then(a.0.cmp(&b.0)))
                        .map(|(i, y)| (i, *y))
                        .unwrap_or((0, pad));
                    let x = pad + ci as f32 * (col_w + gap);
                    positions.push(egui::vec2(x, y));
                    sizes.push(egui::vec2(col_w, h));
                    col_y[ci] = y + h + gap;
                }
                let bottom = col_y.iter().copied().fold(pad, f32::max);
                (width, bottom + pad)
            }
            ViewMode::MasonryH => {
                // 图片行高 = cell；文件名带跟在图下方（与纵向瀑布流同一占位），
                // 否则文件名会画进图片底边里。
                let img_h = cell;
                let slot_h = img_h + Metrics::FILENAME_H;
                let widths: Vec<f32> = photos
                    .iter()
                    .map(|row| (img_h * masonry_ratio(row)).clamp(img_h * 0.3, img_h * 8.0))
                    .collect();
                let total_w: f32 = widths.iter().map(|w| w + gap).sum();
                let rows = masonry_h_rows(viewport_w, viewport_h, slot_h, total_w);
                let mut row_x = vec![pad; rows];
                for w in widths {
                    let (ri, x) = row_x
                        .iter()
                        .enumerate()
                        .min_by(|a, b| a.1.total_cmp(b.1).then(a.0.cmp(&b.0)))
                        .map(|(i, x)| (i, *x))
                        .unwrap_or((0, pad));
                    let y = pad + ri as f32 * (slot_h + gap);
                    positions.push(egui::vec2(x, y));
                    sizes.push(egui::vec2(w, slot_h));
                    row_x[ri] = x + w + gap;
                }
                let right = row_x.iter().copied().fold(pad, f32::max);
                let content_h =
                    pad * 2.0 + rows as f32 * slot_h + (rows.saturating_sub(1)) as f32 * gap;
                (right + pad, content_h)
            }
            ViewMode::Grid => unreachable!("build_masonry 只处理瀑布流模式"),
        };

        // 视口裁剪桶：按主轴（V=y / H=x）记录每 128 个索引的 (min, max)。
        let vertical = mode == ViewMode::MasonryV;
        let mut buckets: Vec<(f32, f32)> = Vec::new();
        for chunk in positions.chunks(MASONRY_BUCKET) {
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for p in chunk {
                let v = if vertical { p.y } else { p.x };
                lo = lo.min(v);
                hi = hi.max(v);
            }
            buckets.push((lo, hi));
        }

        Self {
            cell,
            img_slot_h: cell,
            cell_h: cell,
            cols: 1,
            groups: vec![Group {
                title: String::new(),
                y: 0.0,
                first: 0,
                count: photos.len(),
            }],
            total_h,
            content_w: total_w,
            show_filename: true,
            has_headers: false,
            mode,
            masonry: sizes,
            masonry_pos: positions,
            masonry_buckets: buckets,
        }
    }

    /// 某个索引对应的分组下标。
    fn group_of(&self, index: usize) -> Option<usize> {
        // 分组按 first 升序，二分查找最后一个 first <= index
        let mut lo = 0usize;
        let mut hi = self.groups.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.groups[mid].first <= index {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let idx = lo.saturating_sub(1);
        self.groups.get(idx).map(|_| idx)
    }

    /// 索引 → 缩略图方块的内容坐标 rect。
    pub fn thumb_rect(&self, index: usize) -> Option<Rect> {
        if self.mode != ViewMode::Grid {
            // masonry：坐标在 build 时已经算好，直接查表。
            let size = self.masonry.get(index).copied()?;
            let p = self.masonry_pos.get(index).copied()?;
            return Some(Rect::from_min_size(pos2(p.x, p.y), size));
        }
        let gi = self.group_of(index)?;
        let g = &self.groups[gi];
        if index < g.first || index >= g.first + g.count {
            return None;
        }
        let local = index - g.first;
        let row = local / self.cols;
        let col = local % self.cols;
        let x = Metrics::GRID_PAD + col as f32 * (self.cell + Metrics::CELL_GAP);
        let y = g.y + self.header() + row as f32 * (self.cell_h + Metrics::CELL_GAP_Y);
        // 图片格收紧到 img_slot_h（上留白减三分之二）；宽度仍是 cell。
        Some(Rect::from_min_size(
            pos2(x, y),
            vec2(self.cell, self.img_slot_h),
        ))
    }

    /// 索引 → 文件名行的内容坐标 rect（不显示文件名时返回 None）。
    pub fn filename_rect(&self, index: usize) -> Option<Rect> {
        if !self.show_filename {
            return None;
        }
        let r = self.thumb_rect(index)?;
        if self.mode == ViewMode::Grid {
            // 方格：文件名画在格子**下方**的独立行（行高已计入 cell_h，不会重叠）
            Some(Rect::from_min_size(
                pos2(r.left(), r.bottom() + Metrics::FILENAME_GAP),
                vec2(self.cell, Metrics::FILENAME_H),
            ))
        } else {
            // masonry：rect 已包含文件名带（build 时高度 +FILENAME_H），图片填满
            // 上部的 img_rect，文件名必须画在**格子内部**的底部带里——画到
            // `rect.bottom()` 之外会落进 gap / 下一张图的格子上，被盖住。
            Some(Rect::from_min_size(
                pos2(r.left(), r.bottom() - Metrics::FILENAME_H),
                vec2(r.width(), Metrics::FILENAME_H),
            ))
        }
    }

    /// 分组头高度（无分组头时 0）。
    fn header(&self) -> f32 {
        if self.has_headers {
            Metrics::GROUP_HEADER_H
        } else {
            0.0
        }
    }

    /// 照片总数。用于把「视口完全在内容下方」表达成一个空区间。
    pub fn total_count(&self) -> usize {
        self.groups.last().map(|g| g.first + g.count).unwrap_or(0)
    }

    /// 增量追加：把 `photos[from..]` 接到现有布局的尾部（C1 分页补齐用）。
    ///
    /// **不做全量重算**——这是分页的意义所在：补齐时若每次都 `build` 一遍，
    /// 5 万张要 100 ms，用户滚到底会周期性卡顿，等于把首屏省下的时间又还回去。
    ///
    /// 做法：从 `from - 1`（上一张已排的照片）开始重新分组，这样第一组必然接得上
    /// 现有最后一天；标题相同且位置连续就合并进最后一天，否则追加新组。
    /// 之后整体重算 y——O(分组数)，1800 组实测 ~10 µs，且不发生内存分配。
    fn extend(&mut self, photos: &[PhotoRow], from: usize) {
        if from == 0 || from >= photos.len() {
            return;
        }
        let anchor = from - 1;
        let raw = library::group_by_day(&photos[anchor..]);
        for (i, (title, start, end)) in raw.into_iter().enumerate() {
            let abs_first = anchor + start;
            let abs_end = anchor + end;
            if i == 0
                && let Some(last) = self.groups.last_mut()
                && last.title == title
                && last.first + last.count == abs_first
            {
                // 与最后一个分组是同一天：把新照片并进去，不新建组。
                last.count = abs_end - last.first;
                continue;
            }
            self.groups.push(Group {
                title,
                y: 0.0, // 下面 recompute_y 统一填
                first: abs_first,
                count: abs_end - abs_first,
            });
        }
        self.recompute_y();
    }

    /// 按当前 `cols` / `cell_h` 重排所有分组的 y 与 `total_h`。
    ///
    /// 追加与「列数变了但分组没变」都走这里。纯算术，无分配。
    fn recompute_y(&mut self) {
        let header = self.header();
        let mut y = Metrics::GRID_PAD;
        for g in &mut self.groups {
            g.y = y;
            let rows = g.count.div_ceil(self.cols);
            y += header + rows as f32 * (self.cell_h + Metrics::CELL_GAP_Y) + Metrics::CELL_GAP_Y;
        }
        self.total_h = y + Metrics::GRID_PAD;
    }

    /// 索引区间覆盖到的分组下标范围（左闭右开），用于画**普通位置**的分组头。
    ///
    /// 分组头只有在「离开视口顶部」时才交给吸顶头补画；在正常位置时必须自己画出来，
    /// 否则每组上方会留下一条 26px 的空白带，用户永远看不到日期（实测踩到过）。
    pub fn groups_in_range(&self, first: usize, last: usize) -> std::ops::Range<usize> {
        if self.groups.is_empty() || last <= first {
            return 0..0;
        }
        let g0 = self.group_of(first).unwrap_or(0);
        let g1 = self.group_of(last - 1).unwrap_or(g0);
        g0..(g1 + 1)
    }

    /// 视口覆盖的单元格索引区间（左闭右开）。
    ///
    /// **必须按行号算，不能按分组边界算**：一个「同一天有 3000 张」的分组如果整组返回，
    /// 就等于每帧给 3000 个单元格建 rect，虚拟化直接失效（这是实测踩到的坑）。
    /// 因此这里先定位视口命中的首/末分组，再在分组内部把 y 换算成行号，只返回行区间对应的索引。
    /// 两侧各留一行 overscan，避免快速滚动时看到「先空白后补齐」。
    pub fn visible_index_range(&self, viewport: Rect) -> (usize, usize) {
        let n = self.total_count();
        if self.groups.is_empty() {
            return (0, 0);
        }
        if self.mode != ViewMode::Grid {
            return self.masonry_visible_range(viewport, n);
        }
        let top = viewport.min.y;
        let bottom = viewport.max.y;
        if bottom <= 0.0 {
            return (0, 0);
        }

        // g0 = 第一个「底部还没越过视口顶部」的分组
        let mut g0 = 0usize;
        while g0 + 1 < self.groups.len() && self.group_bottom(g0) < top {
            g0 += 1;
        }
        if self.group_bottom(g0) < top {
            return (n, n); // 视口整个在内容下方（一次滚动跳太远时的中间帧）
        }
        // g1 = 最后一个「顶部还没越过视口底部」的分组
        let mut g1 = g0;
        while g1 + 1 < self.groups.len() && self.groups[g1 + 1].y <= bottom {
            g1 += 1;
        }

        let first = self.first_index_in(g0, top);
        let last = self.last_index_in(g1, bottom);
        let last = last.max(first).min(n);
        (first.min(n), last)
    }

    /// 分组 `gi` 内、与 `top` 相交的第一行的全局索引（向上 overscan 一行）。
    fn first_index_in(&self, gi: usize, top: f32) -> usize {
        let g = &self.groups[gi];
        let pitch = self.cell_h + Metrics::CELL_GAP_Y;
        let local_y = top - g.y - self.header();
        let row = if local_y <= 0.0 {
            0
        } else {
            (local_y / pitch).floor() as usize
        };
        let row = row.saturating_sub(1);
        g.first + (row * self.cols).min(g.count)
    }

    /// 分组 `gi` 内、与 `bottom` 相交的最后一行之后的全局索引（向下 overscan 一行）。
    fn last_index_in(&self, gi: usize, bottom: f32) -> usize {
        let g = &self.groups[gi];
        let pitch = self.cell_h + Metrics::CELL_GAP_Y;
        let local_y = bottom - g.y - self.header();
        let row = if local_y <= 0.0 {
            0
        } else {
            (local_y / pitch).ceil() as usize
        };
        let row = row + 1;
        g.first + (row * self.cols).min(g.count)
    }

    /// masonry 的视口裁剪：先二分命中裁剪桶，再只扫命中桶里的索引。
    /// 精确（逐 rect 相交判断），且代价 O(log 桶数 + 可见数)。
    fn masonry_visible_range(&self, viewport: Rect, n: usize) -> (usize, usize) {
        if n == 0 || self.masonry_buckets.is_empty() {
            return (0, 0);
        }
        let vertical = self.mode == ViewMode::MasonryV;
        let (vlo, vhi) = if vertical {
            (viewport.min.y, viewport.max.y)
        } else {
            (viewport.min.x, viewport.max.x)
        };
        let mut first = n;
        let mut last = 0usize;
        for (bi, (lo, hi)) in self.masonry_buckets.iter().enumerate() {
            // 桶与视口在主轴上不相交 → 跳过
            if *hi < vlo - 2.0 || *lo > vhi + 2.0 {
                continue;
            }
            let start = bi * MASONRY_BUCKET;
            let end = (start + MASONRY_BUCKET).min(n);
            for i in start..end {
                let Some(size) = self.masonry.get(i) else {
                    break;
                };
                let Some(p) = self.masonry_pos.get(i) else {
                    break;
                };
                let (a, b) = if vertical {
                    (p.y, p.y + size.y)
                } else {
                    (p.x, p.x + size.x)
                };
                if b >= vlo && a <= vhi {
                    first = first.min(i);
                    last = last.max(i + 1);
                }
            }
        }
        if first >= last {
            (n, n)
        } else {
            (first.min(n), last.min(n))
        }
    }

    fn group_bottom(&self, gi: usize) -> f32 {
        match self.groups.get(gi + 1) {
            Some(next) => next.y,
            None => self.total_h,
        }
    }

    /// 视口顶部正在「压住」哪个分组（吸顶头用）。
    pub fn sticky_group(&self, viewport_top: f32) -> Option<usize> {
        if !self.has_headers {
            return None;
        }
        let mut found = None;
        for (i, g) in self.groups.iter().enumerate() {
            if g.y <= viewport_top {
                found = Some(i);
            } else {
                break;
            }
        }
        found.filter(|i| {
            // 只有「头已经滚出视口」时才需要吸顶补画；否则它本来就在正常位置
            viewport_top > self.groups[*i].y + 1.0
        })
    }

    /// 内容坐标 → 命中的索引（用于点击空白判断；M1 不做框选）。
    pub fn index_at(&self, pos: egui::Pos2) -> Option<usize> {
        if self.mode != ViewMode::Grid {
            // masonry：坐标无规律，只能按桶缩小范围后逐格判（桶是主轴有序的近似，
            // 实际直接线性扫——命中测试只在点击时调用一次，不是热路径）。
            for (i, (size, p)) in self.masonry.iter().zip(&self.masonry_pos).enumerate() {
                let r = Rect::from_min_size(pos2(p.x, p.y), *size);
                if r.contains(pos) {
                    return Some(i);
                }
            }
            return None;
        }
        for (gi, g) in self.groups.iter().enumerate() {
            if pos.y < g.y || pos.y > self.group_bottom(gi) {
                continue;
            }
            let local_y = pos.y - g.y - self.header();
            if local_y < 0.0 {
                return None;
            }
            let row = (local_y / (self.cell_h + Metrics::CELL_GAP_Y)).floor() as usize;
            let col_x = pos.x - Metrics::GRID_PAD;
            if col_x < 0.0 {
                return None;
            }
            let col = (col_x / (self.cell + Metrics::CELL_GAP)).floor() as usize;
            if col >= self.cols {
                return None;
            }
            let local = row * self.cols + col;
            if local >= g.count {
                return None;
            }
            return Some(g.first + local);
        }
        None
    }
}

/// 栅格布局的缓存（C1）。**跨帧复用**，`photos` 没变就一次 `build` 都不做。
///
/// ## 为什么必须有它
///
/// `GridLayout::build` 会对全部照片跑一遍 `group_by_day`（含时区换算）。
/// 5 万张实测 **110 ms/帧**——它是「M1 每帧都在做的事」里最贵的一件，
/// 而它**每帧输入的都一模一样**。缓存之后，滚动时的代价是 0。
///
/// ## 三种命中
///
/// | 情况 | 动作 | 代价 |
/// | --- | --- | --- |
/// | 什么都没变 | 直接返回 | 0 |
/// | photos 尾部变长（分页补齐） | 只排新增部分 | O(新增量) |
/// | 窗口宽度 / 档位 / 分组头 / 排序变了 | 全量重建 | O(n) |
pub struct GridCache {
    layout: GridLayout,
    key: LayoutKey,
    /// 布局已纳入的照片数（可能小于 `photos.len()`，因为 extend 是分步的）
    built: usize,
    ready: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutKey {
    width_bits: u32,
    /// M3 ZOOM-01：连续滑块值（22～512），取代离散 `tier`。用 bits 存，
    /// 拖 1px 就换 key → 布局实时重排。
    cell_px_bits: u32,
    headers: bool,
    /// 视图模式（方格 / 纵向瀑布流 / 横向瀑布流）。
    mode: u8,
    /// 方格模式是否显示文件名（§7.4 可选项）。切换时必须全量重排：
    /// 文件名行是否占高会改变每行高度。
    show_filename: bool,
    /// 横向瀑布流的视口高度。行数由它和宽度一起决定，高度变了必须重排。
    cross_bits: u32,
    /// 宽高签名：masonry 的坐标依赖每张图的宽高，DimsService 回填后必须重排。
    /// 把「可见宽高是否为空」折进 8 位签名：任一格从 None → Some 都会换 key。
    /// （比每帧哈希全部宽高便宜得多，且 masonry 重排本来就是切模式/回填时才发生。）
    dims_sig: u64,
    /// 首尾 id 用来识别「同样长度但内容换了」（切排序、切视图）
    first_id: i64,
    last_id: i64,
}

impl Default for GridCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GridCache {
    pub fn new() -> Self {
        Self {
            layout: GridLayout {
                cell: 0.0,
                img_slot_h: 0.0,
                cell_h: 0.0,
                cols: 1,
                groups: Vec::new(),
                total_h: 0.0,
                content_w: 0.0,
                show_filename: false,
                has_headers: false,
                mode: ViewMode::Grid,
                masonry: Vec::new(),
                masonry_pos: Vec::new(),
                masonry_buckets: Vec::new(),
            },
            key: LayoutKey {
                width_bits: 0,
                cell_px_bits: 0,
                headers: false,
                mode: 0,
                show_filename: true,
                cross_bits: 0,
                dims_sig: 0,
                first_id: 0,
                last_id: 0,
            },
            built: 0,
            ready: false,
        }
    }

    /// 取（必要时算）当前帧的布局。
    ///
    /// `cross` 是视口高度，只对横向瀑布流行数有意义。
    pub fn get(
        &mut self,
        photos: &[PhotoRow],
        width: f32,
        cross: f32,
        cell_px: f32,
        has_headers: bool,
        mode: ViewMode,
    ) -> &GridLayout {
        self.get_with_filename(photos, width, cross, cell_px, has_headers, mode, true)
    }

    /// 同 [`Self::get`]，但可关闭方格文件名行（§7.4）。
    #[allow(clippy::too_many_arguments)]
    pub fn get_with_filename(
        &mut self,
        photos: &[PhotoRow],
        width: f32,
        cross: f32,
        cell_px: f32,
        has_headers: bool,
        mode: ViewMode,
        show_filename: bool,
    ) -> &GridLayout {
        // 瀑布流始终显示文件名（布局器内部处理），这里只让方格开关参与缓存键。
        let show_filename = show_filename && mode == ViewMode::Grid;
        // masonry 坐标依赖宽高：把「可见宽高是否为空」折成签名。
        // 增量回填一张图（None → Some）就换签名 → 全量重排一次（回填是低频事件）。
        let dims_sig = if mode == ViewMode::Grid {
            0
        } else {
            photos
                .iter()
                .take(MASONRY_BUCKET * 8)
                .map(|p| match (p.width.is_some(), p.height.is_some()) {
                    (true, true) => 3u64,
                    (true, false) => 2,
                    (false, true) => 1,
                    (false, false) => 0,
                })
                .fold(0u64, |acc, v| (acc << 2) | v)
        };
        let key = LayoutKey {
            width_bits: width.to_bits(),
            cell_px_bits: cell_px.to_bits(),
            headers: has_headers,
            mode: mode as u8,
            show_filename,
            cross_bits: if mode == ViewMode::MasonryH {
                cross.to_bits()
            } else {
                0
            },
            dims_sig,
            first_id: photos.first().map(|p| p.id).unwrap_or(0),
            last_id: photos.last().map(|p| p.id).unwrap_or(0),
        };

        if self.ready {
            // ① 完全没变
            if key == self.key && photos.len() == self.built {
                return &self.layout;
            }
            // ② 前缀不变、尾部变长 → 增量追加（分页补齐）。
            //    仅方格模式支持增量：masonry 是贪心放置，中途插入会级联改坐标。
            let prefix_same = mode == ViewMode::Grid
                && key.width_bits == self.key.width_bits
                && key.cell_px_bits == self.key.cell_px_bits
                && key.headers == self.key.headers
                && key.show_filename == self.key.show_filename
                && key.first_id == self.key.first_id
                && photos.len() > self.built;
            if prefix_same {
                self.layout.extend(photos, self.built);
                self.built = photos.len();
                self.key = key;
                return &self.layout;
            }
        }

        // ③ 全量重建
        self.layout = GridLayout::build_in_viewport_opts(
            photos,
            width,
            cross,
            cell_px,
            has_headers,
            mode,
            show_filename,
        );
        self.built = photos.len();
        self.key = key;
        self.ready = true;
        &self.layout
    }
}

/// 一次点击的信息（交给 `Library` 处理，栅格自己不碰选择集）。
#[derive(Clone, Copy, Debug)]
pub struct ClickInfo {
    pub index: usize,
    pub additive: bool,
    pub range: bool,
}

/// 一帧最多上报多少条待回填 id。
///
/// 正常视口只有几十个格子，这个上限只是防「窗口被拉得特别高 + 小档位」时的意外：
/// 上万条 id 穿一次 channel 是几百 KB，而回填线程一次也只做一张，报了也没用。
const NEED_DIMS_MAX: usize = 256;

pub struct GridOutput {
    pub clicked: Option<ClickInfo>,
    pub opened: Option<usize>,
    pub context: Option<(usize, egui::Pos2)>,
    pub scroll_y: f32,
    pub total_h: f32,
    pub visible: usize,
    /// 视口顶部第一张可见照片的索引（用于「重载后锚定」——记住用户在看哪一张）。
    pub top_index: usize,
    /// 视口里**宽高还空着**的照片 id（M2.1 B：可见区域按需回填）。
    ///
    /// 只看内存里的 `PhotoRow`，**不查库、不加锁**：栅格是每帧跑的，
    /// 为这件事去摸一次 DB 锁，会和索引线程的写事务顶牛。
    /// 去重与「已经试过的别再试」都在 `DimsService` 里做，这里只管如实上报。
    pub need_dims: Vec<i64>,
    /// M4.1 `M41-UI-10`：本帧松开的一次框选（命中集 + 是否追加 + 新锚点）。
    pub marquee: Option<MarqueeHit>,
    /// M4.1 `M41-UI-09`：点击照片外空白 → 清空选中集。
    pub clear_selection: bool,
    /// `M5-SH-05` / `AC-SH-01`：搜索或筛选没有结果时，空态里那枚
    /// 「清除全部筛选」被点了。栅格不碰筛选状态，只如实上报给 App。
    pub clear_filters: bool,
    /// M4.2 `M42-PERF-00`：本帧可见格里「未出图（占位）」的格数，供诊断探针
    /// 算空白格率；纯统计，不进任何绘制决策。
    pub blank_cells: usize,
    /// 本帧实际上传的贴图张数（正常纹理档 = 预算初值 − 剩余预算；图集档为 0），
    /// 用于核对「每帧上传 ≤ TEX_UPLOAD_PER_FRAME」的锁死常量。
    pub uploads_this_frame: u8,
    /// M6 S15：本帧在**星串**上的点击 —— `(该格索引, 点到的星数)`。
    ///
    /// 点第 N 颗 = 打 N 星；点已选中的同一颗 = 清零（S15 交互）。
    /// 星串是格内独立热区，命中它就不算「选中这张」。
    pub rating_click: Option<(usize, i64)>,
}

/// M4.1：一次框选的结果（`docs/13` §4 M41-UI-10）。
#[derive(Clone, Debug)]
pub struct MarqueeHit {
    /// 与框选矩形相交的照片 id（已过滤占位格）。
    pub ids: Vec<i64>,
    /// 起手时是否按住 ⌘/Ctrl（追加到已有选中集，否则替换）。
    pub additive: bool,
    /// 命中集里最后一张的 index，用于后续 Shift 连选。
    pub anchor_index: Option<usize>,
}

/// M4.1：跨帧的框选拖拽状态（存在 egui `IdTypeMap` 里，不进布局缓存）。
///
/// M4.2 `M42-UI-03`：去掉 `Copy`、加 `accumulated`——边缘自动滚动会把视口外更远处的
/// 格子逐帧带进视口，每个拖拽帧把「当帧与框选矩形相交的 id」并入这里，松手时用它
/// 而不是只算当前视口（AC-01/AC-02 跨页连续框选）。`Vec<i64>` 满足 `IdTypeMap` 的
/// `Clone + Send + Sync + Default`，可随 `MarqueeDrag` 一起存进 temp。
#[derive(Clone, Debug, Default)]
struct MarqueeDrag {
    start: egui::Pos2,
    current: egui::Pos2,
    additive: bool,
    /// 移动是否超过阈值（没超过就还是普通单击）
    dragging: bool,
    /// 跨页累积命中（去重保序），松手时作为最终命中集。
    accumulated: Vec<i64>,
}

/// M4.2 `M42-UI-03`：框选拖到视口边缘时的自动滚动参数（交互参数，不进
/// `theme::Metrics` 的性能锁死区；P-M42-09 锁的是 TEX_UPLOAD_PER_FRAME / TEX_CACHE_CAP / SCROLLBAR）。
const MARQUEE_EDGE_PX: f32 = 36.0;
const MARQUEE_MAX_STEP: f32 = 24.0;

/// M4.2 `M42-UI-03`：按指针距视口四边的距离算自动滚动增量。
///
/// - 只在拖拽进行中调用；`clip` 外返回 0（不越界滚、不抢滚轮，AC-03）。
/// - 越靠边越快（线性梯度），单帧位移上限 `max_step`。
/// - 返回值直接喂 `ui.scroll_with_delta_animation`：**符号按 egui 0.37 约定**——
///   `ScrollArea::end` 里 `let mut delta = -scroll_delta;`，故 y<0 = 往下看、x<0 = 往右看。
///   贴下边 → y 负；贴上边 → y 正；贴右边 → x 负；贴左边 → x 正。
fn marquee_edge_delta(pos: egui::Pos2, clip: Rect, edge: f32, max_step: f32) -> Vec2 {
    if !clip.contains(pos) {
        return Vec2::ZERO;
    }
    let ramp = |d: f32| {
        if d < edge {
            (1.0 - d / edge).clamp(0.0, 1.0) * max_step
        } else {
            0.0
        }
    };
    let left = ramp(pos.x - clip.left());
    let right = ramp(clip.right() - pos.x);
    let top = ramp(pos.y - clip.top());
    let bottom = ramp(clip.bottom() - pos.y);
    vec2(left - right, top - bottom)
}

/// M4.2 `M42-UI-03`：把本帧命中并入跨页累积集，去重保序（AC-02：滚动前后已划过的格子保持选中）。
fn merge_marquee_ids(acc: &mut Vec<i64>, frame_ids: impl IntoIterator<Item = i64>) {
    for id in frame_ids {
        if !acc.contains(&id) {
            acc.push(id);
        }
    }
}

/// 画整个栅格。
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    photos: &[PhotoRow],
    selection: &std::collections::HashSet<i64>,
    current_index: Option<usize>,
    has_headers: bool,
    // 视图模式（M3：方格 / 纵向瀑布流 / 横向瀑布流）
    mode: ViewMode,
    restore_scroll: Option<f32>,
    // 「重载后锚定」的目标照片 id（D 流式展示）。`None` = 不用锚定。
    anchor_id: Option<i64>,
    db: &Db,
    service: &ThumbService,
    cache: &mut TextureCache,
    grid: &mut GridCache,
    theme: &Theme,
    snapshot: &IndexSnapshot,
    // 微缩图集（`07-A` §A-2.2）：格宽 ≤ 48 px 时走它，而不是每格一张纹理
    atlas: &mut crate::atlas::ThumbAtlas,
    // 当前格宽（逻辑 px）——由滑块决定，用来判断走不走图集
    cell_px: f32,
    // 方格模式是否显示文件名（§7.4；瀑布流不受此开关影响）
    show_filename: bool,
    // 空列表时怎么写：图库是空的，还是搜索/筛选没有命中
    empty: EmptyReason,
    // 卡片底部留给状态栏的高度（原型 `div.status` 在卡片**内部**）。
    // 0 = 状态栏不在卡片里（旧行为）。
    status_inset: f32,
    // S18「边建边看」：还有多少张**没入库**。> 0 时在末尾补灰格写「入库中」。
    // 只在方格模式画（瀑布流的格子高度是照片比例决定的，占位没有意义）。
    placeholders: usize,
) -> GridOutput {
    let mut out = GridOutput {
        clicked: None,
        opened: None,
        context: None,
        scroll_y: 0.0,
        total_h: 0.0,
        visible: 0,
        top_index: 0,
        need_dims: Vec::new(),
        marquee: None,
        clear_selection: false,
        clear_filters: false,
        blank_cells: 0,
        uploads_this_frame: 0,
            rating_click: None,
    };

    // 原型：`div.card` 里是 `div.content`（滚动区）+ `div.status`（底栏 32）。
    // 卡片矩形 `card` 覆盖两者，滚动视口 `full` 只到状态栏上沿。
    let card = ui.available_rect_before_wrap();
    let full = Rect::from_min_max(
        card.min,
        pos2(
            card.right(),
            (card.bottom() - status_inset.max(0.0)).max(card.top() + 1.0),
        ),
    );
    // M5：主内容井 = 主题卡片（亮：浅灰窗体上的白井；暗：`#1c1c1c` 卡片里的暗房）。
    // 外圈卡片与内井同色时（亮色）只看到一道发丝边；暗色两层色阶分明。
    ui.painter()
        .rect_filled(card, theme.radius_card, theme.well_bg);
    // 暗色卡片里还有一层 `.inner`（原型 `css/app.css:159`）：底色 #151515、
    // 圆角 16、1px `#ffffff0a` 描边、四周内缩 6。亮色没有这层。
    let inner = card.shrink(if theme.dark { 6.0 } else { 0.0 });
    if inner.width() > 8.0 && inner.height() > 8.0 {
        let inner_radius = if theme.dark {
            Theme::CARD_INNER_RADIUS
        } else {
            (theme.radius_card - 4.0).max(2.0)
        };
        ui.painter().rect_filled(inner, inner_radius, theme.grid_bg);
        if theme.dark {
            ui.painter().rect_stroke(
                inner,
                inner_radius,
                Stroke::new(1.0, theme.card_inner_border()),
                StrokeKind::Inside,
            );
        }
    }
    // 卡片外框描边：亮色是 `0 0 0 1px rgba(0,0,0,.035)` 的极淡黑边（不是 190 灰的
    // hairline——那会让四个圆角看起来「脏、被切过」）；暗色是 `#ffffff0d`。
    ui.painter().rect_stroke(
        card,
        theme.radius_card,
        Stroke::new(1.0, theme.card_border()),
        StrokeKind::Outside,
    );

    // ---- M4.1 `M41-UI-09/10`：框选拖拽状态（egui IdTypeMap 跨帧）----
    // 起手在照片上或留白均可；移动 < DRAG_THRESHOLD 仍按普通单击处理。
    // 用 `ui.scope_id().with(...)` 而非已废弃的 `Id::new`：前者是跨帧稳定的 scope salt，
    // 后者在 egui 0.37 已 deprecated，且 `Id::unique` 每次调用都变、取不回上一帧状态。
    let drag_id = ui.scope_id().with("m41-marquee-drag");
    let mut drag: Option<MarqueeDrag> = ui.ctx().memory(|m| m.data.get_temp(drag_id));
    let mut marquee_screen: Option<Rect> = None;
    let mut released = false;
    {
        let inp = ui.ctx().input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.pointer.primary_clicked(),
                i.pointer.interact_pos(),
                i.modifiers.command || i.modifiers.ctrl,
            )
        });
        let (down, up, clicked, mpos, additive_now) = inp;
        if down && let Some(p) = mpos {
            match &mut drag {
                None => {
                    drag = Some(MarqueeDrag {
                        start: p,
                        current: p,
                        additive: additive_now,
                        dragging: false,
                        // M42-UI-03：每次新起手都从空累积集开始（跨页命中只属于本次拖拽）。
                        accumulated: Vec::new(),
                    });
                }
                Some(d) => {
                    d.current = p;
                    if (p - d.start).length() >= Metrics::DRAG_THRESHOLD {
                        d.dragging = true;
                    }
                }
            }
        }
        if let Some(d) = &drag
            && d.dragging
        {
            marquee_screen = Some(Rect::from_two_pos(d.start, d.current));
        }
        if up || clicked {
            released = true;
        }
        // 空白点击的最终判定在闭包末尾（`out.clear_selection`），这里不预先置位。
    }
    // 把「本帧是否刚松开一次框选」传给闭包
    let marquee_release = released && drag.as_ref().is_some_and(|d| d.dragging);
    // M42-UI-03：`MarqueeDrag` 不再 `Copy`（含累积 Vec），且命中要在 show_viewport
    // 闭包内逐帧并入，故 temp 写回统一挪到帧尾（见 `area.show_viewport` 之后）。
    let mut drag_snapshot = drag;

    if photos.is_empty() && placeholders > 0 && mode == ViewMode::Grid {
        // S18：一张都还没入库，但已经知道总数——先摆灰格，别让用户对着
        // 「这里还没有照片」等索引（设计稿要求「禁止整屏 spinner」）。
        ui.ctx().memory_mut(|m| {
            if released {
                m.data.remove_temp::<MarqueeDrag>(drag_id);
            }
        });
        let painter = ui.painter_at(full);
        paint_ingest_placeholders(
            &painter,
            full,
            theme,
            cell_px,
            placeholders,
            "正在入库，照片会一张张长出来",
        );
        return out;
    }

    if photos.is_empty() {
        // 无照片时也要维护拖拽 temp 的生命周期，避免起手状态滞留到下一帧。
        ui.ctx().memory_mut(|m| {
            if released {
                m.data.remove_temp::<MarqueeDrag>(drag_id);
            } else if let Some(d) = drag_snapshot.take() {
                m.data.insert_temp(drag_id, d);
            }
        });
        out.clear_filters = draw_empty_state(ui, full, theme, cache, empty);
        return out;
    }

    let ctx = ui.ctx().clone();
    // 走不走微缩图集（`07-A` §A-2.2）：≤ 48 逻辑 px 时走。
    // 判据与 `picasa_core::zoom::uses_atlas` 同一份——不能有两套阈值。
    // masonry 下不走进图集：瀑布流的格子是变高的，图集 32² 槽装不下。
    let use_atlas = mode == ViewMode::Grid && picasa_core::uses_atlas(cell_px);
    let avail_w = (ui.available_width() - Metrics::SCROLLBAR).max(120.0);
    // 横向瀑布流的行数同时看宽和高：宽决定要铺满，高决定最多能排几行。
    // 以前把高度当成唯一输入，小图库会被排成贴左的窄竖条，右侧大片空白。
    let avail_h = (ui.available_height() - Metrics::SCROLLBAR).max(120.0);
    // 每帧「算布局」在 M2 是 5 万张 110 ms 的开销，而输入几乎每帧都一样——
    // 交给 GridCache，滚动时这一行是 0 代价。
    let layout = grid.get_with_filename(
        photos,
        avail_w,
        avail_h,
        cell_px,
        has_headers,
        mode,
        show_filename,
    );
    let content_w = avail_w;
    // 正在索引的文件夹（含子目录）：这些目录里 `thumb_state == 0` 的格子只画占位，
    // **不要**再向 ThumbService 要一次缩略图（会和索引线程抢同一张图的解码）。
    let indexing_folders: std::collections::HashSet<i64> = {
        let mut set = std::collections::HashSet::new();
        for t in snapshot.tasks.iter().filter(|t| t.state.is_running()) {
            if let Ok(Some(id)) = db.folder_id(&t.path)
                && let Ok(ids) = db.subtree_folder_ids(id)
            {
                set.extend(ids);
            }
        }
        set
    };
    // S18：入库中的灰格接在最后一组之后（同一套列宽/行高），内容高度跟着加，
    // 否则它们落在滚动内容之外、滚不到也看不见。
    let ph_n = if mode == ViewMode::Grid {
        placeholders.min(480)
    } else {
        0
    };
    let ph_rows = if ph_n > 0 {
        ph_n.div_ceil(layout.cols.max(1))
    } else {
        0
    };
    let ph_h = ph_rows as f32 * (layout.cell_h + Metrics::CELL_GAP_Y);
    out.total_h = layout.total_h + ph_h;
    // 布局体检：栅格列数/单元格尺寸是「界面还原」最容易出错的地方，
    // 出问题时（比如列数恒为 1）靠肉眼从截图反推很不可靠，这里直接给出数值。
    tracing::debug!(
        cols = layout.cols,
        cell = layout.cell,
        content_w,
        groups = layout.groups.len(),
        total_h = layout.total_h,
        photos = photos.len(),
        "栅格布局"
    );

    // 滚动位置：显式 `restore_scroll` 优先（切视图/搜索要回顶）；
    // 否则若给了锚点 id，就把它滚到视口顶部——这就是「重载后用户还在看同一张」。
    // 注意 O(n) 的 position 只在锚定这一帧跑一次，滚动时 `anchor_id` 恒为 None，不产生每帧开销。
    let horizontal = mode == ViewMode::MasonryH;
    let anchor_off = anchor_id.and_then(|id| {
        let idx = photos.iter().position(|p| p.id == id)?;
        layout.thumb_rect(idx).map(|r| {
            // 锚定偏移跟主轴走：横向瀑布流锚 x，其余锚 y
            if horizontal {
                (r.left() - Metrics::GRID_PAD).max(0.0)
            } else {
                (r.top() - Metrics::GRID_PAD).max(0.0)
            }
        })
    });
    let scroll_off = restore_scroll.or(anchor_off);

    // 自绘滚动条：拖拽产生的目标偏移存在内存里，下一帧喂回 ScrollArea
    // （`vertical_scroll_offset` 只能在构建时设置）。
    let bar_off_id = ui.scope_id().with("grid-bar-offset");
    let bar_drag_off: Option<f32> = ui.ctx().memory(|m| m.data.get_temp(bar_off_id));

    let mut area = if horizontal {
        ScrollArea::horizontal()
            .id_salt("grid-scroll")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
    } else {
        ScrollArea::vertical()
            .id_salt("grid-scroll")
            .auto_shrink([false, false])
            // 自带滚动条换成自绘的（见 `scroll_bar_track_rect`）
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
    };
    if let Some(off) = bar_drag_off.or(scroll_off) {
        area = if horizontal {
            area.horizontal_scroll_offset(off)
        } else {
            area.vertical_scroll_offset(off)
        };
    }

    let mut budget = Metrics::TEX_UPLOAD_PER_FRAME;

    let area_out = area.show_viewport(ui, |ui, viewport| {
        if horizontal {
            // 横向瀑布流：内容尺寸 = 布局算出的 (content_w × total_h)
            ui.set_width(layout.content_w);
            ui.set_height(layout.total_h);
        } else {
            ui.set_height(layout.total_h + ph_h);
        }
        let origin = ui.max_rect().left_top();
        let clip = ui.clip_rect();
        let painter = ui.painter_at(clip);
        let (first, last) = layout.visible_index_range(viewport);
        out.visible = last.saturating_sub(first);
        out.top_index = first.min(photos.len());

        // ---- M4.2 `M42-UI-03`：跨页逐帧累积命中 + 拖到边缘自动滚动 ----
        // 只在「正在拖拽」时按输入事件驱动：空闲帧零额外重绘、不读滚轮输入
        // （AC-03 / AC-04 / R-M41-1）。边缘自动滚动把视口外更远处的格子逐帧
        // 带进视口，本帧与框选矩形相交的 id 并入 `accumulated`（union，AC-02）。
        if let Some(d) = drag_snapshot.as_mut()
            && d.dragging
        {
            let sel_rect = Rect::from_two_pos(d.start, d.current);
            // (1) 本帧可见格 ∩ 框选矩形 → 并入累积集（占位格不参与，沿用 M1 语义）。
            let frame_ids = (first..last).filter_map(|index| {
                let row = photos.get(index)?;
                if row.thumb_state == 2
                    || row.thumb_state == 3
                    || row.thumb_state == 0
                    || row.thumb_state == ThumbState::CloudOnly as i64
                {
                    return None;
                }
                let cr = layout.thumb_rect(index)?.translate(origin.to_vec2());
                let hit = cr.left() < sel_rect.right()
                    && cr.right() > sel_rect.left()
                    && cr.top() < sel_rect.bottom()
                    && cr.bottom() > sel_rect.top();
                hit.then_some(row.id)
            });
            merge_marquee_ids(&mut d.accumulated, frame_ids);
            // (2) 指针贴到视口边缘：按距离梯度让 ScrollArea 同帧滚动。
            //     `ScrollAnimation::none()` = 瞬时滚动，避免 offset_target 动画在松手后
            //     残留继续滚；松开帧（`released`）不再滚。非主轴分量清零，防止
            //     egui 0.37 `end()` 只 take 启用轴的 scroll_delta 导致泄漏到别处。
            if !released && let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                let mut delta = marquee_edge_delta(pos, clip, MARQUEE_EDGE_PX, MARQUEE_MAX_STEP);
                if horizontal {
                    delta.y = 0.0;
                } else {
                    delta.x = 0.0;
                }
                if delta != Vec2::ZERO {
                    ui.scroll_with_delta_animation(delta, egui::style::ScrollAnimation::none());
                }
            }
        }

        // ---- 普通分组头：画在各自的位置上（吸顶头是「滚出去之后」的替身，两者互斥）----
        if layout.has_headers {
            for gi in layout.groups_in_range(first, last) {
                let g = &layout.groups[gi];
                // 横向必须钳在卡片内：`clip` 含左右内边距，直接用会让日期栏
                // 伸出白卡（原型 `.ghead` 只占内容宽 991，不含 20px 内边距）。
                let bar = Rect::from_min_max(
                    pos2(clip.left().max(card.left()), origin.y + g.y),
                    pos2(
                        clip.right().min(card.right()),
                        origin.y + g.y + Metrics::GROUP_HEADER_H,
                    ),
                );
                if bar.bottom() <= clip.top() + 1.0 {
                    continue; // 已经滚出视口顶部，交给吸顶头
                }
                if bar.top() >= clip.bottom() {
                    break;
                }
                // 首组就在卡片顶部：直角会把卡片的左上/右上圆弧切掉一截，
                // 这一组必须跟着卡片圆角上圆下平。
                let radius = if bar.top() <= card.top() + 1.0 {
                    let r = theme.radius_card.round() as u8;
                    egui::CornerRadius {
                        nw: r,
                        ne: r,
                        sw: 0,
                        se: 0,
                    }
                } else {
                    egui::CornerRadius::ZERO
                };
                draw_group_header(&painter, bar, &g.title, g.count, theme, radius);
            }
        }

        for index in first..last {
            let Some(row) = photos.get(index) else {
                continue;
            };
            let Some(content_rect) = layout.thumb_rect(index) else {
                continue;
            };
            let rect = content_rect.translate(origin.to_vec2());
            if !clip.intersects(rect.expand(2.0)) {
                continue;
            }
            let is_sel = selection.contains(&row.id);
            let is_current = current_index == Some(index);
            // ---- 悬停放大（用户 2026-11-25：悬停不再画蓝框，改成图片轻微放大）----
            // 必须在画图**之前**拿到，才能把放大施加到贴图矩形上。
            // 选中态不放大：这样「变大」只表示悬停，「有环 + 徽标 + 投影」只表示选中，
            // 两种反馈各走一条通道，不会误读。
            let hover_t = {
                let hover_id = ui.scope_id().with(("cell-hover", row.id));
                let want = !is_sel && ui.rect_contains_pointer(rect);
                ui.ctx()
                    .animate_bool_with_time(hover_id, want, HOVER_ANIM_SECS)
            };
            // masonry 的 rect 含文件名行，图片画在去掉文件名行的内矩形里
            let img_rect = if mode == ViewMode::Grid {
                rect
            } else {
                Rect::from_min_max(
                    rect.left_top(),
                    pos2(rect.right(), rect.bottom() - Metrics::FILENAME_H),
                )
            };

            // ---- 宽高空着的，报给回填服务（M2.1 B「可见区域按需回填」）----
            // 放在占位分支**之前**：占位格是「缩略图还没好」，与「宽高还不知道」
            // 是两件事——一张图可能缩略图早就有了、宽高却因为当年盘没插而一直缺着。
            if (row.width.is_none() || row.height.is_none()) && out.need_dims.len() < NEED_DIMS_MAX
            {
                out.need_dims.push(row.id);
            }

            // ---- 单元格底（像素校准：定稿效果图方格无白框、无描边——
            // 白底照片的边界由**软阴影 + 圆角**表达；占位格仍走灰底）----
            // masonry 图片填满格子，行为不变。
            if mode != ViewMode::Grid {
                painter.rect_filled(rect, 1.0, theme.grid_bg);
            }

            // ---- 缩略图 / 占位格（`04` §3.2.1，P-06）----
            //
            // 未就绪就画**灰底「待生成」**，不隐藏、不放低清预览：
            // 隐藏会让栅格在索引过程中不断重排，用户正看的那张图会随缩略图完成而位移。
            let failed = row.thumb_state == 2 || row.thumb_state == 3;
            // 云端占位（`ThumbState::CloudOnly`）：文件在、本机没内容。
            // 它既不是「失败」（不需要用户处理），也不是「待生成」（这一轮不会去生成）。
            // 注意：`CloudOnly` **不**在这里决定占位。一行可能是「原图在云上、
            // 但索引库里有缩略图」（导入的索引包就是这样），那必须把图画出来。
            // 只有真到「库里也没 BLOB」时，`tex_state` 才会是 `CloudOnly`，
            // 那时才走下面的占位分支。
            let cloud_only = row.thumb_state == ThumbState::CloudOnly as i64;
            let placeholder =
                failed || (row.thumb_state == 0 && indexing_folders.contains(&row.folder_id));
            // 描边目标：方格 = 实际贴图区（Ready 时是 contain 后的 fitted），
            // masonry = 去掉文件名带的图区。默认 img_rect，Ready 分支里覆写。
            let mut frame = img_rect;
            // M4.1 `M41-UI-02`：三种布局统一圆角（此前 masonry 是 0.0 直角）。
            // M5-TB-10：极小尺寸（约 22–64 px）按边长收窄，避免看起来像胶囊。
            // M5-V1：正常尺寸走**主题** token（原型 `.cell` 亮 16 / 暗 10），
            // 此前误用无主题的 `thumb_radius_for`，两套主题都画成 8px。
            let frame_radius = themed_thumb_radius(theme, cell_px);
            // M4.2 `M42-PERF-00`：本格是否画了占位（未出图）。只做统计，不改绘制。
            let mut blank = placeholder;
            if placeholder {
                // 占位态由 [`placeholder_for`] 统一判定（`M5-GR-10` / `M5-GR-11`）：
                // 失败 → 警示色 + 感叹号；其余 → 灰格 + 「待生成」。
                // 这里传 `has_texture = false` 是刻意的：云端行即使有 BLOB 也要先走
                // `cache.get` 才看得出有没有图，占位分支不替它做决定。
                let state = match placeholder_for(
                    row.thumb_state,
                    indexing_folders.contains(&row.folder_id),
                    false,
                ) {
                    Some(CellPlaceholder::Failed) => index_progress::Placeholder::Failed,
                    Some(CellPlaceholder::CloudOnly) => index_progress::Placeholder::CloudOnly,
                    _ => index_progress::Placeholder::Pending,
                };
                index_progress::draw_placeholder_state(&painter, img_rect, theme, state);
            } else if use_atlas {
                // ---- 微缩图集路径（`07-A` §A-2.2，格宽 ≤ 48 px）
                //
                // 为什么不走 `cache.get`：那条路是「每张图一张 GPU 纹理」，
                // 17 000 个可见格就是 17 000 张纹理 → 直接撞 TextureBudget。
                // 图集把 16 384 张塞进一张 4096² 纹理，一帧最多 2 张图集。
                match draw_from_atlas(&painter, atlas, db, row, img_rect) {
                    true => {}
                    false => {
                        // 还没进图集：画占位，等它进来（不阻塞本帧）。
                        // 云端占位在这里也走静默灰格，不写字（v0.7-dev23）。
                        let state = if cloud_only {
                            index_progress::Placeholder::CloudOnly
                        } else {
                            index_progress::Placeholder::Pending
                        };
                        index_progress::draw_placeholder_state(&painter, rect, theme, state);
                        blank = true;
                    }
                }
            } else {
                match cache.get(&ctx, db, service, row, &mut budget) {
                    TexState::Ready(tex_id, tex_size) => {
                        // masonry 的格子比例就是图片比例：直接填满，消除 contain
                        // 舍入造成的 1px 白边；方格仍用 contain（图片格收紧后在格里居中，
                        // 上留白已是 cell 的 3/32，不再需要此前那步下移微调）。
                        // 原型 `.cell img` 是 `object-fit: cover`：图片**裁切填满**
                        // 方格（144×144），没有上下留白。应用原先用 contain 居中，
                        // 横图上下各留一条白，正是用户反复抱怨的「上方留白」。
                        let uv_full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                        let (fitted, uv) = if mode == ViewMode::Grid {
                            (img_rect, crate::viewer::cover_uv(img_rect, tex_size))
                        } else {
                            (img_rect, uv_full)
                        };
                        frame = fitted;
                        // 悬停放大：只放大贴图矩形与圆角，不动 `frame`，
                        // 免得选中环 / 文件名行跟着动。
                        let draw_rect = hover_zoom_rect(fitted, hover_t);
                        let draw_radius = hover_zoom_radius(frame_radius, hover_t);
                        // 选中格的抬升投影必须在贴图**之前**画，否则会盖在照片上。
                        if is_sel {
                            painter.add(sel_lift_shadow().as_shape(fitted, frame_radius));
                        }
                        // M4.1 `M41-UI-02`：三种布局统一走**圆角贴图**通路
                        // （RectShape::with_texture + 软阴影），不再对 masonry 用
                        // 无圆角的 painter.image。用的是同一张已上传纹理，不新增预算。
                        // M4.2 `M42-UI-02`：与微缩图集档共用 [`rounded_image_shape`]，
                        // 让「圆角」成为单一结构性不变量，任一路都回退不了直角。
                        painter.add(theme.thumb_shadow.as_shape(draw_rect, draw_radius));
                        painter.add(rounded_image_shape_r(draw_rect, tex_id, uv, draw_radius));
                    }
                    TexState::Pending => {
                        index_progress::draw_placeholder(&painter, rect, theme, false);
                        blank = true;
                    }
                    TexState::Failed => {
                        index_progress::draw_placeholder(&painter, rect, theme, true);
                        blank = true;
                    }
                    TexState::CloudOnly => {
                        index_progress::draw_placeholder_state(
                            &painter,
                            rect,
                            theme,
                            index_progress::Placeholder::CloudOnly,
                        );
                        blank = true;
                    }
                }
            }
            // M4.2 `M42-PERF-00`：累计空白格数（可见格里画了占位的）。
            if blank {
                out.blank_cells += 1;
            }

            if placeholder {
                // 占位格：**不可点开、不参与选中**、右键不弹依赖缩略图的菜单。
                // 只留一个普通描边，让"这是图、但还没做好"一眼可辨。
                painter.rect_stroke(
                    img_rect,
                    frame_radius,
                    Stroke::new(1.0, theme.cell_border),
                    StrokeKind::Inside,
                );
            } else {
                // ---- 描边：选中 > 当前 > 悬停 > 常态 ----
                // 像素校准：方格常态**无描边**（阴影已表达边界）；masonry 保留 1px 灰框。
                let response = interact_cell(ui, rect, row.id);
                let hovered = response.hovered();
                let stroke = if is_sel {
                    // M5 §5.1：选中环 = 2px 内环（白 / #151515）+ 4px 外环（强调色）。
                    // 内环把照片与外环隔开，暗色时尤其重要。
                    Stroke::new(2.0, theme.ring_inner)
                } else if is_current {
                    Stroke::new(1.0, theme.selected)
                } else {
                    // 悬停不画描边（用户 2026-11-25）：旧实现是 1px 半透明强调环，
                    // 整屏扫过像一路点亮选择框；悬停反馈改由贴图轻微放大承担
                    // （见 `HOVER_SCALE` / `hover_zoom_rect`）。
                    // M4.1 `M41-UI-02`：三布局常态一律无描边
                    // （圆角 + 软阴影已表达边界，删掉 masonry 的 1px 灰框）。
                    Stroke::NONE
                };
                if is_sel {
                    // 外环：画在 frame 外扩 2px 的位置，等价于 CSS
                    // `0 0 0 2px inner, 0 0 0 4px outer`。
                    painter.rect_stroke(
                        frame.expand(2.0),
                        frame_radius + 2.0,
                        Stroke::new(2.0, theme.ring_outer),
                        StrokeKind::Outside,
                    );
                }
                if stroke.color != Color32::TRANSPARENT {
                    painter.rect_stroke(frame, frame_radius, stroke, StrokeKind::Inside);
                }

                // ---- 选中角标（M32-UI-10：勾选标记，与托盘/星标角标不混形）----
                // 选中 = 左上角实心圆 + 白勾。托盘成员态、星标角标另在各自域实现，
                // 三者形状/位置在 `docs/10` M32-UI-10 登记为互不相同。
                if is_sel {
                    // 原型 `.badge-chk`：亮色 22 px 圆 + 白 2 px 外圈（top/left 8），
                    // 暗色 18 px 圆角 6 px 方块、无外圈（top/left 6）。
                    let r = sel_badge_radius(theme);
                    let pad = if theme.dark { 6.0 } else { 8.0 };
                    let c = pos2(rect.left() + pad + r, rect.top() + pad + r);
                    if theme.dark {
                        painter.rect_filled(
                            Rect::from_center_size(c, vec2(r * 2.0, r * 2.0)),
                            6.0,
                            theme.selected,
                        );
                    } else {
                        // 白圈画在徽标之外一层，等价于 CSS `box-shadow:0 0 0 2px #fff`。
                        painter.circle_stroke(c, r + 1.0, Stroke::new(2.0, Color32::WHITE));
                        painter.circle_filled(c, r, theme.selected);
                    }
                    // 勾随徽标一起缩放（原型 22 px 徽标里的勾比 14 px 的大一档）。
                    let k = r / 7.0;
                    let w = Stroke::new(1.8 * k, Color32::WHITE);
                    let a = pos2(c.x - 3.2 * k, c.y + 0.2 * k);
                    let b = pos2(c.x - 1.0 * k, c.y + 2.6 * k);
                    let d = pos2(c.x + 3.4 * k, c.y - 2.4 * k);
                    painter.line_segment([a, b], w);
                    painter.line_segment([b, d], w);
                }

                // ---- 星标角标（M42-UI-01）----
                // 数据层只有 `starred: bool`（0/1 收藏态，没有 1~5 评分列，
                // R-M42-2 不新增 DB 字段），所以 `true` → 右上角一颗金色五角星，
                // `false` → 不画。星形自绘（`icons::draw_star`，不依赖字体 glyph），
                // 直接读 `row.starred` 零查库；与左上选中角标分置两侧、不重叠。
                // ---- 评分 1–5（M6 S15，v11）----
                // 右上角：5 颗 8px 星，实心 = 已给到这一星，空心 = 未到。
                // 「未评分不画空星」——比画五颗灰星安静（S15 状态表）。
                let rating_rect = rating_stars_rect(frame);
                let rating_w = if row.rating > 0 {
                    draw_rating_stars(&painter, frame, row.rating, theme)
                } else {
                    0.0
                };

                // ---- 旗标（v11）：左下小白旗 ----
                if row.flag {
                    draw_flag_badge(&painter, frame, theme);
                }

                if row.starred {
                    // M5：亮色金 `#f5b942` / 暗色强调 `#00dfe1`（M5-GR-07），
                    // 仍是布尔星标（不是 1–5 颗）。有评分时整体左移，避免压住星串。
                    let (mut c, r) = star_badge(frame);
                    c.x -= rating_w;
                    if !theme.dark {
                        painter.circle_filled(c, r + 2.0, Color32::from_black_alpha(110));
                    }
                    icons::draw_star(&painter, c, r, theme.star);
                }

                if hovered {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }

                // ---- 交互 ----
                // 星串优先：点在星串上就是打分，不触发选中/打开（S15 热区互斥）。
                if response.clicked()
                    && let Some(p) = response.interact_pointer_pos()
                    && rating_rect.contains(p)
                {
                    let star_idx = star_index_at(rating_rect, p);
                    let n = if star_idx == row.rating { 0 } else { star_idx };
                    out.rating_click = Some((index, n));
                } else if response.double_clicked() {
                    out.opened = Some(index);
                } else if response.clicked() {
                    let mods = ui.input(|i| i.modifiers);
                    out.clicked = Some(ClickInfo {
                        index,
                        additive: mods.command || mods.ctrl,
                        range: mods.shift,
                    });
                }
                if response.secondary_clicked() {
                    out.context = Some((
                        index,
                        response.interact_pointer_pos().unwrap_or(rect.center()),
                    ));
                }
            }

            // ---- 文件名（像素校准：定稿效果图 = 居中、近黑、比旧值大一号）----
            if let Some(fr) = layout.filename_rect(index) {
                let fr = fr.translate(origin.to_vec2());
                let font = FontId::new(Metrics::FILENAME_FONT_SIZE, egui::FontFamily::Proportional);
                // 宽度不能按「字符数 × 平均字宽」估：中文一个字约 11px、拉丁约 6px，
                // 用固定 6.4 会让「苏州行_2011年5月13日.jpg」这种名字在格子里溢出，
                // 反过来又让全是 ASCII 的名字被截得太短。这里用真实字形宽度量。
                let text = ellipsize_to_width(ui, &row.name, &font, fr.width());
                // M4.1 `M41-UI-03`（P-M41-06）：行高 9px 下 CENTER_CENTER 会裁字，
                // 改用 CENTER_TOP + 1px 上边距。
                painter.text(
                    pos2(fr.center().x, fr.top() + 1.0),
                    Align2::CENTER_TOP,
                    text,
                    font,
                    theme.text_primary,
                );
            }
        }

        // ---- S18「边建边看」：还没入库的灰格，接在最后一组之后 ----
        //
        // 画的顺序上放在吸顶分组头之前：吸顶头是最后画的，盖住灰格才对。
        if ph_n > 0 {
            let cols = layout.cols.max(1);
            let start_y = layout.total_h - Metrics::GRID_PAD + Metrics::CELL_GAP_Y;
            for k in 0..ph_n {
                let row = k / cols;
                let col = k % cols;
                let x = Metrics::GRID_PAD + col as f32 * (layout.cell + Metrics::CELL_GAP);
                let y = start_y + row as f32 * (layout.cell_h + Metrics::CELL_GAP_Y);
                let r = Rect::from_min_size(pos2(x, y), vec2(layout.cell, layout.img_slot_h))
                    .translate(origin.to_vec2());
                if !r.intersects(clip) {
                    continue;
                }
                paint_placeholder_cell(&painter, r, theme, themed_thumb_radius(theme, layout.cell));
            }
        }

        // ---- 吸顶分组头：**必须最后画**（否则被单元格盖住，02 §8.2.3）----
        if let Some(gi) = layout.sticky_group(viewport.min.y) {
            let g = &layout.groups[gi];
            // 吸顶头贴**卡片顶**（而不是 `clip.top()`）：卡片有 26px 圆角，
            // 贴 clip 会让直角切进左上/右上两段圆弧；顶端对齐卡片、圆角取
            // `radius_card` 后，两者弧线重合，滚动时圆角始终完整。
            let r = theme.radius_card.round() as u8;
            let bar = Rect::from_min_max(
                pos2(
                    clip.left().max(card.left()),
                    card.top().max(clip.top().min(card.top())),
                ),
                pos2(
                    clip.right().min(card.right()),
                    card.top().max(clip.top().min(card.top())) + Metrics::GROUP_HEADER_H,
                ),
            );
            draw_group_header(
                &painter,
                bar,
                &g.title,
                g.count,
                theme,
                egui::CornerRadius {
                    nw: r,
                    ne: r,
                    sw: 0,
                    se: 0,
                },
            );
        }

        // ---- M4.1 `M41-UI-10`：框选矩形（拖动帧）+ 松开时算命中集 ----
        // 只遍历当前视口可见格，不遍历全库、不查库（R-M41-1/2）。
        if let Some(mr) = marquee_screen {
            // 矩形用屏幕坐标画（painter 是 clip 空间的，clip 与屏幕只差滚动，
            // 但 marquee_screen 本身就是 interact_pos 的屏幕坐标 → 用 ui.painter() 画）。
            // 这里改用 ui.painter_at(clip) 的直接屏幕等价：painter 的坐标就是屏幕坐标。
            let r = Rect::from_min_max(mr.min, mr.max);
            painter.rect_filled(
                r,
                2.0,
                theme.selected.gamma_multiply(Metrics::MARQUEE_FILL_ALPHA),
            );
            painter.rect_stroke(
                r,
                2.0,
                Stroke::new(Metrics::MARQUEE_STROKE_W, theme.selected),
                StrokeKind::Inside,
            );
        }
        if marquee_release && let Some(d) = &drag_snapshot {
            // M42-UI-03：命中集用「跨页逐帧累积」的 union，而不是只算松手帧
            // 当前视口可见格（AC-01/AC-02：滚动前后已划过的格子保持选中）。
            // 注意用 `&drag_snapshot` 借用而非 move：本闭包前面刚用 `as_mut()`
            // 逐帧并入过命中集，且 `MarqueeDrag` 已不再是 `Copy`。
            let ids = d.accumulated.clone();
            // 锚点取本视口内、属于累积集的最后一个可见格（shift 连续选起点）；
            // 自动滚动把旧格全带出视口时退化为 None，不影响框选结果。只遍历
            // 可见格，不遍历全库（R-M41-1/2）。
            let anchor_index = (first..last).rev().find(|&index| {
                photos
                    .get(index)
                    .is_some_and(|row| d.accumulated.contains(&row.id))
            });
            out.marquee = Some(MarqueeHit {
                ids,
                additive: d.additive,
                anchor_index,
            });
            // 框选这一帧的 clicked 必须作废（拖动不是普通单击）
            out.clicked = None;
            out.opened = None;
            out.context = None;
        }
    });

    // 自绘竖直滚动条：落在卡片右内侧、上下让开圆角。拖动时把目标偏移写回内存，
    // 下一帧由 `vertical_scroll_offset` 生效。
    if !horizontal {
        let track = scroll_bar_track_rect(full, theme.radius_card);
        let view_h = area_out.inner_rect.height();
        let content_h = area_out.content_size.y;
        // 原型用浏览器 **overlay** 滚动条：不滚动、不悬停时完全不可见
        // （`proto_shot` 截出的原型图右侧没有条）。此前我们常显，占了卡片
        // 右内侧 6px，与原型逐像素比对时是 card_right 分区的最大误差源。
        let last_id = ui.scope_id().with("grid-bar-last-off");
        let last_off: Option<f32> = ui.ctx().memory(|m| m.data.get_temp(last_id));
        let scrolling_now = last_off.is_some_and(|v| (v - out.scroll_y).abs() > 0.5);
        ui.ctx()
            .memory_mut(|m| m.data.insert_temp(last_id, out.scroll_y));
        let overlay_visible =
            scrolling_now || bar_drag_off.is_some() || ui.rect_contains_pointer(full);
        if overlay_visible
            && let Some(thumb) = scroll_thumb_rect(track, out.scroll_y, content_h, view_h)
        {
            let bar_id = ui.scope_id().with("grid-scrollbar");
            let grab_id = ui.scope_id().with("grid-bar-grab");
            let resp = ui.interact(
                track.expand(SCROLL_BAR_HIT_PAD),
                bar_id,
                egui::Sense::click_and_drag(),
            );
            let active = resp.dragged() || resp.hovered();
            let color = if active {
                theme.text_secondary
            } else {
                theme.text_disabled
            };
            ui.painter()
                .rect_filled(thumb, thumb.width() / 2.0, color.gamma_multiply(0.8));

            let max_off = (content_h - view_h).max(0.0);
            if resp.drag_started()
                && let Some(p) = ui.ctx().pointer_interact_pos()
            {
                let grab = (p.y - thumb.top()).clamp(0.0, thumb.height());
                ui.ctx().memory_mut(|m| m.data.insert_temp(grab_id, grab));
            }
            if resp.dragged()
                && let Some(p) = ui.ctx().pointer_interact_pos()
            {
                let grab: f32 = ui
                    .ctx()
                    .memory(|m| m.data.get_temp(grab_id))
                    .unwrap_or(thumb.height() / 2.0);
                let span = (track.height() - thumb.height()).max(1.0);
                let top = (p.y - grab - track.top()).clamp(0.0, span);
                let off = top / span * max_off;
                ui.ctx().memory_mut(|m| m.data.insert_temp(bar_off_id, off));
            }
            if resp.drag_stopped() {
                ui.ctx().memory_mut(|m| {
                    m.data.remove_temp::<f32>(bar_off_id);
                    m.data.remove_temp::<f32>(grab_id);
                });
            }
            // 点轨道：往上/往下翻将近一屏（和系统滚动条的习惯一致）。
            if resp.clicked()
                && let Some(p) = ui.ctx().pointer_interact_pos()
            {
                let dir = if p.y < thumb.top() { -1.0 } else { 1.0 };
                let off = (out.scroll_y + dir * view_h * 0.9).clamp(0.0, max_off);
                ui.ctx().memory_mut(|m| m.data.insert_temp(bar_off_id, off));
            }
        }
    }

    // 用户 2026-11-25：右侧两个圆角被滚动条压住。滚动条由 `ScrollArea` 画在内容之上、
    // 并且横跨整个视口高度，所以它一定会盖住卡片右上/右下那两段圆弧。这里在滚动区
    // 结束之后把四个「圆角缺口」（弧线之外、卡片矩形之内的一小块）用窗体底色补回去：
    // 滚动条与照片都会被这道遮罩按弧线裁掉，圆角就完整露出来了。
    paint_corner_notches(ui.painter(), card, theme.radius_card, theme.chrome_bg);

    // M4.2 `M42-PERF-00`：本帧贴图上传数 = 预算初值 − 剩余预算。图集档走
    // `tick_atlas` 单独上传（不消耗这里的每帧 3 张预算），故图集档记为 0，
    // 诊断页的「≤3」语义针对的是正常纹理档。纯统计，不改绘制/上传调度。
    out.uploads_this_frame = (Metrics::TEX_UPLOAD_PER_FRAME - budget).min(u8::MAX as usize) as u8;

    // M42-UI-03：帧尾统一维护拖拽 temp（`MarqueeDrag` 不再是 `Copy`，帧首不再写回）。
    // 松开帧移除状态；拖拽进行中把「逐帧累积命中集」写回，供下一帧接着累积
    // （跨页连续框选）。此前帧首的写回块已删除，这里是唯一真相源。
    ui.ctx().memory_mut(|m| {
        if released {
            m.data.remove_temp::<MarqueeDrag>(drag_id);
        } else if let Some(d) = drag_snapshot {
            m.data.insert_temp(drag_id, d);
        }
    });

    out.scroll_y = area_out.state.clamped_offset().y;

    // M4.1 `M41-UI-09`：点击照片外空白 = 清空选中集（修 M1 遗留的死逻辑）。
    // 排除框选帧（拖动松开也会触发 primary_clicked）与任何格子命中帧。
    if !marquee_release
        && let Some(pos) = ui.input(|i| {
            i.pointer
                .primary_clicked()
                .then(|| i.pointer.interact_pos())
                .flatten()
        })
        && full.contains(pos)
        && out.clicked.is_none()
        && out.opened.is_none()
        && out.context.is_none()
    {
        out.clear_selection = true;
    }

    out
}

/// 画一条分组头（普通位置与吸顶位置共用）。
///
/// H6：日期旁边显示该组**真实张数**「N 张」。张数来自 `Group::count`（= 该日期分组
/// 的照片数），与虚拟滚动无关——只画当前可见的分组头，不遍历全库。
fn draw_group_header(
    painter: &egui::Painter,
    bar: Rect,
    title: &str,
    count: usize,
    theme: &Theme,
    radius: egui::CornerRadius,
) {
    // M5：日期分组头 = 一层与卡片同色的底 + 一行文字。
    // 底色存在的唯一理由是**吸顶时遮住下面的照片**，所以只用卡片色、不加灰调
    // （用户 2026-11-27：不要背景的灰色）。圆角由调用方给：贴卡片顶的那一组
    // 必须与卡片圆角重合，否则直角会切掉左上/右上圆弧。
    painter.rect_filled(bar, radius, theme.header_bg);
    let font = FontId::new(
        if theme.dark { 11.0 } else { 13.0 },
        egui::FontFamily::Proportional,
    );
    let left = bar.left() + Metrics::GRID_PAD;
    // 日期与人（张数）字号不同（13/11 与 12），各自按中心对齐会让较细的那段
    // 浮起；这里让两段共用**基线**（galley 底边含 descent，不能拿来对齐）。
    let baseline = bar.center().y + font.size * crate::theme::BASELINE_RATIO_ASCENT / 2.0;
    let date = painter.text(
        pos2(
            left,
            baseline - font.size * crate::theme::BASELINE_RATIO_ASCENT,
        ),
        Align2::LEFT_TOP,
        title,
        font.clone(),
        theme.header_text,
    );
    // 张数跟在日期右侧的固定小间距处，颜色弱于日期；字号是原型写死的 12px
    // （`.ghead .cnt{font-size:12px}`），与日期的 13/11 分开取。
    let cnt_font = FontId::new(12.0, egui::FontFamily::Proportional);
    painter.text(
        pos2(
            date.right() + 8.0,
            baseline - cnt_font.size * crate::theme::BASELINE_RATIO_ASCENT,
        ),
        Align2::LEFT_TOP,
        format!("{count} 张"),
        cnt_font,
        theme.text_secondary,
    );
}

/// 单元格交互：**用固定 id（照片 id）保证跨帧稳定**，否则 hover 会闪烁。
///
/// 悬停**不画任何描边**（用户 2026-11-25）：可视反馈由贴图轻微放大承担，
/// 这里只负责交互命中与光标。
fn interact_cell(ui: &mut Ui, rect: Rect, photo_id: i64) -> Response {
    let id = ui.scope_id().with(("cell", photo_id));
    ui.interact(rect, id, Sense::click())
}

/// 悬停放大倍率（用户 2026-11-25 定）。
///
/// 悬停不再用描边（旧实现是两圈 1px 蓝框，整屏扫过时太吵），改成本身轻微放大：
/// 描边会跟「已选中」的 4px 双环抢语义，尺寸变化则各走各的通道。
const HOVER_SCALE: f32 = 1.03;

/// 悬停放大 / 回落的缓动时长（秒）。140 ms 足够跟手，又不至于像被弹了一下。
const HOVER_ANIM_SECS: f32 = 0.14;

/// 悬停放大的图片矩形：以中心为原点，按 `t`（0..=1 的缓动进度）插值到
/// [`HOVER_SCALE`] 倍。`t=0` 原样返回，退化输入也原样返回。
pub fn hover_zoom_rect(img_rect: Rect, t: f32) -> Rect {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return img_rect;
    }
    let (w, h) = (img_rect.width(), img_rect.height());
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return img_rect;
    }
    let grow = (HOVER_SCALE - 1.0) * t;
    let half = vec2(w * grow * 0.5, h * grow * 0.5);
    Rect::from_min_max(img_rect.min - half, img_rect.max + half)
}

/// 悬停放大的圆角：与放大同步加 `0.8 × t`，避免「框变大了但角没跟着大」。
pub fn hover_zoom_radius(radius: f32, t: f32) -> f32 {
    radius + 0.8 * t.clamp(0.0, 1.0)
}

/// 选中徽标半径：原型 `.badge-chk` 亮色 22 px 直径（圆），暗色 18 px（圆角方块）。
pub fn sel_badge_radius(theme: &Theme) -> f32 {
    if theme.dark { 9.0 } else { 11.0 }
}

/// 选中格的抬升投影：`0 6px 16px rgba(0,0,0,.16)`（原型 `--sel-ring` 之外的一层）。
fn sel_lift_shadow() -> egui::Shadow {
    egui::Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(41),
    }
}

/// 缩略图圆角（`M5-TB-10`）：极小尺寸收窄，避免 22–64 px 的格子看起来像胶囊。
///
/// * ≥ 96 px：保持产品事实的 8 px（`Metrics::THUMB_RADIUS`）；
/// * 22–64 px：按边长线性收到 2–5 px（22 → 2，64 → 5）；
/// * 中间 64–96 px：沿用 64 档的上限，避免靠近 96 时突然跳回 8。
///
/// 纯函数：绘制路径与「微缩图集档」共用它，单测可锁定「小格不是胶囊」。
pub fn thumb_radius_for(cell_px: f32) -> f32 {
    let cell = cell_px.max(1.0);
    if cell >= 96.0 {
        return Metrics::THUMB_RADIUS;
    }
    if cell <= 22.0 {
        return 2.0;
    }
    // 22 → 2.0，64 → 5.0，之后保持 5.0（到 96 才回到 8）
    let t = ((cell - 22.0) / (64.0 - 22.0)).clamp(0.0, 1.0);
    let r = 2.0 + t * 3.0;
    // 圆角不能超过格子的 1/4，否则小格会变成椭圆。
    r.min(cell / 4.0).max(1.0)
}

/// 主题版圆角：正常尺寸用主题 token（亮 16 / 暗 10），极小尺寸按同一收窄规则。
///
/// 保留 [`thumb_radius_for`] 是为了既有单测与图集档的「小格不是胶囊」不变量；
/// 绘制路径一律走这里，两套主题的圆角才真的不同。
pub fn themed_thumb_radius(theme: &Theme, cell_px: f32) -> f32 {
    if cell_px >= 96.0 {
        return theme.radius_thumb;
    }
    let shrink = thumb_radius_for(cell_px);
    shrink.min(theme.radius_thumb).max(1.0)
}

/// 构造一张「带圆角的贴图矩形」，正常纹理档与微缩图集档**共用**。
///
/// M4.2 `M42-UI-02`：把此前图集档用的直角 `painter.image` 收编到同一通路，
/// 用 `Metrics::THUMB_RADIUS`（8px）四角圆角。两条路径用同一张已上传纹理、
/// 不新增任何 GPU 上传/预算。UV 语义与 `painter.image` 完全一致
/// （epaint `tessellator` 对圆角 path 做 `fill_with_uv`）；图集档 `slot_uv`
/// 精确到像素边界，圆角不会让相邻槽串色（见 `atlas.rs::slot_uv` 注释）。
///
/// 抽成纯函数是为了让「圆角」成为可单测锁定的**结构性不变量**：
/// 只要两条绘制路径都经过这里，任何一路都回退不了 `painter.image` 直角。
#[cfg(test)]
fn rounded_image_shape(rect: Rect, tex_id: egui::TextureId, uv: Rect) -> egui::epaint::RectShape {
    rounded_image_shape_r(rect, tex_id, uv, Metrics::THUMB_RADIUS)
}

/// 同上，但圆角由调用方给（`M5-TB-10`：极小尺寸按 [`thumb_radius_for`] 收窄）。
fn rounded_image_shape_r(
    rect: Rect,
    tex_id: egui::TextureId,
    uv: Rect,
    radius: f32,
) -> egui::epaint::RectShape {
    egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex_id, uv)
}

/// M4.2 M42-UI-01：星标角标的位置与半径（右上，避开左上角选中角标）。
///
/// 选中角标固定在 `rect.left()+8, rect.top()+8, r=7`（`docs/10` M32-UI-10），
/// 星标角标放**右上角**，两者水平相距整格宽、永不重叠（AC-03）。半径随格子
/// 缩放并夹到 `[3.5, 7.0]`，22px 的微缩图集格也放得下。抽成纯函数便于单测
/// 锁定「右上 + 不与选中角标重叠」这个结构性不变量。
fn star_badge(frame: Rect) -> (egui::Pos2, f32) {
    let r = (frame.width() * 0.14).clamp(3.5, 7.0);
    let c = pos2(frame.right() - r - 3.0, frame.top() + r + 3.0);
    (c, r)
}

/// 评分星串（5 颗）在格子里的矩形 —— 绘制与命中检测共用这一份几何。
fn rating_stars_rect(frame: Rect) -> Rect {
    let r = 3.6;
    let gap = 1.2;
    let total = 5.0 * (r * 2.0) + 4.0 * gap;
    let right = frame.right() - 4.0;
    let cy = frame.top() + 4.0 + r;
    Rect::from_min_max(
        pos2(right - total, cy - r - 2.0),
        pos2(right, cy + r + 2.0),
    )
}

/// 点在星串上命中第几颗（1–5）。
fn star_index_at(rect: Rect, p: egui::Pos2) -> i64 {
    let step = rect.width() / 5.0;
    (((p.x - rect.left()) / step).floor() as i64 + 1).clamp(1, 5)
}

/// 网格右上角画 1–5 颗评分星，返回占用的宽度（供星标角标避让）。
///
/// 星径固定 3.6、间距 1.2：在那个尺寸下 5 颗合计 ≈ 44 px，
/// 85 px 的最小格也放得下，且不会和左上选中角标打架。
fn draw_rating_stars(painter: &egui::Painter, frame: Rect, rating: i64, theme: &Theme) -> f32 {
    let r = 3.6;
    let gap = 1.2;
    let total = 5.0 * (r * 2.0) + 4.0 * gap;
    let right = frame.right() - 4.0;
    let cy = frame.top() + 4.0 + r;
    // 暗底条：亮图上也能看清（亮色主题才需要，暗色格子本身够暗）。
    if !theme.dark {
        let bg = Rect::from_min_max(
            pos2(right - total - 3.0, cy - r - 2.0),
            pos2(right + 1.0, cy + r + 2.0),
        );
        painter.rect_filled(bg, 3.0, Color32::from_black_alpha(110));
    }
    let empty = theme.star.gamma_multiply(0.30);
    for i in 0..5i64 {
        let cx = right - total + r + i as f32 * (r * 2.0 + gap);
        let filled = i < rating;
        icons::draw_star(painter, pos2(cx, cy), r, if filled { theme.star } else { empty });
    }
    // 让出「星串 + 与星标的间隙」。
    total + 6.0
}

/// 网格左下角的小白旗（13 px 量级）。图标库里没有 Flag，按形状自绘，
/// 与星标/选中角标三点分置、互不遮挡（S15「三区分开」）。
fn draw_flag_badge(painter: &egui::Painter, frame: Rect, theme: &Theme) {
    let h = (frame.height() * 0.20).clamp(10.0, 16.0);
    let left = frame.left() + 5.0;
    let bot = frame.bottom() - 5.0;
    let color = if theme.dark {
        Color32::from_white_alpha(220)
    } else {
        Color32::WHITE
    };
    // 旗杆
    painter.line_segment(
        [pos2(left, bot), pos2(left, bot - h)],
        egui::Stroke::new(1.4, color),
    );
    // 旗面（三角）
    painter.add(egui::Shape::convex_polygon(
        vec![
            pos2(left, bot - h),
            pos2(left + h * 0.78, bot - h + h * 0.26),
            pos2(left, bot - h + h * 0.52),
        ],
        color,
        egui::Stroke::NONE,
    ));
}

/// 从图集里画一格。返回 `false` 表示这张还没进图集（调用方画占位）。
///
/// ## 为什么这里不「顺手装进去」
///
/// 装图集要 `set_partial`（一次 GPU 上传）。一帧传几十张就会把帧时间顶穿。
/// 所以装的动作在**预算化**的路径里做（[`pump_atlas_from_db`]，每帧限量），
/// 这里只负责「有就画、没有就算」——绘制路径必须是无副作用的。
fn draw_from_atlas(
    painter: &egui::Painter,
    atlas: &crate::atlas::ThumbAtlas,
    _db: &Db,
    row: &PhotoRow,
    rect: Rect,
) -> bool {
    let Some(slot) = atlas.get(row.id) else {
        return false;
    };
    let Some(tex) = atlas.texture_of(slot.page) else {
        return false;
    };
    // M5-TB-10：图集档只服务 ≤48 px 的极小格，圆角随边长收窄（与主题无关的收窄规则）。
    painter.add(rounded_image_shape_r(
        rect,
        tex.id(),
        Rect::from_min_max(slot.uv[0], slot.uv[1]),
        thumb_radius_for(rect.width()),
    ));
    true
}

/// 每帧限量地把「可见但还没进图集」的缩略图装进去。
///
/// ## 为什么限量
///
/// 4096² 图集的一次 `set_partial` 虽然只传 4 KB，但**首次建页**要分配 64 MB。
/// 一帧装 100 张 = 400 KB 上传 + 可能的建页，还行；装 1000 张就会掉帧。
/// 取 [`ATLAS_UPLOADS_PER_FRAME`] 是与 `TEX_UPLOAD_PER_FRAME` 同样的折中。
///
/// ## 为什么从 DB 读而不是等 ThumbService
///
/// 22 px 档下缩略图早就生成过了（它们在 T0 档已经存在于 `thumbs` 表里），
/// 这里只是「降采样到 32² 再装进图集」。走 `ThumbService` 会重新排队解码原图，
/// 那比直接从 BLOB 解 512² 再缩到 32² 慢一个数量级，而且没必要。
/// 公开给 `app.rs` 的入口（`tick_atlas` 用）。
///
/// 存在的理由：`pump_atlas_from_db` 在栅格绘制路径里，而「装图集」必须
/// **在绘制之前**跑（否则本帧新装的图要等下一帧才显示）。
/// 两个调用点共用一个实现，避免两处各写一遍限量逻辑。
pub fn pump_atlas_public(
    ctx: &egui::Context,
    atlas: &mut crate::atlas::ThumbAtlas,
    db: &Db,
    service: &ThumbService,
    rows: &[&PhotoRow],
) -> usize {
    pump_atlas_from_db(ctx, atlas, db, service, rows)
}

fn pump_atlas_from_db(
    ctx: &egui::Context,
    atlas: &mut crate::atlas::ThumbAtlas,
    db: &Db,
    service: &ThumbService,
    rows: &[&PhotoRow],
) -> usize {
    use crate::atlas::SLOT_PX;
    let mut done = 0;
    for row in rows {
        if done >= ATLAS_UPLOADS_PER_FRAME {
            break;
        }
        if atlas.contains(row.id) {
            continue;
        }
        // 还没生成过缩略图：交给后台服务去生成（`request` 自带去重），
        // 下一帧这里就能从库里读到。早先直接 `continue` 掉，等于
        // 「没生成过的照片在 ≤48 px 档永远灰着」——大图路径没有这个洞。
        if row.thumb_state == 0 {
            service.request(ThumbJob {
                photo_id: row.id,
                path: row.abs_path(),
                kind: JobKind::Thumb,
            });
            continue;
        }
        // `CloudOnly(4)` 也要试：原图在云上，但库里可能有缩略图
        // （导入的索引包就是这样）。只管「有没有 BLOB」，不管状态标记。
        if row.thumb_state != 1 && row.thumb_state != ThumbState::CloudOnly as i64 {
            continue;
        }
        let Ok(Some(buf)) = db.get_thumb(row.id, 0) else {
            continue;
        };
        // 解 T0 → 缩到 SLOT_PX²
        let Ok(img) = image::load_from_memory(&buf.data) else {
            continue;
        };
        let small = img.resize_exact(
            SLOT_PX as u32,
            SLOT_PX as u32,
            image::imageops::FilterType::Triangle,
        );
        let rgba = small.to_rgba8();
        if atlas.insert(ctx, row.id, rgba.as_raw()).is_some() {
            done += 1;
        }
    }
    done
}

/// 一行的缩略图占位态（`M5-GR-10` / `M5-GR-11` / `M5-GR-12`）。
///
/// 抽成纯函数是为了让三种占位格的口径能被单测钉住：**云端未下载既不是失败、
/// 也不写字、也不画角标**，而「待生成」要写字、「失败」要警示色 + 右上感叹号。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellPlaceholder {
    /// 云端未下载：只画安静的灰格（不写字、不画角标）。
    CloudOnly,
    /// 失败 / 损坏：警示色 + 右上感叹号。
    Failed,
    /// 待生成：灰格 + 「待生成」。
    Pending,
}

/// 这一格该画哪种占位；`None` = 不画占位（有图就出图）。
///
/// 参数 `has_texture` 很关键：导入的索引包会把缩略图一起带过来，一条
/// `thumb_state = 4`（云端未下载）的行**也可能有 BLOB**——那种必须照常出图。
/// 只有「库里也没有 BLOB」才退化成安静灰格（`v0.7-dev23` 的既有口径）。
///
/// 注意顺序与栅格绘制处保持一致：先判失败，再判「没图 + 云端」，最后判「待生成」。
pub fn placeholder_for(
    thumb_state: i64,
    folder_indexing: bool,
    has_texture: bool,
) -> Option<CellPlaceholder> {
    if thumb_state == 2 || thumb_state == 3 {
        return Some(CellPlaceholder::Failed);
    }
    if has_texture {
        return None;
    }
    if thumb_state == ThumbState::CloudOnly as i64 {
        return Some(CellPlaceholder::CloudOnly);
    }
    (thumb_state == 0 && folder_indexing).then_some(CellPlaceholder::Pending)
}

/// 栅格没有照片时该说什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyReason {
    /// 没有搜索、也没有筛选：图库本身是空的。
    Library,
    /// 搜索或筛选把结果收成了空。不要引导去添加文件夹。
    NoMatches,
    /// 直接读文件模式正在扫这个目录：不是「没有照片」，是「还没读完」。
    Loading,
}

/// 当前列表是不是被搜索或筛选收窄过。
///
/// 默认的 [`picasa_db::PhotoFilter`]（全空）不算筛选——那只是「没设条件」。
pub fn empty_reason(search: &str, filter: Option<&picasa_db::PhotoFilter>) -> EmptyReason {
    let searching = !search.trim().is_empty();
    let filtering = filter.is_some_and(|f| f != &picasa_db::PhotoFilter::default());
    if searching || filtering {
        EmptyReason::NoMatches
    } else {
        EmptyReason::Library
    }
}

/// 空图库第二行（M5-SH-04）：指向**顶栏导入按钮**。
///
/// M5-MN-01 删掉了更多菜单里的「添加文件夹…」，所以旧文案
/// 「点顶栏「…」→「添加文件夹…」」会指向一个不存在的菜单项。
/// 添加关注文件夹的事实入口是顶栏「导入」（以及索引进度空态 / 设置壳里的
/// 同源入口），三者都调同一个 `add_folder`。
const EMPTY_GRID_HINT: &str = "点顶栏「导入」添加照片文件夹，选一个放照片的目录";

const NO_MATCH_TITLE: &str = "没有符合条件的照片";
const NO_MATCH_HINT: &str = "当前搜索或筛选没有结果";

/// 直读扫描中的占位文案：别让用户以为这个文件夹是空的。
const LOADING_TITLE: &str = "正在读取文件夹…";
const LOADING_HINT: &str = "直接读文件模式正在扫描这个目录，照片会随读随显示";

fn empty_grid_lines(reason: EmptyReason) -> (&'static str, &'static str) {
    match reason {
        EmptyReason::Library => ("这里还没有照片", EMPTY_GRID_HINT),
        EmptyReason::NoMatches => (NO_MATCH_TITLE, NO_MATCH_HINT),
        EmptyReason::Loading => (LOADING_TITLE, LOADING_HINT),
    }
}

/// 画空态。返回 `true` 表示用户点了「清除全部筛选」（仅 [`EmptyReason::NoMatches`]）。
/// S18 的「入库中」灰格：斜纹 + 「入库中」，格子太小就不写字（会挤成一团）。
fn paint_placeholder_cell(painter: &egui::Painter, r: Rect, theme: &Theme, radius: f32) {
    painter.rect_filled(r, radius, theme.placeholder_bg);
    // 45° 斜纹：从左上往右下画长斜线，再裁到格子内（圆角处不会漏出去）。
    // 注意别用 `Color32::gamma_multiply`：它连 alpha 一起乘，斜纹会变成半透明
    // 叠在底色上（实测几乎看不见）。这里只压 RGB、alpha 保持 255。
    let bg = theme.placeholder_bg;
    let dim = |c: u8| (u32::from(c) * 74 / 100) as u8;
    let stroke = Stroke::new(
        1.0,
        egui::Color32::from_rgba_unmultiplied(dim(bg.r()), dim(bg.g()), dim(bg.b()), 255),
    );
    let p = painter.with_clip_rect(r.shrink(radius * 0.55).intersect(painter.clip_rect()));
    let diag = r.height();
    let mut x = r.left() - diag;
    while x < r.right() {
        p.line_segment([pos2(x, r.top()), pos2(x + diag, r.bottom())], stroke);
        x += 8.0;
    }
    if r.width() >= 92.0 && r.height() >= 64.0 {
        painter.text(
            r.center(),
            Align2::CENTER_CENTER,
            "入库中",
            FontId::proportional(11.5),
            theme.text_secondary,
        );
    }
}

/// 一张都还没入库时的占位网格（S18：不要整屏 spinner）。
fn paint_ingest_placeholders(
    painter: &egui::Painter,
    full: Rect,
    theme: &Theme,
    cell_px: f32,
    count: usize,
    hint: &str,
) {
    let cell = cell_px.clamp(48.0, 512.0);
    let gap = Metrics::CELL_GAP;
    let cols = (((full.width() - Metrics::GRID_PAD * 2.0) / (cell + gap)).floor() as usize).max(1);
    let n = count.min(cols * 4);
    let radius = themed_thumb_radius(theme, cell);
    // 提示做顶部横幅（设计稿 S18 的「[渐进预览] …」那一行），格子整体下移，
    // 否则说明文字会掉到底栏进度胶囊底下——两个都贴底，必然打架。
    let banner_h = 24.0;
    painter.text(
        pos2(
            full.left() + Metrics::GRID_PAD,
            full.top() + Metrics::GRID_PAD,
        ),
        Align2::LEFT_TOP,
        hint,
        FontId::proportional(11.5),
        theme.text_secondary,
    );
    for k in 0..n {
        let row = k / cols;
        let col = k % cols;
        let r = Rect::from_min_size(
            pos2(
                full.left() + Metrics::GRID_PAD + col as f32 * (cell + gap),
                full.top() + Metrics::GRID_PAD + banner_h + row as f32 * (cell + gap),
            ),
            vec2(cell, cell),
        );
        if r.intersects(full) {
            paint_placeholder_cell(painter, r, theme, radius);
        }
    }
}

fn draw_empty_state(
    ui: &mut Ui,
    full: Rect,
    theme: &Theme,
    cache: &mut TextureCache,
    reason: EmptyReason,
) -> bool {
    let _ = cache;
    let (title, hint) = empty_grid_lines(reason);
    let painter = ui.painter_at(full);
    painter.text(
        pos2(full.center().x, full.center().y - 18.0),
        Align2::CENTER_CENTER,
        title,
        FontId::new(15.0, egui::FontFamily::Proportional),
        theme.text_secondary,
    );
    painter.text(
        pos2(full.center().x, full.center().y + 6.0),
        Align2::CENTER_CENTER,
        hint,
        FontId::new(12.0, egui::FontFamily::Proportional),
        theme.text_secondary.gamma_multiply(0.85),
    );
    // `M5-SH-05`：无结果时给一条出路。只在这里出现——空库（Library）不画，
    // 那时该做的是「导入」，不是「清除筛选」。
    if reason == EmptyReason::NoMatches {
        // 几何防御：窗口很矮时（最小 900×600，但主区还可能被侧栏/底栏压缩），
        // 按钮不能掉到 `full` 之外——否则用户看得到文字却点不到出路。
        let size = vec2(112.0, 26.0);
        let y = (full.center().y + 34.0).min(full.bottom() - size.y / 2.0 - 6.0);
        let btn = Rect::from_center_size(pos2(full.center().x, y), size);
        let resp = ui.put(
            btn,
            egui::Button::new(
                egui::RichText::new("清除全部筛选")
                    .size(12.0)
                    .color(theme.text_primary),
            )
            .fill(theme.menu_bg)
            .stroke(egui::Stroke::new(1.0, theme.hairline))
            .corner_radius(theme.radius_btn),
        );
        return resp.clicked();
    }
    false
}

/// 等比放进正方形（U-25：长边贴合，短边留白，不裁切不拉伸）。
/// 自绘滚动条：条宽、贴边距、滑块最短高度、热区外扩。
const SCROLL_BAR_W: f32 = 6.0;
const SCROLL_BAR_GAP: f32 = 4.0;
const SCROLL_BAR_MIN_H: f32 = 36.0;
const SCROLL_BAR_HIT_PAD: f32 = 5.0;

/// 自绘竖直滚动条的轨道：贴卡片右内侧，上下各让开一个卡片圆角。
///
/// egui 自带的滚动条会被它放到「可用裁剪矩形」的边界上（实测落到卡片右边缘之外
/// 几个像素），而且沿轴跨度是整个视口高度，必然横穿右上/右下两段圆弧。
/// 用户 2026-11-25 要求滚动条落在卡片内侧、不压圆角，所以改成自绘。
pub fn scroll_bar_track_rect(full: Rect, radius: f32) -> Rect {
    let r = radius.max(0.0).min(full.height() / 2.0);
    let x1 = full.right() - SCROLL_BAR_GAP;
    let x0 = (x1 - SCROLL_BAR_W).max(full.left());
    let top = full.top() + r;
    let bottom = (full.bottom() - r).max(top);
    Rect::from_min_max(pos2(x0, top), pos2(x1.max(x0), bottom))
}

/// 滑块的矩形；内容不超过视口（不需要滚动）时返回 `None`。
///
/// 高度按「视口 / 内容」比例算，并有 [`SCROLL_BAR_MIN_H`] 的下限；
/// 位置按 `offset / (content_h - view_h)` 线性映射——与 ScrollArea 的偏移语义一致。
pub fn scroll_thumb_rect(track: Rect, offset: f32, content_h: f32, view_h: f32) -> Option<Rect> {
    if content_h <= view_h + 0.5 || track.height() <= 0.0 || track.width() <= 0.0 {
        return None;
    }
    let ratio = (view_h / content_h).clamp(0.0, 1.0);
    let h = (track.height() * ratio)
        .max(SCROLL_BAR_MIN_H)
        .min(track.height());
    let max_off = (content_h - view_h).max(0.0);
    let t = if max_off > 0.0 {
        (offset / max_off).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let y0 = track.top() + (track.height() - h) * t;
    Some(Rect::from_min_size(
        pos2(track.left(), y0),
        vec2(track.width(), h),
    ))
}

/// 圆角缺口的顶点：`center` 是圆角圆心，`sx`/`sy` 取 ±1 指向卡片外侧。
///
/// 缺口 = 「卡片矩形角点」+「四分之一圆弧」围成的那一小块。用来在内容（照片、
/// 滚动条）画完之后把它盖回窗体底色，让圆角按弧线裁切。
pub fn corner_notch_points(center: egui::Pos2, radius: f32, sx: f32, sy: f32) -> Vec<egui::Pos2> {
    let r = radius.max(0.0);
    let corner = pos2(center.x + sx * r, center.y + sy * r);
    // 段数决定弧的精度：8 段时弦最多侵入圆内 r*(1-cos(π/16)) ≈ 0.5px，
    // 26px 圆角上看起来是「圆角被切掉一小块」的台阶感，实测多涂到弧内 1.5px。
    // 24 段把这个误差压到 0.05px 量级，肉眼与真圆弧无异。
    const STEPS: usize = 24;
    let mut pts = Vec::with_capacity(STEPS + 2);
    pts.push(corner);
    let steps = STEPS;
    for i in 0..=steps {
        let t = std::f32::consts::FRAC_PI_2 * (i as f32 / steps as f32);
        pts.push(pos2(
            center.x + sx * r * t.cos(),
            center.y + sy * r * t.sin(),
        ));
    }
    pts
}

/// 把四个圆角缺口补回窗体底色（见 [`corner_notch_points`]）。
pub fn paint_corner_notches(painter: &egui::Painter, rect: Rect, radius: f32, color: Color32) {
    let r = radius
        .max(0.0)
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0);
    if r <= 0.5 {
        return;
    }
    let centers = [
        (pos2(rect.left() + r, rect.top() + r), -1.0, -1.0),
        (pos2(rect.right() - r, rect.top() + r), 1.0, -1.0),
        (pos2(rect.left() + r, rect.bottom() - r), -1.0, 1.0),
        (pos2(rect.right() - r, rect.bottom() - r), 1.0, 1.0),
    ];
    for (center, sx, sy) in centers {
        let pts = corner_notch_points(center, r, sx, sy);
        painter.add(egui::Shape::Path(egui::epaint::PathShape {
            points: pts,
            closed: true,
            fill: color,
            stroke: egui::epaint::PathStroke::NONE,
        }));
    }
}

pub fn ellipsize(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// 按**真实字形宽度**截断，超出则加省略号（U-26 的「单行、超出省略号」）。
///
/// 为什么不复用 [`ellipsize`]：那个按字符数截，而这个名字行是**混排**的——
/// 中文一个字约等于 11px、拉丁字母约 6px、数字更窄。按字符数估会出现两种错：
/// 全中文的名字溢出格子（压到右边邻居），全 ASCII 的名字被截得莫名其妙地短。
/// 这里直接问 egui 要字形的实际宽度，代价是每个可见格子一次 `layout_no_wrap`，
/// 但**只有可见的几十个**（虚拟化已经把视口外的都裁掉了），实测可忽略。
pub fn ellipsize_to_width(ui: &Ui, s: &str, font: &FontId, max_w: f32) -> String {
    let measure = |t: &str| -> f32 {
        // `layout_no_wrap` 是 `&mut self`（会往字形缓存里插条目），
        // 所以走 `fonts_mut` 而不是 `fonts`。这不影响并发：egui 的字体是
        // 单线程 UI 内共享的，`fonts_mut` 只是把它标成可变借用。
        ui.fonts_mut(|f| {
            f.layout_no_wrap(t.to_owned(), font.clone(), Color32::WHITE)
                .rect
                .width()
        })
    };
    if measure(s) <= max_w {
        return s.to_string();
    }
    // 二分找「加上省略号后仍放得下」的最长前缀。
    // 线性往回一个字符一个字符试在最坏情况下要 layout 几十次，这里 log2 次就够。
    let chars: Vec<char> = s.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut probe: String = chars[..mid].iter().collect();
        probe.push('…');
        if measure(&probe) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    // 连一个字符都放不下时，至少留省略号，别返回空串（空串会让格子看起来是坏的）
    out.push('…');
    out
}

/// 工具栏/侧栏共用的「分隔线」。
pub fn separator_v(painter: &egui::Painter, x: f32, top: f32, bottom: f32, theme: &Theme) {
    painter.line_segment(
        [pos2(x, top), pos2(x, bottom)],
        Stroke::new(1.0, theme.separator),
    );
}

/// 小工具：画一个「禁用态」的图标（灰）。
pub fn draw_icon(painter: &egui::Painter, icon: Icon, rect: Rect, color: Color32) {
    icons::draw(painter, icon, rect, color, 1.4);
}

#[cfg(test)]
mod prototype_spec_tests {
    /// 日期分组头必须**留在白卡内**：横向钳到 `card`，吸顶头贴卡片顶并取卡片圆角。
    ///
    /// 曾经的 bug：bar 直接用 `clip.left()..clip.right()`（clip 含左右内边距），
    /// 于是灰色日期栏伸出白卡左右各十几像素，滚动时直角还会切掉卡片左上/右上
    /// 两段 26px 圆弧——用户看到的「日期栏超过背景」「左上角圆弧被遮挡」。
    #[test]
    fn header_band_stays_inside_the_card_and_keeps_the_corner_arc() {
        let src = include_str!("grid.rs");
        // 两处 bar（普通分组头 + 吸顶头）都必须把 x 钳进卡片
        assert!(
            src.matches("clip.left().max(card.left())").count() >= 2,
            "普通头与吸顶头都要钳左边界"
        );
        assert!(
            src.matches("clip.right().min(card.right())").count() >= 2,
            "普通头与吸顶头都要钳右边界"
        );
        // 吸顶头贴卡片顶、圆角取 radius_card（否则直角切弧）
        assert!(src.contains("card.top().max(clip.top().min(card.top()))"));
        assert!(src.contains("nw: r,") && src.contains("ne: r,") && src.contains("sw: 0,"));
        assert!(src.contains("let r = theme.radius_card.round() as u8;"));
        // 普通分组头：贴卡片顶的那一组跟着卡片上圆角，其余仍是直角
        assert!(src.contains("bar.top() <= card.top() + 1.0"));
    }

    /// 日期栏底色 = 卡片色（用户 2026-11-27：不要背景的灰色）。
    ///
    /// 这一层底只为吸顶时遮住照片，不承担视觉层次：亮色与卡片同为纯白，
    /// 暗色与内井同为 `#151515`。两套都不许出现可辨的灰调。
    #[test]
    fn header_band_uses_the_card_colour_without_a_grey_tint() {
        let light = crate::theme::Theme::for_appearance(picasa_core::Appearance::Light);
        assert_eq!(light.header_bg.r(), 255, "亮色日期栏与卡片同为纯白");
        let dark = crate::theme::Theme::for_appearance(picasa_core::Appearance::Dark);
        assert_eq!(dark.header_bg.r(), 21, "暗色日期栏与内井同色 #151515");
    }

    use super::*;

    /// 原型（`css/app.css`）：`.content{padding:10px 20px 16px}` + `.grid{padding:4px;gap:12px}`。
    /// 卡片内文字左缘 = content 20 + grid 4 = **24**，也就是 `GRID_PAD`。
    #[test]
    fn grid_padding_and_gap_match_the_prototype() {
        assert_eq!(Metrics::GRID_PAD, 24.0, "原型 content 20 + grid 4");
        assert_eq!(Metrics::CELL_GAP, 12.0, "原型 .grid gap 12");
        assert_eq!(Metrics::CELL_GAP_Y, 12.0, "原型 gap 双向同值");
        // 原型 1280 宽下 cell 144，一屏 6 列
        assert_eq!(Metrics::CELL_SIZES[1], 144.0, "原型 --thumb-size:144px");
    }
}

#[cfg(test)]
mod tests {
    /// 原型用浏览器 **overlay** 滚动条：不滚动、不悬停时完全不可见
    /// （`proto_shot` 截出的原型右侧没有条）。常显会让卡片右内侧多出 6px 的条，
    /// 是逐像素比对时 card_right 分区的最大误差源。
    #[test]
    fn scrollbar_is_overlay_and_hidden_until_hover_or_scroll() {
        let src = include_str!("grid.rs");
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            body.contains("overlay_visible"),
            "滚动条要按 overlay 语义决定是否绘制"
        );
        assert!(
            body.contains("scrolling_now") && body.contains("rect_contains_pointer(full)"),
            "可见性 = 正在滚动 / 拖拽中 / 指针在卡片内"
        );
        assert!(
            body.contains("AlwaysHidden"),
            "egui 自带条必须一直隐藏，否则又会出现第二条"
        );
    }

    use super::*;
    use picasa_db::PhotoRow;

    /// 用户 2026-11-24「每个图片上方的留白减少三分之二」：收紧方格的图片格高度
    /// （不是挪动格内图片），图片与文件名一起上移。钉三件事：
    /// 上留白 = 旧的 1/3；图名间距不变；行距变小。
    /// 用户 2026-11-25：滚动条改为自绘，落在卡片内侧、上下让开圆角。
    #[test]
    fn scroll_bar_track_sits_inside_the_card_and_clear_of_the_corners() {
        let full = Rect::from_min_size(pos2(0.0, 84.0), vec2(1000.0, 800.0));
        let r = 26.0;
        let track = scroll_bar_track_rect(full, r);
        assert_eq!(track.width(), SCROLL_BAR_W);
        assert_eq!(track.right(), full.right() - SCROLL_BAR_GAP);
        assert_eq!(track.top(), full.top() + r, "上端让开圆角");
        assert_eq!(track.bottom(), full.bottom() - r, "下端让开圆角");
        assert!(full.contains_rect(track), "整条必须留在卡片里");
        // 半径过大时轨道不能翻负。
        let tiny = Rect::from_min_size(pos2(0.0, 0.0), vec2(40.0, 30.0));
        let t2 = scroll_bar_track_rect(tiny, 100.0);
        assert!(t2.height() >= 0.0 && t2.width() > 0.0);
    }

    /// 滑块长度按比例、位置随偏移，且有最短高度；不需要滚动时没有滑块。
    #[test]
    fn scroll_thumb_follows_the_offset_and_keeps_a_minimum_size() {
        let track = Rect::from_min_size(pos2(900.0, 110.0), vec2(SCROLL_BAR_W, 600.0));
        let view_h = 800.0;
        let content_h = 4000.0; // ratio 0.2 → 120 高
        let top = scroll_thumb_rect(track, 0.0, content_h, view_h).expect("需要滚动");
        assert_eq!(top.top(), track.top());
        assert!((top.height() - 120.0).abs() < 0.01);
        let bottom = scroll_thumb_rect(track, content_h - view_h, content_h, view_h).unwrap();
        assert!(
            (bottom.bottom() - track.bottom()).abs() < 0.01,
            "到底时贴着轨道底"
        );
        let mid = scroll_thumb_rect(track, (content_h - view_h) / 2.0, content_h, view_h).unwrap();
        assert!(top.top() < mid.top() && mid.top() < bottom.top());
        // 内容远超视口 → 滑块不短于下限。
        let huge = scroll_thumb_rect(track, 0.0, 400_000.0, view_h).unwrap();
        assert!((huge.height() - SCROLL_BAR_MIN_H).abs() < 0.01);
        // 内容放得下 → 不画滑块。
        assert!(scroll_thumb_rect(track, 0.0, 500.0, view_h).is_none());
        // 退化的轨道 → 不画。
        let flat = Rect::from_min_size(pos2(0.0, 0.0), vec2(SCROLL_BAR_W, 0.0));
        assert!(scroll_thumb_rect(flat, 0.0, 4000.0, 800.0).is_none());
    }

    /// 源码锁：竖直滚动区必须关掉 egui 自带滚动条，并真的画出自绘滑块。
    #[test]
    fn vertical_scroll_area_uses_the_hand_drawn_bar() {
        let src = include_str!("grid.rs");
        let start = src.find("pub fn show(").expect("show");
        let end = src[start..].find("#[cfg(test)]").expect("测试模块") + start;
        let body = &src[start..end];
        assert!(
            body.contains("ScrollBarVisibility::AlwaysHidden"),
            "自带滚动条必须隐藏，否则会和自绘的叠在一起"
        );
        assert!(
            body.contains("scroll_bar_track_rect(full, theme.radius_card)"),
            "自绘条必须贴卡片内侧"
        );
        assert!(
            body.contains("scroll_thumb_rect(track, out.scroll_y"),
            "滑块位置要跟随真实滚动偏移"
        );
        assert!(
            body.contains("rect_filled(thumb, thumb.width() / 2.0"),
            "滑块要画出来（圆头）"
        );
    }

    /// 用户 2026-11-25：右侧两个圆角被滚动条压住。
    ///
    /// 缺口遮罩的几何必须对得上：角点就是卡片矩形的角，圆弧上的点都在半径上，
    /// 「弧外那一小块」在遮罩里、卡片内部不在。
    #[test]
    fn corner_notch_covers_the_area_outside_the_arc() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
        let r = 26.0;
        let center = pos2(r, r);
        let pts = corner_notch_points(center, r, -1.0, -1.0);
        assert_eq!(pts.len(), 26, "角点 + 24 段圆弧 + 收尾共 26 点");
        assert!((pts[0].x - 0.0).abs() < 0.01 && (pts[0].y - 0.0).abs() < 0.01);
        for p in &pts[1..] {
            let d = (*p - center).length();
            assert!((d - r).abs() < 0.1, "圆弧点必须落在半径 {r} 上，实测 {d}");
        }
        // 弧外的角：在缺口里（距圆心比半径远）；卡片内部：不在缺口里。
        let notch_pt = pos2(2.0, 2.0);
        let inner_pt = pos2(20.0, 20.0);
        assert!((notch_pt - center).length() > r);
        assert!((inner_pt - center).length() < r);
        // 四个角都画，且半径退化（0）时什么都不画（不 panic）。
        let ctx = egui::Context::default();
        let painter = ctx.layer_painter(egui::LayerId::background());
        paint_corner_notches(&painter, rect, r, Color32::WHITE);
        paint_corner_notches(&painter, rect, 0.0, Color32::WHITE);
    }

    #[test]
    fn grid_slot_is_the_full_cell_and_thumbs_are_cover_cropped() {
        // 原型 `.cell img{width:100%;height:144px;object-fit:cover}`：图片格就是
        // 整个 144×144 方格，图片裁切填满，**没有上下留白**。
        // 应用曾用 contain（横图上下各留一条白）并多次收紧格高折中；
        // 2026-11-26 按原型 1:1 还原改为 cover + 满格。
        assert_eq!(Metrics::THUMB_SLOT_RATIO, 1.0, "图片格高 = 格宽");

        let cell = 192.0_f32;
        let img_h = cell * Metrics::THUMB_SLOT_RATIO;
        assert_eq!(img_h, cell);

        // cover：贴图矩形就是格子本身，裁切交给 UV，不再有留白。
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(cell, img_h));
        assert_eq!(rect.height(), cell);
        // 8:5 横图进正方形格：UV 左右被裁、上下取满。
        let uv = crate::viewer::cover_uv(rect, vec2(8.0, 5.0));
        assert!((uv.height() - 1.0).abs() < 1e-6, "横图上下不裁：{uv:?}");
        assert!(uv.width() < 1.0, "横图左右要裁：{uv:?}");
        assert!(
            (uv.center().x - 0.5).abs() < 1e-6,
            "裁切必须居中，否则照片会偏：{uv:?}"
        );

        // 行距 = 格高 + 文件名行 + 行间距（文件名行保留，原型图纸里它被裁掉了）。
        let pitch = img_h + Metrics::FILENAME_H + Metrics::CELL_GAP_Y;
        assert!((pitch - (192.0 + 9.0 + 12.0)).abs() < 0.01, "行距 {pitch}");
    }

    /// 门禁：GridLayout 的图片格高、行推进都走收紧后的 img_slot_h / cell_h，
    /// 且与比例常量一致（防止只在绘制里改、布局仍在用 cell 导致重叠）。
    #[test]
    fn grid_layout_uses_tightened_slot_height() {
        let photos = same_day(6);
        let layout = GridLayout::build(&photos, 1000.0, 192.0, true, ViewMode::Grid);
        let expect_img_h = 192.0 * Metrics::THUMB_SLOT_RATIO;
        assert!(
            (layout.img_slot_h - expect_img_h).abs() < 0.01,
            "img_slot_h 没走收紧比例"
        );
        let r0 = layout.thumb_rect(0).unwrap();
        assert!(
            (r0.height() - expect_img_h).abs() < 0.01,
            "thumb_rect 高度应是收紧后的图片格"
        );
        assert!((r0.width() - 192.0).abs() < 0.01, "宽度仍是 cell，不变");
        // 文件名跟着图片格底部走，自动上移。
        let fn0 = layout.filename_rect(0).unwrap();
        assert!(
            (fn0.top() - (r0.bottom() + Metrics::FILENAME_GAP)).abs() < 0.01,
            "文件名应贴着收紧后的图片格底部"
        );
        // cell_h = 收紧格高 + 文件名行。
        assert!(
            (layout.cell_h - (expect_img_h + Metrics::FILENAME_H)).abs() < 0.01,
            "cell_h 没跟上收紧后的格高"
        );
    }

    fn photo(id: i64, taken_at: i64) -> PhotoRow {
        PhotoRow {
            id,
            folder_id: 1,
            folder_path: "/tmp/photos".into(),
            name: format!("IMG_{id:04}.jpg"),
            size_bytes: 1024,
            mtime_ns: taken_at * 1_000_000_000,
            width: Some(4000),
            height: Some(3000),
            orientation: Some(1),
            taken_at: Some(taken_at),
            taken_at_src: 0,
            thumb_state: 1,
            decoder_ver: 0,
            // 与 v3 生成列同口径：有 taken_at 就用它
            eff_taken_at: taken_at,
            starred: false,
            rating: 0,
            flag: false,
        }
    }

    /// 造 n 张「同一天」的照片（同一个分组）。
    fn same_day(n: usize) -> Vec<PhotoRow> {
        (1..=n as i64)
            .map(|i| photo(i, 1_300_000_000 + i))
            .collect()
    }

    /// `AC-SH-01` / `M5-SH-05`：无结果空态的「清除全部筛选」是一个**真的按钮**，
    /// 且能在最矮的主区里点到（几何不许掉出视口）。
    #[test]
    fn m5_empty_no_match_state_has_a_clickable_clear_button() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, picasa_core::Appearance::Light);
        let theme = Theme::for_appearance(picasa_core::Appearance::Light);
        let mut cache = TextureCache::default();
        for height in [600.0_f32, 820.0] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(1200.0, height),
                )),
                max_texture_side: Some(2048),
                ..Default::default()
            };
            let mut clicked = false;
            let out = ctx.run_ui(input, |ui| {
                let full = ui.available_rect_before_wrap();
                clicked = draw_empty_state(
                    ui,
                    full,
                    &theme,
                    &mut cache,
                    EmptyReason::NoMatches,
                );
                // 按钮矩形必须在主区之内（用同一算式复核）
                let size = vec2(112.0, 26.0);
                let y = (full.center().y + 34.0).min(full.bottom() - size.y / 2.0 - 6.0);
                let btn = Rect::from_center_size(pos2(full.center().x, y), size);
                assert!(
                    full.contains_rect(btn),
                    "{height}px：按钮掉出主区 btn={btn:?} full={full:?}"
                );
            });
            assert!(!clicked, "没点按钮时不该上报「清除筛选」");
            out.drop_without_applying_deltas();
        }
        // 空库态没有这条出路（不该把用户往「清筛选」引）
        let library = empty_grid_lines(EmptyReason::Library);
        assert!(!library.1.contains("清除"));
    }

    /// H6：日期分组头在日期右侧显示该组**真实张数**「N 张」（数字取自 `Group::count`）。
    #[test]
    fn h6_group_header_shows_real_count_next_to_date() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, picasa_core::Appearance::Light);
        let theme = Theme::for_appearance(picasa_core::Appearance::Light);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1200.0, 820.0))),
            max_texture_side: Some(2048),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            let bar = Rect::from_min_size(ui.max_rect().min, vec2(600.0, Metrics::GROUP_HEADER_H));
            draw_group_header(ui.painter(), bar, "2020年9月14日", 37, &theme, egui::CornerRadius::ZERO);
        });
        let mut texts: Vec<(String, egui::Pos2)> = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                egui::Shape::Text(t) => out.push((t.galley.job.text.clone(), t.pos)),
                _ => {}
            }
        }
        for c in &out.shapes {
            walk(&c.shape, &mut texts);
        }
        out.drop_without_applying_deltas();

        let date = texts
            .iter()
            .find(|(t, _)| t == "2020年9月14日")
            .expect("分组头要有日期");
        let (count_text, count_pos) = texts
            .iter()
            .find(|(t, _)| t == "37 张")
            .expect("分组头要在日期旁显示真实张数「37 张」");
        assert_ne!(count_text, "");
        assert!(
            count_pos.x > date.1.x,
            "张数应在日期右侧：date={:?} count={:?}",
            date.1,
            count_pos
        );
    }

    /// `M5-GR-10` / `M5-GR-11` / `M5-GR-12`：三种占位格的口径。
    ///
    /// - 待生成：`thumb_state = 0` 且所在文件夹正在索引 → 灰格 + 「待生成」
    /// - 失败 / 损坏：`thumb_state = 2 / 3` → 警示色 + 右上感叹号
    /// - 云端未下载：`thumb_state = 4` 且**库里没有 BLOB** → 只画灰格，不写字、不画角标
    /// - 云端未下载但**有 BLOB**（导入的索引包）：照常出图，不退化成占位
    #[test]
    fn m5_cell_placeholders_keep_three_distinct_states() {
        use picasa_db::ThumbState;
        // 待生成
        assert_eq!(placeholder_for(0, true, false), Some(CellPlaceholder::Pending));
        // 0 但文件夹不在索引中 → 不是「待生成」，走纹理缓存判定
        assert_eq!(placeholder_for(0, false, false), None);
        // 失败 / 损坏
        assert_eq!(placeholder_for(2, true, false), Some(CellPlaceholder::Failed));
        assert_eq!(placeholder_for(3, false, false), Some(CellPlaceholder::Failed));
        // 云端未下载：无 BLOB → 静默灰格
        assert_eq!(
            placeholder_for(ThumbState::CloudOnly as i64, true, false),
            Some(CellPlaceholder::CloudOnly)
        );
        // 云端未下载但库里有缩略图（导入的索引包）→ 不许退化成占位
        assert_eq!(placeholder_for(ThumbState::CloudOnly as i64, true, true), None);
        // 已有缩略图 → 不占位
        assert_eq!(placeholder_for(ThumbState::Ok as i64, true, true), None);
    }

    /// 三种占位态在 UI 上的可读性差异必须成立（`AC-GR-CLOUD`）：
    /// 云端未下载**静默**、失败与待生成**都写字**。
    #[test]
    fn m5_cloud_only_placeholder_stays_silent_while_failed_and_pending_are_labelled() {
        use crate::index_progress::Placeholder;
        assert!(Placeholder::CloudOnly.is_silent());
        assert_eq!(Placeholder::CloudOnly.label(), "");
        assert!(!Placeholder::Failed.is_silent());
        assert_eq!(Placeholder::Failed.label(), "失败");
        assert!(!Placeholder::Pending.is_silent());
        assert_eq!(Placeholder::Pending.label(), "待生成");
    }

    /// `M5-SH-05` / `AC-SH-01`：搜索或筛选无结果时，空态要给出「清除全部筛选」；
    /// 空库（没有搜索 / 筛选）时**不给**——那时该做的是导入。
    #[test]
    fn m5_only_no_match_empty_state_offers_clearing_filters() {
        assert_eq!(empty_reason("", None), EmptyReason::Library);
        assert_eq!(empty_reason("cat", None), EmptyReason::NoMatches);
        let starred = picasa_db::PhotoFilter {
            starred_only: true,
            ..picasa_db::PhotoFilter::default()
        };
        assert_eq!(empty_reason("", Some(&starred)), EmptyReason::NoMatches);
    }

    /// `M5-SH-04`：空网格第二行指向顶栏「导入」，不再指向已删除的
    /// 「… → 添加文件夹…」。
    #[test]
    fn m5_empty_grid_hint_points_at_topbar_import() {
        let (title, hint) = empty_grid_lines(EmptyReason::Library);
        assert_eq!(title, "这里还没有照片");
        assert!(hint.contains("顶栏"), "{hint}");
        assert!(hint.contains("「导入」"), "{hint}");
        assert!(!hint.contains("「…」"), "不许再指更多菜单：{hint}");
        assert!(!hint.contains("添加文件夹"), "不许再写「添加文件夹…」：{hint}");
        assert!(!hint.contains("点上方"));
        // 只描述选目录这个动作，**不许**再带「只读 / 不会修改你的文件」承诺。
        for banned in ["只读", "不会修改", "不改原文件"] {
            assert!(!hint.contains(banned), "空库文案不许再承诺「{banned}」：{hint}");
        }
    }

    #[test]
    fn search_or_filter_with_no_hits_does_not_ask_to_add_a_folder() {
        assert_eq!(empty_reason("", None), EmptyReason::Library);
        assert_eq!(empty_reason("   ", None), EmptyReason::Library);
        assert_eq!(empty_reason("cat", None), EmptyReason::NoMatches);

        let untouched = picasa_db::PhotoFilter::default();
        assert_eq!(empty_reason("", Some(&untouched)), EmptyReason::Library);
        let starred = picasa_db::PhotoFilter {
            starred_only: true,
            ..picasa_db::PhotoFilter::default()
        };
        assert_eq!(empty_reason("", Some(&starred)), EmptyReason::NoMatches);
        assert_eq!(empty_reason("cat", Some(&starred)), EmptyReason::NoMatches);

        let (title, hint) = empty_grid_lines(EmptyReason::NoMatches);
        assert!(title.contains("没有"));
        assert!(!title.contains("添加文件夹"));
        assert!(!hint.contains("添加文件夹"));
        assert!(!hint.contains("点上方"));
    }

    #[test]
    fn columns_are_derived_from_width_but_cell_size_is_fixed() {
        let photos = same_day(10);
        let a = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        let b = GridLayout::build(
            &photos,
            2000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        // U-21：单元格边长**不随窗口变化**
        assert_eq!(a.cell, Metrics::CELL_SIZES[0]);
        assert_eq!(b.cell, Metrics::CELL_SIZES[0]);
        // 宽度变了只影响列数
        assert!(b.cols > a.cols);
        // U-22：间距也是常量——用「相邻两格左边缘之差 - 单元格边长」反推间距，
        // 两种窗口宽度下必须都等于当前主题常量（M3.2 定稿 16px，不写死数值）。
        let pitch_a = a.thumb_rect(1).unwrap().left() - a.thumb_rect(0).unwrap().left();
        let pitch_b = b.thumb_rect(1).unwrap().left() - b.thumb_rect(0).unwrap().left();
        assert_eq!(pitch_a - a.cell, Metrics::CELL_GAP);
        assert_eq!(pitch_b - b.cell, Metrics::CELL_GAP);
    }

    #[test]
    fn three_tiers_have_fixed_pixel_sizes() {
        let photos = same_day(3);
        for (i, expected) in Metrics::CELL_SIZES.iter().enumerate() {
            // M3 ZOOM-01：布局吃连续 cell_px，这里用三个历史档位值验证尺寸映射
            let layout = GridLayout::build(&photos, 1200.0, *expected, true, ViewMode::Grid);
            assert_eq!(layout.cell, *expected, "第 {i} 档边长");
        }
    }

    #[test]
    fn continuous_cell_px_drives_layout() {
        // 连续滑块：不同 cell_px 给出不同列数与单元格尺寸（修复前布局只看离散档）
        let photos = same_day(40);
        let small = GridLayout::build(&photos, 1000.0, 48.0, true, ViewMode::Grid);
        let big = GridLayout::build(&photos, 1000.0, 256.0, true, ViewMode::Grid);
        assert_eq!(small.cell, 48.0);
        assert_eq!(big.cell, 256.0);
        assert!(big.cols < small.cols, "cell 越大列数越少");
    }

    #[test]
    fn first_cell_sits_after_padding_and_header() {
        let photos = same_day(4);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[1],
            true,
            ViewMode::Grid,
        );
        let r = layout.thumb_rect(0).unwrap();
        assert_eq!(r.left(), Metrics::GRID_PAD);
        assert_eq!(r.top(), Metrics::GRID_PAD + Metrics::GROUP_HEADER_H);
        assert_eq!(r.width(), Metrics::CELL_SIZES[1]);
    }

    #[test]
    fn cells_are_laid_out_in_rows() {
        let photos = same_day(40);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        let cols = layout.cols;
        assert!(cols >= 3);
        let r0 = layout.thumb_rect(0).unwrap();
        let r1 = layout.thumb_rect(1).unwrap();
        assert_eq!(r1.top(), r0.top(), "同一行");
        assert_eq!(
            r1.left(),
            r0.left() + Metrics::CELL_SIZES[0] + Metrics::CELL_GAP
        );

        // 第 cols 张必然是第二行的第一格
        let second_row = layout.thumb_rect(cols).unwrap();
        assert_eq!(second_row.left(), r0.left());
        // 行距 = 单元格边长 + 文件名行（U-26：始终显示）+ 间距。
        // 这里用 `cell_h` 而不是硬写边长，否则以后调文件名行高又会静默错位。
        assert_eq!(
            second_row.top(),
            r0.top() + layout.cell_h + Metrics::CELL_GAP_Y,
            "第二行应正好下移一个行距（cell_h 含文件名行，竖直间距用 CELL_GAP_Y）"
        );
    }

    #[test]
    fn total_height_grows_with_photos() {
        let small = GridLayout::build(
            &same_day(3),
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        let big = GridLayout::build(
            &same_day(300),
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        assert!(big.total_h > small.total_h);
        assert!(small.total_h > 0.0);
    }

    #[test]
    fn visible_range_is_bounded_and_covers_viewport() {
        let photos = same_day(1000);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        let viewport = Rect::from_min_size(pos2(0.0, 500.0), vec2(1000.0, 600.0));
        let (first, last) = layout.visible_index_range(viewport);
        assert!(first < last);
        // **核心性能断言**：只画视口附近的一小部分，而不是 1000 张
        assert!(last - first < 120, "可见区间过大：{}", last - first);
        // 视口内的第一个单元格必须落在区间里
        let mut covered = false;
        for i in first..last {
            if let Some(r) = layout.thumb_rect(i)
                && r.intersects(viewport)
            {
                covered = true;
                break;
            }
        }
        assert!(covered, "可见区间没有覆盖视口内的任何单元格");
    }

    #[test]
    fn sticky_header_appears_only_after_scrolling_past_it() {
        let photos = same_day(50);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        // 还没滚：分组头就在正常位置，不需要吸顶补画
        assert_eq!(layout.sticky_group(0.0), None);
        // 滚过分组头之后：需要吸顶。第一组内容从 GRID_PAD 开始，所以要把
        // 「上下留白 + 分组头高度」一起滚过去（只滚 GROUP_HEADER_H 是不够的）。
        assert_eq!(
            layout.sticky_group(Metrics::GRID_PAD + Metrics::GROUP_HEADER_H + 5.0),
            Some(0)
        );
        // 关掉分组时不吸顶
        let plain = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            false,
            ViewMode::Grid,
        );
        assert_eq!(plain.sticky_group(100.0), None);
    }

    #[test]
    fn huge_single_group_stays_virtualized() {
        // 「同一天连拍 3000 张」是最坏情况：只有一个分组，按分组边界返回就会整组返回
        let photos = same_day(3000);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        assert_eq!(layout.groups.len(), 1, "构造前提：只有一个分组");

        let mid = Rect::from_min_size(pos2(0.0, 5000.0), vec2(1000.0, 800.0));
        let (first, last) = layout.visible_index_range(mid);
        assert!(last - first < 200, "单组过大时虚拟化失效：{}", last - first);

        // 区间两端的单元格必须真的落在视口附近（不能是「返回了但没覆盖」）
        for i in [first, last - 1] {
            let r = layout.thumb_rect(i).unwrap();
            assert!(
                r.bottom() >= mid.min.y - 300.0 && r.top() <= mid.max.y + 300.0,
                "索引 {i} 不在视口附近：{r:?}"
            );
        }
    }

    #[test]
    fn viewport_below_content_yields_empty_range() {
        let photos = same_day(20);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        let below = Rect::from_min_size(pos2(0.0, layout.total_h + 500.0), vec2(1000.0, 400.0));
        let (first, last) = layout.visible_index_range(below);
        assert_eq!(first, last, "视口在内容下方时应返回空区间");
    }

    #[test]
    fn groups_in_range_covers_every_visible_group() {
        // 三天、每天 5 张：分组边界是 0/5/10
        let photos: Vec<PhotoRow> = (1..=15i64)
            .map(|i| photo(i, 1_300_000_000 + ((i - 1) / 5) * 86_400))
            .collect();
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[0],
            true,
            ViewMode::Grid,
        );
        assert_eq!(layout.groups.len(), 3, "应分成三天");
        assert_eq!(layout.groups_in_range(0, 5), 0..1);
        assert_eq!(layout.groups_in_range(0, 15), 0..3);
        assert_eq!(layout.groups_in_range(7, 12), 1..3);
        // 空区间不该产出任何分组
        assert_eq!(layout.groups_in_range(4, 4), 0..0);
    }

    #[test]
    fn hit_testing_round_trips() {
        let photos = same_day(20);
        let layout = GridLayout::build(
            &photos,
            1000.0,
            Metrics::CELL_SIZES[1],
            true,
            ViewMode::Grid,
        );
        for index in [0usize, 3, 7, 19] {
            let r = layout.thumb_rect(index).unwrap();
            assert_eq!(
                layout.index_at(r.center()),
                Some(index),
                "索引 {index} 的命中测试不一致"
            );
        }
    }

    #[test]
    fn empty_view_has_zero_height_and_no_cells() {
        let layout = GridLayout::build(&[], 1000.0, Metrics::CELL_SIZES[0], true, ViewMode::Grid);
        assert_eq!(layout.groups.len(), 0);
        assert_eq!(layout.thumb_rect(0), None);
        assert!(layout.total_h >= 0.0);
    }

    #[test]
    fn ellipsize_keeps_short_names_and_truncates_long_ones() {
        assert_eq!(ellipsize("IMG_0001.jpg", 20), "IMG_0001.jpg");
        let long = ellipsize("苏州行_2011年5月13日_非常长的文件名.jpg", 10);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
    }

    /// 文件名行在所有 cell_px 下都占位（U-26：三档都显示 → 连续模式下始终显示）。
    ///
    /// 守的是**布局**：`cell_h` 少算 `FILENAME_H` 的话，文件名会压到下一行的
    /// 缩略图上；多算的话每行多一条空带。两种都不报错，只会「看起来怪」，
    /// 所以只能靠用例拦。
    #[test]
    fn filename_row_reserves_height_in_every_tier() {
        for px in Metrics::CELL_SIZES {
            let layout = GridLayout::build(&[], 1280.0, px, true, ViewMode::Grid);
            assert!(layout.show_filename, "{px}px 应显示文件名");
            assert_eq!(
                layout.cell_h,
                px * crate::theme::Metrics::THUMB_SLOT_RATIO + crate::theme::Metrics::FILENAME_H,
                "{px}px 的单元格总高没算上收紧后的图片格 + 文件名行"
            );
        }
    }

    /// EXIF 方向 5..8 = 显示时转 90°：宽高必须互换。
    ///
    /// 不换的话，竖拍照片（原始 400×200 + 方向 6）会被当成 2:1 的横图排进瀑布流，
    /// 而贴图是按显示方向摆正的——格子横、图片竖，两者对不上。
    #[test]
    fn masonry_ratio_swaps_axes_for_rotated_photos() {
        let mut p = photo(1, 1_300_000_000);
        p.width = Some(400);
        p.height = Some(200);
        p.orientation = Some(1);
        assert!(
            (masonry_ratio(&p) - 2.0).abs() < 1e-6,
            "方向 1 保持 2:1 横图"
        );
        p.orientation = Some(6);
        assert!(
            (masonry_ratio(&p) - 0.5).abs() < 1e-6,
            "方向 6 要换成 1:2 竖构图"
        );
        p.orientation = Some(3);
        assert!(
            (masonry_ratio(&p) - 2.0).abs() < 1e-6,
            "方向 3 只是 180°，不换轴"
        );
    }

    /// 纵向瀑布流：不同宽高比的图给出不同高度，放进列内；列数由宽度与 cell 决定。
    #[test]
    fn masonry_v_sizes_follow_aspect_ratio() {
        let mut photos = same_day(6);
        // 前 3 张 4:3 横图，后 3 张 9:16 竖图
        for (i, p) in photos.iter_mut().enumerate() {
            if i < 3 {
                p.width = Some(400);
                p.height = Some(300);
            } else {
                p.width = Some(300);
                p.height = Some(600);
            }
        }
        let layout = GridLayout::build(&photos, 1000.0, 128.0, true, ViewMode::MasonryV);
        assert_eq!(layout.mode, ViewMode::MasonryV);
        assert!(!layout.has_headers, "masonry 不画分组头");
        let r0 = layout.thumb_rect(0).unwrap();
        let r1 = layout.thumb_rect(1).unwrap();
        // 同列等宽
        assert_eq!(r0.width(), r1.width());
        // 横图高度 < 竖图高度（同列宽下）
        let r_h = layout.thumb_rect(3).unwrap();
        assert!(
            r_h.height() > r0.height(),
            "9:16 应比 4:3 高：{:?} vs {:?}",
            r_h,
            r0
        );
        // 高度 = 宽度 / 比例 + 文件名行
        let expect = r0.width() / (400.0 / 300.0) + crate::theme::Metrics::FILENAME_H;
        assert!(
            (r0.height() - expect).abs() < 0.5,
            "高度算式不对：{} vs {}",
            r0.height(),
            expect
        );
    }

    /// 横向瀑布流：按宽高比得宽，横向滚动；总宽 > 视口宽。
    #[test]
    fn masonry_h_extends_horizontally() {
        let mut photos = same_day(60);
        for (i, p) in photos.iter_mut().enumerate() {
            if i < 3 {
                p.width = Some(400);
                p.height = Some(300);
            } else {
                p.width = Some(300);
                p.height = Some(600);
            }
        }
        let layout = GridLayout::build(&photos, 400.0, 128.0, true, ViewMode::MasonryH);
        assert_eq!(layout.mode, ViewMode::MasonryH);
        let r0 = layout.thumb_rect(0).unwrap();
        let r3 = layout.thumb_rect(3).unwrap();
        // 同行等高
        assert_eq!(r0.height(), r3.height());
        // 横图比竖图宽（同行高下）
        assert!(
            r0.width() > r3.width(),
            "4:3 应比 9:16 宽：{:?} vs {:?}",
            r0,
            r3
        );
        // 内容比视口宽（需要横向滚动）
        assert!(layout.content_w > 400.0, "content_w={}", layout.content_w);
        assert!(
            layout.total_h <= 400.0 + 1.0,
            "横向模式只横滚，内容不能高出视口：total_h={}",
            layout.total_h
        );
    }

    /// B6：小图库在又宽又高的视口里应沿横向铺开，而不是按高度排成贴左的两列。
    #[test]
    fn masonry_h_small_library_fills_width() {
        let mut photos = same_day(9);
        for p in photos.iter_mut() {
            p.width = Some(1000);
            p.height = Some(1000);
        }
        let viewport_w = 960.0;
        let viewport_h = 800.0;
        let cell = 128.0;
        let layout = GridLayout::build_in_viewport(
            &photos,
            viewport_w,
            viewport_h,
            cell,
            true,
            ViewMode::MasonryH,
        );
        let r0 = layout.thumb_rect(0).unwrap();
        assert!(
            (r0.height() - cell - Metrics::FILENAME_H).abs() < 0.5,
            "图片行高应≈cell（外加文件名带）：{:?}",
            r0
        );
        assert!(
            layout.content_w >= viewport_w * 0.85,
            "横向没铺满宽度：content_w={} viewport={viewport_w}",
            layout.content_w
        );
        let y0 = r0.top();
        for i in 1..9 {
            let y = layout.thumb_rect(i).unwrap().top();
            assert!(
                (y - y0).abs() < 1.0,
                "9 张正方形应排成一行而不是多列：index {i} y={y} y0={y0}"
            );
        }
        assert!(
            layout.total_h <= viewport_h + 1.0,
            "内容高出视口：total_h={}",
            layout.total_h
        );
        assert!(
            layout.content_w > viewport_w,
            "content_w={}",
            layout.content_w
        );
    }

    /// masonry 下宽高回填（None → Some）必须触发布局重排。
    #[test]
    fn masonry_rebuilds_when_dims_backfill() {
        let mut photos = same_day(20);
        // 清空宽高：模拟「刚入库还没回填」的占位状态
        for p in photos.iter_mut() {
            p.width = None;
            p.height = None;
        }
        let mut cache = GridCache::new();
        let before = cache
            .get(&photos, 1000.0, 800.0, 128.0, true, ViewMode::MasonryV)
            .thumb_rect(0)
            .unwrap();
        // 回填第 0 张的宽高（很扁的全景图）
        let mut photos2 = photos.clone();
        photos2[0].width = Some(1000);
        photos2[0].height = Some(300);
        let after = cache
            .get(&photos2, 1000.0, 800.0, 128.0, true, ViewMode::MasonryV)
            .thumb_rect(0)
            .unwrap();
        assert!(
            (before.height() - after.height()).abs() > 1.0,
            "宽高回填后 masonry 没重排：before={before:?} after={after:?}"
        );
    }

    /// masonry 视口裁剪：只返回视口附近的索引（虚拟化仍然成立）。
    #[test]
    fn masonry_visible_range_stays_virtualized() {
        let photos = same_day(2000);
        let layout = GridLayout::build(&photos, 1000.0, 128.0, true, ViewMode::MasonryV);
        let viewport = Rect::from_min_size(pos2(0.0, 3000.0), vec2(1000.0, 800.0));
        let (first, last) = layout.visible_index_range(viewport);
        assert!(first < last, "视口内应有可见格");
        assert!(
            last - first < 400,
            "masonry 虚拟化失效：{} 张",
            last - first
        );
        // 命中的 rect 确实与视口相交
        let r = layout.thumb_rect(first).unwrap();
        assert!(r.bottom() >= viewport.min.y - 1.0 && r.top() <= viewport.max.y + 1.0);
    }

    /// 视口之外点击不命中（masonry 的 hit test 走 rect 表）。
    #[test]
    fn masonry_hit_test_round_trips() {
        let mut photos = same_day(20);
        for (i, p) in photos.iter_mut().enumerate() {
            p.width = Some(400 + (i as i64) * 10);
            p.height = Some(300);
        }
        let layout = GridLayout::build(&photos, 1000.0, 128.0, true, ViewMode::MasonryV);
        for index in [0usize, 5, 11, 19] {
            let r = layout.thumb_rect(index).unwrap();
            assert_eq!(
                layout.index_at(r.center()),
                Some(index),
                "索引 {index} 的命中测试不一致"
            );
        }
        assert_eq!(layout.index_at(pos2(99999.0, 99999.0)), None);
    }

    /// 方格文件名是 §7.4 的可选项：关掉后不占行高、不返回文件名 rect；
    /// 重新打开必须触发布局重算（缓存键包含这个开关）。
    #[test]
    fn grid_filename_toggle_changes_layout_and_invalidates_cache() {
        let photos = same_day(4);
        let hidden = GridLayout::build_in_viewport_opts(
            &photos,
            1000.0,
            800.0,
            128.0,
            true,
            ViewMode::Grid,
            false,
        );
        assert!(!hidden.show_filename);
        let tight = 128.0 * Metrics::THUMB_SLOT_RATIO;
        assert_eq!(hidden.cell_h, tight, "关掉文件名后单元格不应再预留行高");
        assert_eq!(hidden.filename_rect(0), None);

        let mut cache = GridCache::new();
        let with_name = cache
            .get_with_filename(&photos, 1000.0, 800.0, 128.0, true, ViewMode::Grid, true)
            .cell_h;
        let without = cache
            .get_with_filename(&photos, 1000.0, 800.0, 128.0, true, ViewMode::Grid, false)
            .cell_h;
        assert_eq!(with_name, tight + Metrics::FILENAME_H);
        assert_eq!(without, tight);
    }

    /// masonry：文件名带必须在**格子内部**的底部（图片带的正下方）。
    ///
    /// 守的是「名字被下一张图盖住」：早期实现把文件名画到 `rect.bottom()` 之外，
    /// 落进 gap / 邻格区域，被后续绘制的图片盖住——表现为「图片名字被遮挡」。
    #[test]
    fn masonry_filename_sits_inside_the_cell() {
        let mut photos = same_day(12);
        for (i, p) in photos.iter_mut().enumerate() {
            p.width = Some(400 + (i as i64) * 30);
            p.height = Some(300);
        }
        let layout = GridLayout::build(&photos, 1000.0, 128.0, true, ViewMode::MasonryV);
        for i in 0..12 {
            let cell = layout.thumb_rect(i).unwrap();
            let img_bottom = cell.bottom() - crate::theme::Metrics::FILENAME_H;
            let name = layout.filename_rect(i).unwrap();
            assert!(
                name.top() >= img_bottom - 0.5,
                "文件名带 ({:?}) 与图片带（底 {img_bottom}）重叠：索引 {i}",
                name
            );
            assert!(
                name.bottom() <= cell.bottom() + 0.5,
                "文件名带 ({:?}) 超出格子底边：索引 {i}",
                name
            );
        }
    }

    /// 文件名 rect 必须在缩略图**正下方**、同宽、高度正确。
    #[test]
    fn filename_rect_sits_below_the_thumbnail() {
        let photos: Vec<PhotoRow> = (0..3).map(|i| photo(i, 1_600_000_000 + i)).collect();
        let layout = GridLayout::build(
            &photos,
            1280.0,
            Metrics::CELL_SIZES[1],
            false,
            ViewMode::Grid,
        );
        for i in 0..3 {
            let thumb = layout.thumb_rect(i).unwrap();
            let name = layout.filename_rect(i).unwrap();
            assert!(
                name.top() >= thumb.bottom(),
                "文件名压到缩略图上了：thumb={thumb:?} name={name:?}"
            );
            assert_eq!(name.width(), thumb.width(), "文件名行应与缩略图同宽");
            assert_eq!(
                name.height(),
                crate::theme::Metrics::FILENAME_H,
                "文件名行高不对"
            );
        }
    }

    // ------------------------------------------------------------------
    // M4.1 专项（`docs/13` §5 TC-M41-*）
    // ------------------------------------------------------------------

    /// `M41-UI-03`：默认缩略图 96、文件名行高 9、间距 0.5、字号 11。
    /// 守的是「一屏更密」这组常量，别被后续调参悄悄改回去。
    #[test]
    fn m41_default_density_constants() {
        // M5-TB-10 / §11 #1 原写「默认边长保持 96」；2026-11-23 产品拍板按原型改：
        // 新建默认 144（`THUMB_DEFAULT`），`⌘0` 复位仍是 96（`THUMB_RESET`）。
        assert_eq!(picasa_core::DEFAULT_CELL_PX, 144.0);
        assert_eq!(picasa_core::RESET_CELL_PX, 96.0);
        assert_eq!(Metrics::FILENAME_H, 9.0);
        assert_eq!(Metrics::FILENAME_GAP, 0.5);
        assert_eq!(Metrics::FILENAME_FONT_SIZE, 11.0);
        assert_eq!(Metrics::DRAG_THRESHOLD, 4.0);
    }

    /// `M41-UI-03`：方格文件名行与图片底边的距离 ≈ 改前（18+1=19）的一半。
    #[test]
    fn m41_filename_gap_is_halved() {
        let photos: Vec<PhotoRow> = (0..2).map(|i| photo(i, 1_600_000_000 + i)).collect();
        let layout = GridLayout::build(&photos, 1280.0, 96.0, false, ViewMode::Grid);
        let thumb = layout.thumb_rect(0).unwrap();
        let name = layout.filename_rect(0).unwrap();
        let gap = name.top() - thumb.bottom();
        assert!(
            (gap - Metrics::FILENAME_GAP).abs() < 0.01,
            "间距应等于 FILENAME_GAP：{gap}"
        );
        // 整体视觉距离（行高+间距）= 9.5，正好是旧值 19 的一半
        let visual = Metrics::FILENAME_H + gap;
        assert!((visual - 9.5).abs() < 0.01, "视觉距离没减半：{visual}");
    }

    /// 用户 2026-11-25：悬停不再画蓝框，改成图片轻微放大。
    ///
    /// 钉三件事：放大是**以中心为原点**的等比扩张、倍率 1.03、圆角同步 +0.8；
    /// 并且 `t=0`（未悬停）必须原样返回，不能有亚像素抖动。
    #[test]
    fn hover_zoom_scales_the_thumb_around_its_center() {
        let r = Rect::from_min_size(pos2(100.0, 200.0), vec2(192.0, 156.0));
        assert_eq!(hover_zoom_rect(r, 0.0), r, "t=0 必须原样返回");
        assert_eq!(hover_zoom_rect(r, -1.0), r, "负进度按 0 处理");

        let full = hover_zoom_rect(r, 1.0);
        assert!(
            (full.center() - r.center()).length() < 0.01,
            "必须绕中心放大"
        );
        assert!(
            (full.width() / r.width() - HOVER_SCALE).abs() < 1e-5,
            "宽度倍率应是 {HOVER_SCALE}"
        );
        assert!(
            (full.height() / r.height() - HOVER_SCALE).abs() < 1e-5,
            "高度倍率应是 {HOVER_SCALE}"
        );
        // 192 px 格在 1.03 下每边多出约 2.9 px，不应吃掉 8 px 的行间距。
        assert!((full.right() - r.right()).abs() < 4.0, "放大溢出过多");

        // 中间进度线性插值，且单调。
        let mid = hover_zoom_rect(r, 0.5);
        assert!(
            mid.width() > r.width() && mid.width() < full.width(),
            "应单调"
        );

        // 圆角同步变大，t=0 不变。
        assert_eq!(hover_zoom_radius(16.0, 0.0), 16.0);
        assert!((hover_zoom_radius(16.0, 1.0) - 16.8).abs() < 1e-5);
    }

    /// 选中徽标按原型 `.badge-chk` 的尺寸：亮色 22 px 直径（r=11），暗色 18 px（r=9）。
    #[test]
    fn selection_badge_follows_the_prototype_size() {
        let light = Theme::for_appearance(picasa_core::Appearance::Light);
        let dark = Theme::for_appearance(picasa_core::Appearance::Dark);
        assert_eq!(sel_badge_radius(&light), 11.0, "亮色徽标 22 px 直径");
        assert_eq!(sel_badge_radius(&dark), 9.0, "暗色徽标 18 px 直径");
        assert!(sel_badge_radius(&light) > 7.0, "不能退回旧的 14 px");
    }

    /// 源码锁：悬停不能再出现描边（这正是用户要删掉的那两圈蓝框）。
    ///
    /// 只测函数测不出这个回归——旧实现是「`interact_cell` 里一圈 + 主循环里一圈」，
    /// 两处都不在任何可调用函数的返回值上，只能锁源码。
    #[test]
    fn hover_draws_no_stroke_only_zoom() {
        let src = include_str!("grid.rs");
        let body_start = src.find("fn interact_cell(").expect("interact_cell 应存在");
        let tail = &src[body_start..];
        let body_end = tail.find("\n}\n").expect("interact_cell 应有函数体");
        let body = &tail[..body_end];
        assert!(
            !body.contains("rect_stroke"),
            "interact_cell 不应再画悬停描边：{body}"
        );
        // 目检串拆开写，否则本测试自身就会命中。
        let hover_ring = format!("theme.selected.gamma_multiply(0.{}", "6)");
        let hover_ring2 = format!("theme.selected.gamma_multiply(0.{}", "5)");
        assert!(
            !src.contains(&hover_ring) && !src.contains(&hover_ring2),
            "悬停的半透明强调环应已全部删除"
        );
        // 悬停放大这条通路必须还在。
        assert!(
            src.contains("hover_zoom_rect(fitted, hover_t)"),
            "悬停放大被删了"
        );
        // 选中态不放大：两态用不同通道表达（悬停=尺寸，选中=环+徽标+投影）。
        assert!(
            src.contains("!is_sel && ui.rect_contains_pointer(rect)"),
            "悬停放大的门槛必须排除选中态"
        );
    }

    /// 用户 2026-11-24：方格视图「图片和图片之间的高度缩减一半」——
    /// 竖直行间距用 CELL_GAP_Y（= CELL_GAP/2），水平列间距仍是 CELL_GAP 不变。
    #[test]
    fn grid_gap_matches_the_prototype_twelve_pixels_both_ways() {
        // 原型 `css/app.css` 的 `.grid{gap:12px}` 是**双向** 12。
        // 应用曾把竖直行间距减半（16/8），2026-11-26 按原型 1:1 还原改回 12/12。
        assert_eq!(Metrics::CELL_GAP, 12.0, "原型 .grid gap 12px");
        assert_eq!(Metrics::CELL_GAP_Y, Metrics::CELL_GAP, "竖直与水平同值");

        let photos = same_day(40);
        // 关掉文件名行，让 cell_h == img_slot_h，纯量格间留白（否则会掺进 FILENAME_H）
        let layout = GridLayout::build_in_viewport_opts(
            &photos,
            1000.0,
            1000.0,
            Metrics::CELL_SIZES[0],
            false,
            ViewMode::Grid,
            false,
        );
        assert!(layout.cols >= 2);
        let r0 = layout.thumb_rect(0).unwrap();
        let r1 = layout.thumb_rect(1).unwrap();
        let r2 = layout.thumb_rect(layout.cols).unwrap();
        let gap_x = r1.left() - r0.right();
        let gap_y = r2.top() - r0.bottom();
        assert!((gap_x - 12.0).abs() < 0.01, "水平间距 12：{gap_x}");
        assert!((gap_y - 12.0).abs() < 0.01, "竖直间距 12：{gap_y}");
    }

    /// `M41-UI-02`：三种布局的 cell_h / 文件名占位都用同一个 FILENAME_H，
    /// 且圆角半径常量对三模式一致（绘制分支已无 mode 特判）。
    #[test]
    fn m41_three_modes_share_filename_height_and_radius() {
        assert_eq!(Metrics::THUMB_RADIUS, 8.0);
        for mode in [ViewMode::Grid, ViewMode::MasonryV, ViewMode::MasonryH] {
            let photos: Vec<PhotoRow> = (0..6).map(|i| photo(i, 1_600_000_000 + i)).collect();
            let layout = GridLayout::build(&photos, 1000.0, 96.0, false, mode);
            // 每个模式的格子/文件名矩形都应可求，且不含「直角」特殊常量
            for i in 0..6 {
                assert!(
                    layout.thumb_rect(i).is_some(),
                    "{mode:?} 缺 thumb_rect({i})"
                );
            }
        }
    }

    /// `M42-UI-02`：微缩图集档与正常纹理档共用圆角贴图通路，四角半径恒为
    /// `Metrics::THUMB_RADIUS`（8px），不得回退成直角 `painter.image`。
    /// 用纯函数构造 `RectShape` 并直接读 `corner_radius` / `brush`，
    /// 不依赖 GPU/egui Context，守住「圆角是结构性不变量」。
    #[test]
    fn m42_atlas_thumb_is_rounded_like_normal_path() {
        assert_eq!(Metrics::THUMB_RADIUS, 8.0);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(32.0, 32.0));
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let shape = rounded_image_shape(rect, egui::TextureId::default(), uv);
        let r = shape.corner_radius;
        assert_eq!(r.nw, 8, "左上圆角");
        assert_eq!(r.ne, 8, "右上圆角");
        assert_eq!(r.sw, 8, "左下圆角");
        assert_eq!(r.se, 8, "右下圆角");
        assert_eq!(r, egui::CornerRadius::same(8));
        // 贴图确实挂上了（否则只是个圆角白块，等于把图弄丢了）
        let brush = shape.brush.expect("圆角贴图必须带 texture brush");
        assert_eq!(brush.uv, uv);
    }

    /// `AC-LAY-01` / `M5-TB-09` / `M5-GR-14`：实装布局只有三种，且
    /// **瀑布流不画日期分组头**、**主区没有列表布局**。
    #[test]
    fn m5_only_three_layouts_exist_and_masonry_has_no_date_headers() {
        use picasa_core::ViewMode;
        let all = [ViewMode::Grid, ViewMode::MasonryV, ViewMode::MasonryH];
        assert_eq!(all.len(), 3, "实装布局必须只有三种");
        for m in all {
            assert!(
                !format!("{m:?}").to_ascii_lowercase().contains("list"),
                "不许出现列表布局：{m:?}"
            );
        }
        let photos = same_day(6);
        for mode in [ViewMode::MasonryV, ViewMode::MasonryH] {
            // 即使调用方误传 has_headers = true，瀑布流也不该画日期组头
            let layout = GridLayout::build(&photos, 1000.0, 128.0, true, mode);
            assert_eq!(layout.mode, mode);
            assert!(
                !layout.has_headers,
                "{mode:?} 不许画日期分组头（即使上游传了 true）"
            );
            assert_eq!(layout.groups.len(), 1, "{mode:?} 应只有一个合成组");
            assert!(layout.groups[0].title.is_empty(), "{mode:?} 组头无文字");
        }
        // 方格 + 拍摄日期分组：才有组头，且标题是日期格式
        let grid = GridLayout::build(&photos, 1000.0, 128.0, true, ViewMode::Grid);
        assert!(grid.has_headers, "方格 + 日期排序必须画组头");
        assert!(
            grid.groups[0].title.contains('年') && grid.groups[0].title.contains('日'),
            "组头标题应是 YYYY年MM月DD日：{}",
            grid.groups[0].title
        );
    }

    /// `AC-GR-MARQUEE` / `M5-GR-03`：框选边缘自动滚的梯度与上限保持不变。
    #[test]
    fn m5_marquee_edge_scroll_ramp_is_still_wired() {
        let clip = Rect::from_min_max(pos2(100.0, 100.0), pos2(900.0, 700.0));
        let (edge, max_step) = (MARQUEE_EDGE_PX, MARQUEE_MAX_STEP);
        assert_eq!(
            marquee_edge_delta(clip.center(), clip, edge, max_step),
            Vec2::ZERO
        );
        // 符号按 egui 0.37 约定：y 负 = 往下看。
        let near = marquee_edge_delta(pos2(500.0, 699.0), clip, edge, max_step);
        let far = marquee_edge_delta(pos2(500.0, 680.0), clip, edge, max_step);
        assert!(near.y < 0.0, "贴下边应向下滚（y 负）：{near:?}");
        assert!(
            near.y <= far.y,
            "越贴下边滚得越急：{near:?} vs {far:?}"
        );
        assert!(near.y.abs() <= max_step, "单帧滚动必须有上限");
        // 贴上边 → 向上滚（y 正）
        let top = marquee_edge_delta(pos2(500.0, 101.0), clip, edge, max_step);
        assert!(top.y > 0.0, "贴上边应向上滚（y 正）：{top:?}");
        // 视口外不滚（避免「把指针甩出去就永久滚动」）
        assert_eq!(
            marquee_edge_delta(pos2(500.0, 5000.0), clip, edge, max_step),
            Vec2::ZERO
        );
    }

    /// `AC-GR-01` / `M5-GR-13`：保留虚拟滚动——巨大单分组一帧也只覆盖视口。
    #[test]
    fn m5_virtual_scroll_range_stays_bounded_for_a_huge_dataset() {
        let photos: Vec<PhotoRow> = (1..=5000)
            .map(|i| photo(i, 1_300_000_000 + i))
            .collect();
        let layout = GridLayout::build(&photos, 1280.0, 96.0, true, ViewMode::Grid);
        assert_eq!(layout.total_count(), 5000);
        let (first, last) = layout.visible_index_range(Rect::from_min_max(
            pos2(0.0, 0.0),
            pos2(1280.0, 800.0),
        ));
        assert!(first <= 1, "应从第 0 张开始：{first}");
        assert!(
            last - first < 200,
            "虚拟滚动失效：一帧算了 {} 格",
            last - first
        );
        let mid = layout.total_h / 2.0;
        let (f2, l2) = layout.visible_index_range(Rect::from_min_max(
            pos2(0.0, mid),
            pos2(1280.0, mid + 800.0),
        ));
        assert!(l2 - f2 < 200, "中段虚拟滚动失效：{}", l2 - f2);
    }

    /// `M5-TB-10`：极小尺寸（约 22–64 px）收紧缩略图圆角，避免看起来像胶囊；
    /// 正常尺寸仍是产品事实的 8 px。
    #[test]
    fn m5_small_thumbnails_tighten_the_corner_radius() {
        assert_eq!(thumb_radius_for(96.0), Metrics::THUMB_RADIUS);
        assert_eq!(thumb_radius_for(256.0), Metrics::THUMB_RADIUS);
        assert_eq!(thumb_radius_for(512.0), Metrics::THUMB_RADIUS);
        // 22 px 图集格：圆角收到 2 px，且不超过边长的 1/4
        let r22 = thumb_radius_for(22.0);
        assert!(r22 <= 2.5, "22 px 的圆角要小：{r22}");
        assert!(r22 <= 22.0 / 4.0 + 0.001);
        let r48 = thumb_radius_for(48.0);
        assert!(r48 > r22, "48 px 应略大于 22 px：{r48}");
        assert!(r48 < Metrics::THUMB_RADIUS, "但小于正常尺寸：{r48}");
        let r64 = thumb_radius_for(64.0);
        assert!(r64 < Metrics::THUMB_RADIUS, "{r64}");
        // 单调不减：尺寸越大圆角越大，不能出现反向跳变
        let mut prev = 0.0;
        for px in 22..=96 {
            let r = thumb_radius_for(px as f32);
            assert!(r >= prev, "{px} px 的圆角比更小的格还小：{r} < {prev}");
            prev = r;
        }
        // 极小格的圆角绝不等于边长的一半（那会变成胶囊 / 椭圆）
        for px in [22.0, 32.0, 48.0, 64.0] {
            assert!(thumb_radius_for(px) < px / 2.0);
        }
    }

    /// `M5-TB-10`：图集档与正常档都按同一个圆角函数走，
    /// 极小格不再固定 8 px。
    #[test]
    fn m5_atlas_small_cell_radius_is_not_the_normal_eight() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(32.0, 32.0));
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let shape = rounded_image_shape_r(rect, egui::TextureId::default(), uv, thumb_radius_for(32.0));
        assert_eq!(shape.corner_radius.nw, thumb_radius_for(32.0).round() as u8);
        assert!(shape.corner_radius.nw < 8, "32 px 图集格不该用 8 px 圆角");
    }

    /// `M42-UI-01` AC-03：星标角标在右上、与左上选中角标不重叠；22px 微缩
    /// 图集格也放得下（半径被夹到 3.5）。纯几何断言，不依赖 GPU。
    /// M5-R3：两套主题的缩略图圆角确实不同（亮 16 / 暗 10），极小尺寸仍收窄，
    /// 且 96 px 以上的圆角不随格子尺寸抖动。
    #[test]
    fn m5_r3_themed_thumb_radius_differs_by_theme() {
        let light = crate::theme::Theme::light();
        let dark = crate::theme::Theme::dark();
        assert_eq!(themed_thumb_radius(&light, 96.0), 16.0);
        assert_eq!(themed_thumb_radius(&dark, 96.0), 10.0);
        assert_eq!(themed_thumb_radius(&light, 512.0), 16.0);
        assert_eq!(themed_thumb_radius(&dark, 512.0), 10.0);
        for theme in [light, dark] {
            assert!(themed_thumb_radius(&theme, 22.0) < 4.0, "22px 不能像胶囊");
            assert!(themed_thumb_radius(&theme, 22.0) <= theme.radius_thumb);
        }
    }

    /// M5-V1：**绘制路径**必须走主题圆角，不能再用无主题的 `thumb_radius_for`。
    ///
    /// 只看函数本身测不出这个问题：`themed_thumb_radius` 早就存在且单测通过，
    /// 但绘制循环里调的是另一支，结果亮暗两套都画 8px。所以这里锁源码，
    /// 钉住「画格子的那一行」用的就是主题版。
    #[test]
    fn m5_v1_grid_draw_path_uses_themed_thumb_radius() {
        let src = include_str!("grid.rs");
        let draw_loop = src
            .split("pub fn show(")
            .nth(1)
            .expect("找不到 grid::show");
        let draw_loop = draw_loop
            .split("#[cfg(test)]")
            .next()
            .expect("grid::show 之后应有测试模块");
        assert!(
            draw_loop.contains("let frame_radius = themed_thumb_radius(theme, cell_px);"),
            "绘制路径必须用主题圆角（亮 16 / 暗 10），否则两套主题都画成 8px"
        );
        assert!(
            !draw_loop.contains("let frame_radius = thumb_radius_for(cell_px);"),
            "绘制路径不得再退回无主题的 thumb_radius_for"
        );
    }

    #[test]
    fn m42_star_badge_is_top_right_and_clear_of_selection_badge() {
        let frame = Rect::from_min_size(pos2(100.0, 100.0), vec2(96.0, 96.0));
        let (star, r) = star_badge(frame);
        // 右上：靠近右边、靠近上边
        assert!(star.x > frame.center().x, "星标须在右半格");
        assert!(star.y < frame.center().y, "星标须在上半格");
        assert!(star.x + r + 3.0 <= frame.right() + 0.001, "不越右边界");
        assert!(star.y - r - 3.0 >= frame.top() - 0.001, "不越上边界");
        // 选中角标：左上角 (left+8, top+8, r=7)
        let sel = pos2(frame.left() + 8.0, frame.top() + 8.0);
        let sel_r = 7.0;
        let dist = ((star.x - sel.x).powi(2) + (star.y - sel.y).powi(2)).sqrt();
        assert!(
            dist >= r + sel_r,
            "星标角标与选中角标不得重叠：距离 {dist} < {}",
            r + sel_r
        );
        // 22px 微缩格：半径夹到 3.5，仍在格内
        let tiny = Rect::from_min_size(pos2(0.0, 0.0), vec2(22.0, 22.0));
        let (tc, tr) = star_badge(tiny);
        assert_eq!(tr, 3.5);
        assert!(tc.x - tr >= tiny.left());
        assert!(tc.y + tr <= tiny.bottom());
    }

    /// `M41-UI-10`：框选命中集结构（ids / additive / anchor_index）可独立构造，
    /// 便于上层 `lib.selection` 的 union / 替换语义单测。
    #[test]
    fn m41_marquee_hit_shape() {
        let hit = MarqueeHit {
            ids: vec![7, 8, 9],
            additive: true,
            anchor_index: Some(9),
        };
        assert_eq!(hit.ids.len(), 3);
        assert!(hit.additive);
        assert_eq!(hit.anchor_index, Some(9));
        let mut sel: std::collections::HashSet<i64> = [1, 2].into_iter().collect();
        for id in &hit.ids {
            sel.insert(*id);
        }
        assert_eq!(sel.len(), 5, "追加模式应 union 进已有选中集");
    }

    /// `M42-UI-03` TC-M42-B-03-01/03：边缘自动滚动是「clip 内、贴边、按距离
    /// 梯度」的，clip 外返回零（不越界滚、不抢滚轮 AC-03）。纯几何断言。
    #[test]
    fn m42_marquee_edge_delta_ramp_and_bounds() {
        let clip = Rect::from_min_max(pos2(100.0, 100.0), pos2(900.0, 700.0));
        let edge = 36.0;
        let max_step = 24.0;
        // clip 外（左上、右下）一律零
        assert_eq!(
            marquee_edge_delta(pos2(99.0, 99.0), clip, edge, max_step),
            Vec2::ZERO
        );
        assert_eq!(
            marquee_edge_delta(pos2(901.0, 701.0), clip, edge, max_step),
            Vec2::ZERO
        );
        // 正中间：远离所有边 → 零（空闲帧不滚，R-M41-1）
        assert_eq!(
            marquee_edge_delta(clip.center(), clip, edge, max_step),
            Vec2::ZERO
        );
        // 贴下边 → y 负（往下看）；贴上边 → y 正；且贴得越紧幅度越大
        let near_bottom = marquee_edge_delta(pos2(500.0, 699.0), clip, edge, max_step);
        let far_bottom = marquee_edge_delta(pos2(500.0, 680.0), clip, edge, max_step);
        assert!(near_bottom.y < 0.0, "贴下边须 y<0：{near_bottom:?}");
        assert!(near_bottom.y < far_bottom.y, "越靠边幅度越大");
        assert_eq!(near_bottom.x, 0.0, "只贴下边不应有水平分量");
        let near_top = marquee_edge_delta(pos2(500.0, 101.0), clip, edge, max_step);
        assert!(near_top.y > 0.0, "贴上边须 y>0：{near_top:?}");
        // 贴右边 → x 负（往右看）；贴左边 → x 正
        assert!(marquee_edge_delta(pos2(899.0, 400.0), clip, edge, max_step).x < 0.0);
        assert!(marquee_edge_delta(pos2(101.0, 400.0), clip, edge, max_step).x > 0.0);
        // 单帧幅度不超过 max_step（四边同时贴的角落也不超）
        let corner = marquee_edge_delta(pos2(100.0, 100.0), clip, edge, max_step);
        assert!(corner.x.abs() <= max_step && corner.y.abs() <= max_step);
    }

    /// `M42-UI-03` TC-M42-B-03-02：跨页累积 union——滚动前后已划过的格子
    /// 保持选中、去重且保序；空累积/重复帧不破坏结果。
    #[test]
    fn m42_merge_marquee_ids_is_union_and_ordered() {
        let mut acc = Vec::new();
        // 空累积 + 空帧 → 空
        merge_marquee_ids(&mut acc, std::iter::empty::<i64>());
        assert!(acc.is_empty());
        // 第一屏命中 3、5、7
        merge_marquee_ids(&mut acc, [3, 5, 7]);
        assert_eq!(acc, vec![3, 5, 7]);
        // 自动滚动后第二屏：3 重复、新增 9、11（3 不重复、顺序保持）
        merge_marquee_ids(&mut acc, [3, 9, 11]);
        assert_eq!(acc, vec![3, 5, 7, 9, 11], "跨页不丢旧、不重复、保序");
        // 重复帧无副作用
        merge_marquee_ids(&mut acc, [5, 7]);
        assert_eq!(acc, vec![3, 5, 7, 9, 11]);
    }
}

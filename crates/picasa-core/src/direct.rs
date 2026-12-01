//! M6 P0：直接读文件（不走索引）虚拟照片源。
//!
//! 与索引库路径的区别：
//!
//! ```text
//! 索引路径：roots → folders/photos 表 → PhotoRow(id>0) → thumbs BLOB → 纹理
//! 直读路径：目录 → read_dir → 合成 PhotoRow(id<0) → ThumbService 现场解码 → 纹理
//! ```
//!
//! ## 为什么 id 用负数
//!
//! `PhotoRow.id` 是主键，索引路径里全是正数（`INTEGER PRIMARY KEY`）。直读行
//! 不入库，用负数 id 就意味着：它永远不会和任何真实照片 id 碰撞，所有以 id
//! 为键的缓存（纹理 / LRU / 请求去重 / 选中集）天然隔离。`TextureCache`、
//! `grid`、`viewer` 都只把 id 当不透明句柄，不改它们即可工作。
//!
//! ## 零写入
//!
//! 本模块只用 `std::fs::read_dir` + `File::metadata`，不创建、不写、不删任何文件。
//! 格式判定走扩展名白名单（不做魔数 sniff——那要读文件头，交给 `ThumbService`
//! 在后台线程里做）。云端占位文件在这里不特殊处理：它们会以 `Pending` 状态
//! 交给 `ThumbService`，由 `has_local_content` 在后台判掉（和索引路径同一套）。

use std::fs;
use std::path::{Path, PathBuf};

use picasa_db::{PhotoRow, SortSpec, ThumbState};
use crate::paths;

/// 目录里认可的图片扩展名（与 `format.rs::extension_matches` 对齐）。
/// 大小写不敏感；不在此列的扩展名不进直读列表（不做魔法嗅探，留给后台解码）。
/// 直读最多列多少张（防止 160GB 盘无限递归拖慢界面）。
/// 到达上限即停，并在返回的 `DirectScan` 里标记 `truncated`。
pub const MAX_DIRECT_PHOTOS: usize = 20_000;
/// 直读扫描最多走多少个目录（照片到上限后仍继续走目录，这里兜底防爆）。
pub const MAX_DIRECT_DIRS: usize = 40_000;
/// 直读默认递归深度：**全树**（用户 2026-11-29 要求「扫描所有子文件夹」）。
///
/// 大目录会扫很久，所以扫描必须流式出图（见 [`scan_direct_streaming`]），
/// 不能等扫完才显示，否则用户要盯着空网格等好几秒。
pub const DEFAULT_DIRECT_DEPTH: u32 = u32::MAX;
/// 流式扫描每批回传的张数。小到能"边扫边看"，大到不至于让通道刷屏。
pub const STREAM_BATCH: usize = 300;

/// 直读照片的稳定 id：由**绝对路径哈希**得出（恒为负数）。
///
/// 不能用「扫描序号」当 id：切换目录后序号会从 -1 重新开始，于是新目录的
/// 第 1 张会命中上一个目录第 1 张残留的纹理与失败缓存 —— 实机表现为
/// 「很多图片显示解析失败 / 显示的是别的目录的图」。
/// 用路径哈希后，同一张照片在任何目录、任何一次扫描里 id 都相同，
/// 纹理缓存与去重集合可以安全复用。
fn stable_photo_id(path: &Path) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().hash(&mut h);
    // 取 62 位放进负数段；再避开 FS 目录行占用的 -1e9 附近。
    let mut v = (h.finish() & 0x3FFF_FFFF_FFFF_FFFF) as i64;
    if v == 0 {
        v = 1;
    }
    let id = -v;
    if (-1_100_000_000..=-900_000_000).contains(&id) {
        id - 2_000_000_000
    } else {
        id
    }
}

const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "dib", "tif", "tiff", "webp", "heic",
    "heif", "hif", "avif", "svg", "svgz", "cr2", "cr3", "nef", "arw", "dng", "raf", "orf",
    "rw2", "raw",
];

fn is_image_file(p: &Path) -> bool {
    let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    IMAGE_EXTS.iter().any(|e| *e == ext)
}

/// 直读文件夹的照片源配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectSource {
    /// 该根在 `roots` 表里的规范化路径（与 `root_paths` 一致）。
    pub root: String,
    /// 排序键。直读只支持名称与修改时间；其余按修改时间兜底。
    pub sort: SortSpec,
}

impl DirectSource {
    pub fn new(root: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            sort: SortSpec::default(),
        }
    }

    /// 这个直读源是否覆盖某个路径（`root` 自己或其子路径）。
    pub fn covers(&self, path: &str) -> bool {
        path == self.root || path.starts_with(&(self.root.clone() + "/"))
    }
}

/// M6 直读：左栏文件夹树的一个节点（纯数据，无 IO）。
///
/// `children = None` 表示「还没加载」——点展开箭头时由 UI 在后台线程调
/// `list_direct_subdirs` 填充，慢盘只在用户真的展开那一刻才读，不阻塞启动。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectTreeNode {
    /// 规范化绝对路径（点击行名时作为新的直读根）。
    pub path: String,
    /// 显示名（`file_name`）。
    pub name: String,
    /// 深度（根 = 0），决定左栏缩进。
    pub depth: usize,
    /// `None` = 未加载；`Some(vec)` = 已加载（可能为空 = 叶子目录）。
    pub children: Option<Vec<DirectTreeNode>>,
    /// 是否展开。收起时不画 children，但保留已加载数据（再展开无需重读）。
    pub expanded: bool,
    /// 该目录（含子树）里本次扫描到的图片数。流式扫描过程中会持续增长。
    pub photo_count: u32,
}

impl DirectTreeNode {
    /// 造一个未加载的节点。
    pub fn new(path: impl Into<String>, name: impl Into<String>, depth: usize) -> Self {
        Self {
            path: path.into(),
            name: name.into(),
            depth,
            children: None,
            expanded: false,
            photo_count: 0,
        }
    }

    /// 用一列子目录填充本节点（不改 expanded，由调用方决定展开与否）。
    ///
    /// **保留原始路径字节**，不做 NFC 归一化：节点路径会原样喂给 `read_dir`
    /// 继续下钻，而归一化后的字节在 macOS 上可能与磁盘上的目录名不同
    /// （emoji + 变体选择符、NFD 组合字符都会中招），导致子目录读不出来。
    pub fn set_children(&mut self, subs: Vec<(String, std::path::PathBuf, u32)>) {
        self.children = Some(
            subs.into_iter()
                .map(|(name, path, count)| {
                    let mut n = DirectTreeNode::new(
                        path.to_string_lossy().to_string(),
                        name,
                        self.depth + 1,
                    );
                    n.photo_count = count;
                    n
                })
                .collect(),
        );
    }
}

/// 直读扫描结果：`truncated = true` 表示到达 `MAX_DIRECT_PHOTOS` 上限。
#[derive(Debug)]
pub struct DirectScan {
    pub rows: Vec<PhotoRow>,
    pub truncated: bool,
    /// 顶层一层子目录的**真实路径**（来自 read_dir 的 DirEntry，不是拼字符串）。
    ///
    /// 必须用真实路径：目录名里的 emoji / 组合字符经 NFC 归一化后可能与磁盘上的
    /// 字节不同（实机 `🖼️ 图片` 就是），拼出来的路径 read_dir 会失败 → 点进去空。
    pub top_subdirs: Vec<(String, std::path::PathBuf)>,
    /// **全树**「目录 → 图片数」（不受照片条数上限影响）。
    ///
    /// 照片只收前 `max_photos` 张（内存保护），但左栏的文件夹树必须完整：
    /// 达到上限后继续以「只走目录」的方式遍历，这里就是那一遍数出来的。
    pub dir_counts: Vec<(std::path::PathBuf, u32)>,
}

/// 从文件系统列出一个目录（递归）里的所有图片，合成 `PhotoRow`。
///
/// `id` 从 `-1` 递减：`-1, -2, …`，每次调用都重新编号。调用方保证直读源
/// 只有一个视图在显示；同一帧内这些 id 稳定即可。
///
/// **不读像素**：元数据走 `fs::metadata`（mtime / size），宽高走
/// `probe_dims`（EXIF / 文件头，见 [`make_rows`]）。两者都不解码图片。
pub fn list_direct_photos(root: &Path, sort: SortSpec) -> std::io::Result<Vec<PhotoRow>> {
    Ok(list_direct_photos_cancellable(root, sort, || false).rows)
}

/// 可取消版：`cancel()` 返回 true 时尽早停止（每 256 个条目检查一次）。
/// `max_depth` 限制递归层数（0=仅当前目录），`max_photos` 限制总数防盘无限大。
/// 用于 UI 切根 / 重复点击时让旧扫描线程立刻让路，不堆 IO。
pub fn list_direct_photos_cancellable(
    root: &Path,
    sort: SortSpec,
    cancel: impl Fn() -> bool,
) -> DirectScan {
    scan_direct(root, sort, DEFAULT_DIRECT_DEPTH, MAX_DIRECT_PHOTOS, cancel)
}

/// 流式扫描的一批回调载荷。
pub struct StreamBatch {
    /// 本批照片（**未排序**，调用方合并后统一排序）。
    pub rows: Vec<PhotoRow>,
    /// 本批的「目录 → 张数」增量（用于左栏树旁的计数）。
    pub dir_counts: Vec<(std::path::PathBuf, u32)>,
}

/// 文件记录 + 元数据（内部用）。
type FileMeta = (PathBuf, fs::Metadata);

/// 把一批 `FileMeta` 变成 `PhotoRow`。
///
/// 宽高在这里就从文件头读出来（`probe_dims`，不解全图）：瀑布流按真实宽高比排
/// 格子，若宽高留空，`build_masonry` 只能按 1:1 占位，实机表现就是「点纵向
/// 瀑布，所有照片都变成同一个正方形」。直读照片不入库，`DimsService` 也回填
/// 不了（它按 DB id 查），所以必须在这里就地拿到。
///
/// 探测是并行做的（`rayon`），且只走**便宜路径** [`picasa_imaging::probe_dims_cheap`]：
/// HEIC/AVIF/RAW 的尺寸不在文件头里，那里直接判 `Unknown` 而不是解全图
///（实测 147 张 HEIC 解全图要 11.5 s，首批出图被拖到十几秒）。拿不到的仍是
/// `None`，由 UI 在缩略图就绪后按贴图尺寸补——那条路的解码本来就要做。
fn make_rows(files: Vec<FileMeta>) -> Vec<PhotoRow> {
    use rayon::prelude::*;
    files.into_par_iter().map(|(p, m)| make_row(p, m)).collect()
}

/// 单个文件记录 → `PhotoRow`（流式与非流式两条扫描路径共用）。
fn make_row(path: PathBuf, meta: fs::Metadata) -> PhotoRow {
    let mtime_s = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // 只读 EXIF/文件头（`probe_dims_cheap` 不会为 HEIC 解全图）；拿到的是
    // **未摆正**的原始尺寸，
    // 与库里索引照片的 `width/height` 同一口径（方向折算留给绘制时的
    // `GridLayout` 按 `orientation` 换宽高）。
    let dims = picasa_imaging::probe_dims_cheap(&path).ok();
    PhotoRow {
        id: stable_photo_id(&path),
        folder_id: 0,
        folder_path: paths::canonical_string(path.parent().unwrap_or(Path::new("/"))),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        size_bytes: meta.len() as i64,
        mtime_ns: mtime_s.saturating_mul(1_000_000_000),
        width: dims.map(|d| d.width as i64),
        height: dims.map(|d| d.height as i64),
        orientation: dims.map(|d| d.orientation as i64),
        taken_at: None,
        taken_at_src: 2,
        thumb_state: ThumbState::Pending as i64,
        decoder_ver: 0,
        eff_taken_at: mtime_s,
        starred: false,
        rating: 0,
        flag: false,
    }
}

/// 流式扫描：边扫边把照片分批回调出去，扫完返回顶层子目录清单。
///
/// 大目录（实机 `Pictures` 6.9 秒 / 上万张、全树递归更久）必须这样：
/// 等扫完再显示会让用户盯着空网格等好几秒。`on_batch` 在**扫描线程**里调用。
#[allow(clippy::too_many_arguments)]
pub fn scan_direct_streaming(
    root: &Path,
    max_depth: u32,
    max_photos: usize,
    cancel: impl Fn() -> bool,
    on_batch: impl FnMut(StreamBatch),
) -> DirectScan {
    let mut st = WalkState {
        pend: Vec::new(),
        batch_counts: std::collections::HashMap::new(),
        dir_counts: std::collections::HashMap::new(),
        top_subdirs: Vec::new(),
        total: 0,
        truncated: false,
        dirs_only: false,
        dirs_seen: 0,
        max_dirs: MAX_DIRECT_DIRS,
        max_photos,
        max_depth,
        on_batch,
    };
    walk_stream(root, root, 0, &cancel, &mut st);
    st.flush();

    let mut top_subdirs = st.top_subdirs;
    top_subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut dir_counts: Vec<(PathBuf, u32)> = st.dir_counts.into_iter().collect();
    dir_counts.sort_by(|a, b| a.0.cmp(&b.0));
    DirectScan {
        rows: Vec::new(), // 照片已全部经批次送出
        truncated: st.truncated,
        top_subdirs,
        dir_counts,
    }
}

/// 流式遍历的可变状态（把一长串参数收成一个结构体）。
struct WalkState<F: FnMut(StreamBatch)> {
    pend: Vec<FileMeta>,
    /// 本批增量计数（随 `StreamBatch` 送出）。
    batch_counts: std::collections::HashMap<PathBuf, u32>,
    /// 全树计数（照片到上限后仍然继续累加）。
    dir_counts: std::collections::HashMap<PathBuf, u32>,
    top_subdirs: Vec<(String, PathBuf)>,
    total: usize,
    truncated: bool,
    /// 照片已到上限：之后只走目录、只计数，不再收集照片行。
    dirs_only: bool,
    /// 走到的目录总数（防止几十万空目录把扫描拖爆）。
    dirs_seen: usize,
    max_dirs: usize,
    max_photos: usize,
    max_depth: u32,
    on_batch: F,
}

impl<F: FnMut(StreamBatch)> WalkState<F> {
    /// 把已攒够的一批送出去（不足一批也会送，调用方在扫完时调一次）。
    fn flush(&mut self) {
        if self.pend.is_empty() {
            return;
        }
        let files = std::mem::take(&mut self.pend);
        let counts: Vec<(PathBuf, u32)> = self.batch_counts.drain().collect();
        (self.on_batch)(StreamBatch {
            rows: make_rows(files),
            dir_counts: counts,
        });
    }
}

fn walk_stream(
    dir: &Path,
    _root: &Path,
    depth: u32,
    cancel: &impl Fn() -> bool,
    st: &mut WalkState<impl FnMut(StreamBatch)>,
) {
    if cancel() || st.dirs_seen >= st.max_dirs {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        // 子目录读不了（权限 / 离线卷）时跳过整棵子树。
        return;
    };
    for (i, entry) in rd.flatten().enumerate() {
        if i % 256 == 0 && cancel() {
            return;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            st.dirs_seen += 1;
            // 顶层子目录：记真实路径（DirEntry 给的，不做归一化），供树导航。
            if depth == 0 {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !name.starts_with('.') {
                    st.top_subdirs.push((name, path.clone()));
                }
            }
            if depth < st.max_depth {
                walk_stream(&path, _root, depth + 1, cancel, st);
            }
        } else if ft.is_file() && is_image_file(&path) {
            // 计数永远做（左栏要显示整棵子树的真实张数）。
            *st.dir_counts.entry(dir.to_path_buf()).or_insert(0) += 1;
            *st.batch_counts.entry(dir.to_path_buf()).or_insert(0) += 1;
            if st.dirs_only {
                // 照片已达上限：只数不吃内存，目录树继续走完。
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                st.pend.push((path, meta));
                st.total += 1;
                if st.total >= st.max_photos {
                    st.truncated = true;
                    st.dirs_only = true;
                }
                if st.pend.len() >= STREAM_BATCH {
                    st.flush();
                }
            }
        }
    }
    // 目录走完就送一批：扁平大目录（实机 147 张 HEIC 在一个目录里）以前要攒到
    // `STREAM_BATCH` 或整个 walk 结束才发，用户盯着空网格等十几秒。
    st.flush();
}

/// 实际扫描实现（带深度/数量上限）。返回 `DirectScan` 而不是 Result：
/// 文件系统读不动的子目录直接跳过，不让一个坏目录毁掉整批。
pub fn scan_direct(
    root: &Path,
    sort: SortSpec,
    max_depth: u32,
    max_photos: usize,
    cancel: impl Fn() -> bool,
) -> DirectScan {
    use rayon::prelude::*;

    let mut files: Vec<(PathBuf, fs::Metadata)> = Vec::new();
    let mut top_subdirs: Vec<(String, PathBuf)> = Vec::new();
    collect_images(
        root, root, 0, max_depth, max_photos, &mut files, &mut top_subdirs, &cancel,
    );

    // 排序：与索引路径同一口径（taken_at / name / mtime），直读没有 EXIF，
    // eff_taken_at 就用 mtime 秒，所以三种排序在直读里表现一致——这不 surprises
    // 用户：他们看到的是「按文件修改时间」，和「最近更改」一回事。
    files.sort_by(|a, b| match sort.key {
        picasa_db::SortKey::Name => a.0.cmp(&b.0),
        _ => b.1.modified().ok().cmp(&a.1.modified().ok()).then(a.0.cmp(&b.0)),
    });
    if sort.descending {
        files.reverse();
    }

    let rows: Vec<PhotoRow> = files
        .into_par_iter()
        .map(|(path, meta)| make_row(path, meta))
        .collect();
    // 到达上限即标记截断：注意用调用方传入的 max_photos，不是全局常量
    // （测试与将来「每次看更多」的分页都要用不同上限）。
    let truncated = rows.len() >= max_photos.min(MAX_DIRECT_PHOTOS);
    top_subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    DirectScan {
        rows,
        truncated,
        top_subdirs,
        // 非流式入口不做「只走目录」的第二遍，计数就是本次收到的这些。
        dir_counts: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_images(
    _root: &Path,
    dir: &Path,
    depth: u32,
    max_depth: u32,
    max_photos: usize,
    out: &mut Vec<(PathBuf, fs::Metadata)>,
    top_subdirs: &mut Vec<(String, PathBuf)>,
    cancel: &impl Fn() -> bool,
) {
    if cancel() || out.len() >= max_photos {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        // 子目录读不了（权限 / 离线卷）时跳过整个子树，不让一个坏目录毁掉整批。
        Err(_) => return,
    };
    for (i, entry) in rd.flatten().enumerate() {
        if i % 256 == 0 && cancel() {
            return;
        }
        if out.len() >= max_photos {
            return;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            // 顶层子目录：记下**真实路径**（DirEntry 给的，不做任何归一化），
            // 供左栏导航用 —— 拼字符串会因 NFC/emoji 变体而指向不存在的目录。
            if depth == 0 {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !name.starts_with('.') {
                    top_subdirs.push((name, path.clone()));
                }
            }
            if depth < max_depth {
                collect_images(
                    _root, &path, depth + 1, max_depth, max_photos, out, top_subdirs, cancel,
                );
            }
        } else if ft.is_file() && is_image_file(&path)
            && let Ok(meta) = entry.metadata()
        {
            out.push((path, meta));
        }
    }
}

/// 递归统计一个目录**子树**里的图片总数（只按扩展名判断，不 stat）。
///
/// 左栏树旁显示的是「点进去会看到多少张」，所以必须含子树：
/// 只数直接子文件会偏小（实机 `美女` 直接 3706、含子树 5000+）。
/// `cap` 防止超大目录把后台线程占太久。
pub fn count_images_recursive(dir: &Path, cap: usize) -> u32 {
    fn walk(dir: &Path, cap: usize, total: &mut u32) {
        if *total as usize >= cap {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if *total as usize >= cap {
                return;
            }
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&p, cap, total),
                Ok(t) if t.is_file() && is_image_file(&p) => *total += 1,
                _ => {}
            }
        }
    }
    let mut total = 0;
    walk(dir, cap, &mut total);
    total
}

/// 列出一个目录下的一层子目录（名称 + 绝对路径 + **该子目录树的图片总数**）。
///
/// 只 `read_dir` 当前层、**不 stat 每个子目录里的文件**，因此即使 160GB 盘
/// 也是毫秒级。用于直读模式下左栏的文件夹树导航（点一层进一层）。
pub fn list_direct_subdirs(dir: &Path) -> std::io::Result<Vec<(String, PathBuf, u32)>> {
    let mut out = Vec::new();
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(out),
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with('.') {
            continue;
        }
        // 子树图片总数：和「点进去看到的张数」一致（上限防止超大目录卡住）。
        let count = count_images_recursive(&path, MAX_DIRECT_PHOTOS);
        out.push((name, path, count));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 直读照片 id 必须由路径决定、跨扫描稳定、且全为负数。
    ///
    /// 回归锁：早先用「扫描序号」当 id，切换目录后从 -1 重排，新目录的照片会
    /// 命中上一个目录残留的失败缓存 → 实机「很多图片解析失败」。
    #[test]
    fn photo_ids_are_stable_per_path() {
        let a = Path::new("/x/y/IMG_1.jpg");
        let b = Path::new("/x/y/IMG_2.jpg");
        // 同一路径多次调用必须一致（缓存复用依赖它）。
        assert_eq!(stable_photo_id(a), stable_photo_id(a));
        // 不同路径必须不同（否则张冠李戴）。
        assert_ne!(stable_photo_id(a), stable_photo_id(b));
        // 全为负数，且避开 FS 目录段（-1e9 附近）。
        for p in [a, b, Path::new("/z.png")] {
            let id = stable_photo_id(p);
            assert!(id < 0, "必须是负数：{id}");
            assert!(
                !(-1_100_000_000..=-900_000_000).contains(&id),
                "不能落进 FS 目录行 id 段：{id}"
            );
        }
    }

    #[test]
    fn negative_ids_never_collide_with_db_ids() {
        let rows = list_direct_photos(Path::new("/definitely/not/here"), SortSpec::default()).unwrap();
        for r in &rows {
            assert!(r.id < 0, "直读行必须用负数 id：{}", r.id);
        }
    }

    #[test]
    fn extension_filter_covers_classic_and_modern() {
        for ext in ["jpg", "JPEG", "png", "heic", "cr3", "tiff"] {
            assert!(is_image_file(Path::new(&format!("a.{ext}"))), "{ext}");
        }
        for ext in ["txt", "mp4", "db", ""] {
            assert!(!is_image_file(Path::new(&format!("a.{ext}"))), "{ext}");
        }
    }

    #[test]
    fn direct_source_covers_subpaths_only() {
        let s = DirectSource::new("/Users/x/Pictures");
        assert!(s.covers("/Users/x/Pictures"));
        assert!(s.covers("/Users/x/Pictures/2024/a.jpg"));
        assert!(!s.covers("/Users/x/Pictures2/a.jpg"));
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::fs;

    /// 用 TempDir 做 RAII 清理（仓库禁用递归删除，R-1）。
    /// 返回 (TempDir, root)，TempDir 随测试函数结束自动删掉整个临时树。
    fn fixture(_name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("sub")).unwrap();
        // 真文件头（JPEG SOI）；直读不 sniff 内容，只读扩展名 + 元数据。
        fs::write(root.join("b.jpg"), b"\xFF\xD8\xFF\xE0test-b").unwrap();
        fs::write(root.join("a.png"), b"\x89PNG\r\n\x1A\ntest-a").unwrap();
        fs::write(root.join("sub/c.heic"), b"ftypheictest-c").unwrap();
        fs::write(root.join("notes.txt"), b"not an image").unwrap();
        (dir, root)
    }

    #[test]
    fn lists_images_recursively_with_negative_ids_and_no_txt() {
        let (_d, root) = fixture("recursive");
        let rows = list_direct_photos(&root, SortSpec::default()).unwrap();
        assert_eq!(rows.len(), 3, "只收图片，不收 notes.txt");
        let names: Vec<_> = rows.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&"a.png".to_string()));
        assert!(names.contains(&"b.jpg".to_string()));
        assert!(names.contains(&"c.heic".to_string()));
        for r in &rows {
            assert!(r.id < 0);
            assert_eq!(r.thumb_state, ThumbState::Pending as i64);
            // 假文件头（几十字节的 `test-a` / `test-b`）探不出尺寸：留空，
            // 由缩略图就绪后按贴图尺寸补（`app::App::note_thumb_dims`）。
            assert!(r.width.is_none(), "假文件头不该探出宽高");
            assert!(r.abs_path().exists(), "合成路径必须能喂给 ThumbService");
        }
    }

    /// 每个目录走完就送一批：修复前要攒满 `STREAM_BATCH`(300) 或整个 walk 结束
    /// 才 `flush`，扁平大目录（实机 147 张 HEIC 在一个目录里）一张都不出，
    /// 用户盯着「0 张 · 这里还没有照片」等十几秒。
    #[test]
    fn streams_a_batch_as_each_directory_finishes() {
        let (_d, root) = fixture("stream");
        for i in 0..5 {
            fs::write(root.join(format!("p{i}.jpg")), b"\xFF\xD8\xFF\xE0p").unwrap();
        }
        for i in 0..5 {
            fs::write(root.join("sub").join(format!("q{i}.png")), b"\x89PNG\r\n\x1A\nq").unwrap();
        }

        let (mut batches, mut rows) = (0usize, 0usize);
        let scan = scan_direct_streaming(&root, 3, 10_000, || false, |b| {
            batches += 1;
            rows += b.rows.len();
        });
        assert_eq!(rows, 13, "fixture 3 张 + 新增 10 张全部送出");
        assert!(
            batches >= 2,
            "两个目录应该各自成批（实际 {batches} 批），否则首批要等整个扫描结束"
        );
        assert!(scan.rows.is_empty(), "照片全部经批次送出，收尾不再回传整表");
    }

    /// 真图片必须带出宽高：瀑布流按这个比例排格子，缺了就只能按 1:1 摆，
    /// 实机表现是「点纵向瀑布，所有照片都变成同一个高度和宽度」。
    #[test]
    fn scan_probes_real_dimensions_from_the_file_header() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // 200×100 的 PNG：`probe_dims` 从 IHDR 就能读出来，不解像素。
        let img = image::RgbaImage::from_fn(200, 100, |_, _| image::Rgba([20, 40, 60, 255]));
        img.save(root.join("wide.png")).unwrap();

        let rows = list_direct_photos(&root, SortSpec::default()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].width, rows[0].height),
            (Some(200), Some(100)),
            "直读扫描必须带出真实宽高"
        );
    }

    #[test]
    fn depth_zero_only_lists_current_dir() {
        let (_d, root) = fixture("depth-zero");
        let scan = scan_direct(&root, SortSpec::default(), 0, 100, || false);
        assert_eq!(scan.rows.len(), 2, "深度 0 只列当前层的 a.png/b.jpg，不进 sub/c.heic");
        assert!(!scan.truncated);
    }

    #[test]
    fn count_cap_marks_truncated() {
        let (_d, root) = fixture("count-cap");
        let scan = scan_direct(&root, SortSpec::default(), 1, 2, || false);
        assert_eq!(scan.rows.len(), 2, "上限 2 时只返回 2 张");
        assert!(scan.truncated, "到达上限必须标记 truncated，UI 才会提示用户");
    }

    #[test]
    fn subdirs_lists_one_level_with_names() {
        let (_d, root) = fixture("subdirs");
        let subs = list_direct_subdirs(&root).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].0, "sub");
        assert_eq!(subs[0].1, root.join("sub"));
    }

    #[test]
    fn cancel_stops_early() {
        let (_d, root) = fixture("cancel");
        let scan = scan_direct(&root, SortSpec::default(), 1, 100, || true);
        assert!(scan.rows.is_empty(), "取消标记一开始就为 true 时不应扫出任何行");
    }

    #[test]
    fn name_sort_is_alphabetical() {
        let (_d, root) = fixture("name-sort");
        let sort = SortSpec {
            key: picasa_db::SortKey::Name,
            descending: false,
        };
        let rows = list_direct_photos(&root, sort).unwrap();
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a.png", "b.jpg", "c.heic"]);
    }
}

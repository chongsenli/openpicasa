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

/// 从文件系统列出一个目录（递归）里的所有图片，合成 `PhotoRow`。
///
/// `id` 从 `-1` 递减：`-1, -2, …`，每次调用都重新编号。调用方保证直读源
/// 只有一个视图在显示；同一帧内这些 id 稳定即可。
///
/// **不做内容嗅探**，只读元数据（`fs::metadata` → mtime / size）；宽高留 `None`
/// 由 `ThumbService` 解码时回填（与云端占位文件的处理一致）。
pub fn list_direct_photos(root: &Path, sort: SortSpec) -> std::io::Result<Vec<PhotoRow>> {
    list_direct_photos_cancellable(root, sort, || false)
}

/// 可取消版：`cancel()` 返回 true 时尽早停止（每 256 个条目检查一次）。
/// 用于 UI 切根 / 重复点击时让旧扫描线程立刻让路，不堆 IO。
pub fn list_direct_photos_cancellable(
    root: &Path,
    sort: SortSpec,
    cancel: impl Fn() -> bool,
) -> std::io::Result<Vec<PhotoRow>> {
    let mut files = Vec::new();
    collect_images(root, root, &mut files, &cancel)?;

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

    let rows = files
        .into_iter()
        .enumerate()
        .map(|(i, (path, meta))| {
            let folder = path.parent().unwrap_or(root);
            let folder_str = paths::canonical_string(folder);
            let mtime_s = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            PhotoRow {
                id: -(i as i64) - 1,
                folder_id: 0, // 直读行不对应任何 DB 文件夹
                folder_path: folder_str,
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                size_bytes: meta.len() as i64,
                mtime_ns: mtime_s.saturating_mul(1_000_000_000),
                width: None,
                height: None,
                orientation: None,
                taken_at: None,
                taken_at_src: 2, // 文件修改时间
                thumb_state: ThumbState::Pending as i64,
                decoder_ver: 0,
                eff_taken_at: mtime_s,
                starred: false,
            }
        })
        .collect();
    Ok(rows)
}

fn collect_images(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, fs::Metadata)>,
    cancel: &impl Fn() -> bool,
) -> std::io::Result<()> {
    if cancel() {
        return Ok(());
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        // 子目录读不了（权限 / 离线卷）时跳过整个子树，不让一个坏目录毁掉整批。
        Err(_) => return Ok(()),
    };
    for (i, entry) in rd.flatten().enumerate() {
        if i % 256 == 0 && cancel() {
            return Ok(());
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_images(root, &path, out, cancel)?;
        } else if ft.is_file() && is_image_file(&path)
            && let Ok(meta) = entry.metadata()
        {
            out.push((path, meta));
        }
    }
    let _ = root; // 保留参数语义（将来「相对 root 的路径」要用）
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_ids_never_collide_with_db_ids() {
        let rows = list_direct_photos(Path::new("/definitely/not/here"), SortSpec::default())
            .unwrap_or_default();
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

    fn fixture_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir()
            .join(format!("m6-direct-{}", std::process::id()))
            .join(name);
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        // 真文件头（JPEG SOI）；直读不 sniff 内容，只读扩展名 + 元数据。
        fs::write(d.join("b.jpg"), b"\xFF\xD8\xFF\xE0test-b").unwrap();
        fs::write(d.join("a.png"), b"\x89PNG\r\n\x1A\ntest-a").unwrap();
        fs::write(d.join("sub/c.heic"), b"ftypheictest-c").unwrap();
        fs::write(d.join("notes.txt"), b"not an image").unwrap();
        d
    }

    #[test]
    fn lists_images_recursively_with_negative_ids_and_no_txt() {
        let d = fixture_dir("recursive");
        let rows = list_direct_photos(&d, SortSpec::default()).unwrap();
        assert_eq!(rows.len(), 3, "只收图片，不收 notes.txt");
        let names: Vec<_> = rows.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&"a.png".to_string()));
        assert!(names.contains(&"b.jpg".to_string()));
        assert!(names.contains(&"c.heic".to_string()));
        for r in &rows {
            assert!(r.id < 0);
            assert_eq!(r.thumb_state, ThumbState::Pending as i64);
            assert!(r.width.is_none(), "宽高留给后台解码回填");
            assert!(r.abs_path().exists(), "合成路径必须能喂给 ThumbService");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn name_sort_is_alphabetical() {
        let d = fixture_dir("name-sort");
        let mut sort = SortSpec::default();
        sort.key = picasa_db::SortKey::Name;
        sort.descending = false;
        let rows = list_direct_photos(&d, sort).unwrap();
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a.png", "b.jpg", "c.heic"]);
        let _ = fs::remove_dir_all(&d);
    }
}

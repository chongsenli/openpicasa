//! M6 的性能基线（可复跑）。
//!
//! 用法：
//! ```text
//! cargo run --release -p picasa-ui --example m6_perf
//! cargo run --release -p picasa-ui --example m6_perf -- --photos 20 --rows 50000
//! cargo run --release -p picasa-ui --example m6_perf -- --dir ~/Pictures/pap.er
//! ```
//!
//! ## 它测什么、不测什么
//!
//! | 测 | 不测 |
//! | --- | --- |
//! | DB 打开（空库 + 真实规模库） | 磁盘冷缓存之外的 IO 抖动 |
//! | 首屏分页查询（键集分页 200 行） | GPU 上传 |
//! | 方格 / 纵向瀑布流的布局构建（5 万行） | 真实帧率（headless 没有 swapchain） |
//! | 缩略图解码 → 256 px | 网络/移动硬盘的真实延迟 |
//! | 查看器「适应窗口」解码 → 1400 px | 窗口系统合成 |
//! | 编辑台预览（5 条指令 → 1400 px） | 拖滑杆时的整帧预算 |
//!
//! `--dir` 走真实照片目录（HEIC / JPEG 混着都行），只测「探测宽高 → 缩略图 → 适应窗口」
//! 这一段，用来补合成 JPEG 覆盖不到的格式。**不写任何文件**。
//!
//! 冷启动与翻页的端到端数字来自应用自身的 `OPENPICASA_PERF=1` 日志
//! （`首帧` / `首图` 两行），见 `docs/25-M6-性能基线.md`。
//!
//! ## 为什么用临时库 + 临时照片
//!
//! 不碰 `~/Library`，也不写用户照片目录（R-1）。照片是现造的 JPEG，
//! 尺寸固定，所以数字可复现；代价是没覆盖 HEIC/RAW。

use std::time::Instant;

use picasa_core::ViewMode;
use picasa_db::{Db, PhotoInput};
use picasa_imaging::edit::{EditOp, render_preview};
use picasa_ui::grid::GridLayout;

fn main() {
    let mut photos = 20usize;
    let mut rows = 50_000usize;
    let mut real_dir: Option<std::path::PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--photos" => photos = args.next().and_then(|v| v.parse().ok()).unwrap_or(photos),
            "--rows" => rows = args.next().and_then(|v| v.parse().ok()).unwrap_or(rows),
            "--dir" => real_dir = args.next().map(std::path::PathBuf::from),
            _ => {}
        }
    }

    if let Some(d) = real_dir {
        bench_dir(&d, photos);
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let files = make_jpegs(dir.path(), photos);

    println!("| 指标 | 值 | 说明 |");
    println!("| --- | --- | --- |");

    // ---- 1. DB 打开（空库）----
    let t = Instant::now();
    let db_path = dir.path().join("bench.sqlite");
    let db = Db::open(&db_path).expect("open db");
    let open_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!("| 打开空库 | {open_ms:.1} ms | 建 schema + PRAGMA + 迁移检查 |");

    // ---- 2. 首屏分页 ----
    let t = Instant::now();
    let rowsv = build_rows(&db, rows);
    let insert_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!("| 造 {rows} 行（写库） | {insert_ms:.0} ms | 一次性基线，不随使用增长 |");

    let mut p50 = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        let page = db
            .photos_from(None, picasa_db::SortSpec::default(), 200, 0)
            .expect("page");
        assert!(!page.is_empty());
        p50.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "| 首屏 200 行查询 | p50 {:.2} ms / max {:.2} ms | 键集分页，5 万行库 |",
        percentile(&mut p50, 0.50),
        percentile(&mut p50, 1.0)
    );

    // ---- 3. 布局 ----
    let t = Instant::now();
    let g = GridLayout::build(&rowsv, 1400.0, 144.0, true, ViewMode::Grid);
    let grid_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let m = GridLayout::build_in_viewport(&rowsv, 1400.0, 900.0, 144.0, true, ViewMode::MasonryV);
    let masonry_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "| 布局 5 万行（方格 / 纵瀑布） | {grid_ms:.1} / {masonry_ms:.1} ms | 全量建；实际只建视口窗口 |"
    );
    println!(
        "| 网格几何自检 | cols {} / rows {} / total_h {:.0} | 确认不是空跑 |",
        g.cols,
        m.groups.len(),
        m.total_h
    );

    // ---- 4. 缩略图解码 → 256 ----
    let mut t256 = Vec::new();
    for path in &files {
        let t = Instant::now();
        let (bytes, w, h) = picasa_imaging::thumb_from_file(path, 256).expect("thumb");
        assert!(bytes.len() > 100 && w > 0 && h > 0);
        t256.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let tb = files.len() as f64;
    println!(
        "| 缩略图 {tb:.0} 张（4000×3000 JPEG → 256） | p50 {:.1} ms / p95 {:.1} ms | 单元：解码 + 缩放 + 编码 |",
        percentile(&mut t256, 0.50),
        percentile(&mut t256, 0.95)
    );

    // ---- 5. 查看器「适应窗口」----
    let mut tview = Vec::new();
    for path in files.iter().take(6) {
        let t = Instant::now();
        let img = picasa_imaging::decode_oriented(path).expect("decode");
        let _ = render_preview(&img, &[], 1400);
        tview.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "| 查看器翻页（解码 + 缩到 1400） | p50 {:.0} ms | 未命中预取时的一次完整代价 |",
        percentile(&mut tview, 0.50)
    );

    // ---- 6. 编辑台预览 ----
    let src = picasa_imaging::decode_oriented(&files[0]).expect("decode");
    let ops = [
        EditOp::Contrast(0.2),
        EditOp::Saturation(0.3),
        EditOp::FillLight(0.25),
        EditOp::Sharpen(0.4),
        EditOp::Sepia(0.5),
    ];
    let mut tprev = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let _ = render_preview(&src, &ops, 1400);
        tprev.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "| 编辑台预览（5 条指令 → 1400） | p50 {:.0} ms | 每次改滑杆都要付一次 |",
        percentile(&mut tprev, 0.50)
    );

    drop(db);
    std::fs::remove_dir_all(dir.path()).ok();
}

fn percentile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((v.len() - 1) as f64 * p).round() as usize;
    v[idx]
}

fn build_rows(db: &Db, rows: usize) -> Vec<picasa_db::PhotoRow> {
    // 均匀摊到 200 个目录，每个目录**一次** apply_scan：apply_scan 是按目录整批
    // 落库的，一个目录调 10 次等于让它在库里做 10 遍 stale 清理，比插 5 万行还贵。
    const DIRS: usize = 200;
    let root = db.upsert_root("/bench", 0, false).unwrap();
    let per_dir = rows.div_ceil(DIRS);
    for d in 0..DIRS {
        let path = format!("/bench/d{d:03}");
        let fid = db.upsert_folder(&path, &path, None).unwrap();
        db.set_folder_root(fid, root, None).unwrap();
        let items: Vec<PhotoInput> = (0..per_dir)
            .map(|i| {
                let k = d * per_dir + i;
                PhotoInput {
                    name: format!("p{d:03}_{k:06}.jpg"),
                    name_key: format!("p{d:03}_{k:06}.jpg"),
                    size_bytes: 1_000_000,
                    mtime_ns: k as i64 * 1_000_000_000,
                    width: Some(4000),
                    height: Some(3000),
                    orientation: Some(1),
                    taken_at: Some(1_600_000_000 + k as i64),
                    taken_at_src: 1,
                    format: 1,
                }
            })
            .collect();
        db.apply_scan(fid, &path, &items, 0).unwrap();
    }
    db.photos_from(None, picasa_db::SortSpec::default(), rows, 0)
        .unwrap()
}

fn make_jpegs(dir: &std::path::Path, n: usize) -> Vec<std::path::PathBuf> {
    let sub = dir.join("photos");
    std::fs::create_dir_all(&sub).unwrap();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let img = image::RgbImage::from_fn(4000, 3000, |x, y| {
            image::Rgb([
                ((x + i as u32 * 7) % 256) as u8,
                ((y * 3 + i as u32 * 11) % 256) as u8,
                128,
            ])
        });
        let path = sub.join(format!("{i:03}.jpg"));
        img.save(&path).unwrap();
        out.push(path);
    }
    out
}

/// `--dir`：对真实目录里的前 `n` 张图测三段纯 CPU 代价。
///
/// 只读文件、不写任何东西；解码失败（畸形/不支持）会被跳过并计数，
/// 不让一张坏图把整轮基线带偏。
fn bench_dir(dir: &std::path::Path, n: usize) {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .expect("读目录")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "heic" | "heif" | "avif"
            )
        })
        .collect();
    files.sort();
    files.truncate(n);
    println!("| 指标 | 值 | 说明 |");
    println!("| --- | --- | --- |");
    println!(
        "| 样本 | {} 张（{}） | 真实文件，只读 |",
        files.len(),
        dir.display()
    );

    let mut probe = Vec::new();
    let mut thumb = Vec::new();
    let mut view = Vec::new();
    let mut failed = 0usize;
    for path in &files {
        let t = Instant::now();
        let _ = picasa_imaging::probe_dims_cheap(path);
        probe.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        match picasa_imaging::thumb_from_file(path, 256) {
            Ok((b, w, h)) => {
                assert!(b.len() > 100 && w > 0 && h > 0);
                thumb.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            Err(_) => failed += 1,
        }

        let t = Instant::now();
        if let Ok(img) = picasa_imaging::decode_oriented(path) {
            let _ = render_preview(&img, &[], 1400);
            view.push(t.elapsed().as_secs_f64() * 1000.0);
        }
    }
    println!(
        "| 探测宽高（廉价路径） | p50 {:.2} ms / p95 {:.2} ms | 只读文件头；HEIC 不解全图 |",
        percentile(&mut probe, 0.50),
        percentile(&mut probe, 0.95)
    );
    println!(
        "| 缩略图 → 256 | p50 {:.1} ms / p95 {:.1} ms | {} 张成功 / {} 张失败 |",
        percentile(&mut thumb, 0.50),
        percentile(&mut thumb, 0.95),
        thumb.len(),
        failed
    );
    println!(
        "| 查看器 → 1400 | p50 {:.1} ms / p95 {:.1} ms | 全解 + 缩放，未命中预取时的代价 |",
        percentile(&mut view, 0.50),
        percentile(&mut view, 0.95)
    );
}

//! # M6 P0 · 面向使用场景的端到端测试
//!
//! 单元测试锁的是「函数对不对」，这里锁的是**用户实际会做的事**：
//!
//! | 场景 | 用户动作 | 判据 |
//! |------|----------|------|
//! | S1 | 直接打开一个大目录（不走索引） | 边扫边出图、左栏树旁张数是子树的完整数 |
//! | S2 | 连续翻页 | 不黑帧：换页保留上一张的纹理 |
//! | S3 | 点「100%」看细节 | 读数诚实：真原像素说 100%，降采样说清楚 |
//! | S4 | 外接盘拔掉后再看已索引照片 | 信息栏仍显示完整参数（读索引库，不碰文件） |
//!
//! 这些断言失败对应的都是用户能一眼看出来的问题，不是内部实现细节。

use std::path::{Path, PathBuf};

use picasa_db::{Db, PhotoExif, PhotoRow};
use picasa_ui::viewer::{self, Viewer};

/// 写一张真实 JPEG（尺寸可控），返回路径。
fn write_jpeg(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
    });
    img.save(&path).unwrap();
    path
}

fn photo_row(id: i64, folder: &Path, name: &str, taken: Option<i64>) -> PhotoRow {
    PhotoRow {
        id,
        folder_id: 1,
        folder_path: folder.to_string_lossy().to_string(),
        name: name.to_string(),
        size_bytes: 1,
        mtime_ns: 0,
        width: Some(200),
        height: Some(100),
        orientation: Some(1),
        taken_at: taken,
        taken_at_src: 0,
        thumb_state: 1,
        decoder_ver: 1,
        eff_taken_at: taken.unwrap_or(0),
        starred: false,
        rating: 0,
        flag: false,
    }
}

// ── S1：直接打开大目录，边扫边出图，树旁张数是子树完整数 ──────────────

#[test]
fn s1_direct_scan_streams_and_counts_subtree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("2026春");
    // 根 2 张 + a 3 张 + a/b 4 张 = 9 张，其中 root 子树全部 9 张
    write_jpeg(&root, "r1.jpg", 40, 30);
    write_jpeg(&root, "r2.jpg", 40, 30);
    for i in 0..3 {
        write_jpeg(&root.join("a"), &format!("a{i}.jpg"), 40, 30);
    }
    for i in 0..4 {
        write_jpeg(&root.join("a").join("b"), &format!("b{i}.jpg"), 40, 30);
    }

    // 全树扫描（默认深度 = u32::MAX），流式回调应至少回 1 批。
    let mut batches = 0usize;
    let mut rows = Vec::new();
    let scan = picasa_core::direct::scan_direct_streaming(
        &root,
        u32::MAX,
        20_000,
        || false,
        |b| {
            batches += 1;
            rows.extend(b.rows);
        },
    );

    assert_eq!(rows.len(), 9, "全树 9 张都要扫到（含子目录）");
    assert!(
        scan.rows.is_empty(),
        "流式模式下 Done 不再重复携带全表（有 {} 张），避免内存翻倍",
        scan.rows.len()
    );
    assert!(batches >= 1, "流式至少回 1 批");

    // 左栏树旁的数量 = 整棵子树，而不是直接子文件。
    let sub = picasa_core::direct::count_images_recursive(&root.join("a"), 20_000);
    assert_eq!(sub, 7, "a 子树 = 3 + b 的 4 = 7");
    let top = picasa_core::direct::count_images_recursive(&root, 20_000);
    assert_eq!(top, 9);
}

// ── S1b：照片截断了，左栏文件夹也必须完整 ──────────────────────────

#[test]
fn s1b_folder_tree_survives_photo_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("大图库");
    // 4 个子目录各 5 张 = 20 张，照片上限设 6 张。
    for d in 0..4 {
        for i in 0..5 {
            write_jpeg(
                &root.join(format!("d{d}")),
                &format!("p{i}.jpg"),
                20,
                15,
            );
        }
    }

    let mut rows = 0usize;
    let scan = picasa_core::direct::scan_direct_streaming(
        &root,
        u32::MAX,
        6,
        || false,
        |b| rows += b.rows.len(),
    );

    assert_eq!(rows, 6, "照片只收前 6 张（内存保护）");
    assert!(scan.truncated, "到达上限必须标记截断");
    assert_eq!(scan.top_subdirs.len(), 4, "4 个子文件夹一个都不能少");
    let counts: std::collections::HashMap<_, _> = scan.dir_counts.into_iter().collect();
    for d in 0..4 {
        let shown = scan
            .top_subdirs
            .iter()
            .filter(|(n, _)| n == &format!("d{d}"))
            .count();
        assert_eq!(shown, 1, "子目录 d{d} 应出现在树里");
    }
    assert!(
        counts.values().all(|&n| n == 5),
        "每个子目录的张数都应是完整的 5 张，而不是被上限截断：{counts:?}"
    );
}

// ── S2：连续翻页不黑帧（换页保留上一张纹理） ────────────────────────

#[test]
fn s2_paging_keeps_previous_frame_to_avoid_black_flicker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("album");
    let mut v = Viewer::new(0);
    let a = photo_row(1, &dir, "a.jpg", Some(1_000));
    let b = photo_row(2, &dir, "b.jpg", Some(2_000));

    // 第一张已解码上屏。
    v.loaded_id = Some(a.id);
    v.requested_id = Some(a.id);
    v.tex_scale = 1.0;

    // 用户按 → 翻到第二张。
    v.jump_to(1);

    // 关键：旧纹理必须留着占位，否则「清空 → 等解码」之间是黑屏。
    assert_eq!(
        v.loaded_id,
        Some(a.id),
        "换页时不能清 loaded_id，否则会黑一帧"
    );
    assert_ne!(
        v.requested_id,
        v.loaded_id,
        "requested_id 指向新图，loaded_id 仍是旧图 = 旧图占位中"
    );
    // 缩放要回到「适合」，用户翻页后不该继承上一张的手动缩放。
    assert!(v.fit_pending || !v.user_zoomed);
    let _ = b;
}

// ── S3：100% 读数诚实（真原像素 / 已降采样） ──────────────────────

#[test]
fn s3_zoom_readout_is_honest() {
    // 点「100%」、纹理就是原图 → 就说 100%。
    assert_eq!(viewer::zoom_readout(false, true, 1.0, 1.0), "100%");
    // 超大图被降采样 → 必须说清楚，不能冒充 100%。
    let s = viewer::zoom_readout(false, true, 1.0, 0.5);
    assert!(s.contains("100%"), "仍要告诉用户这是 100% 视角：{s}");
    assert!(s.contains("已降采样"), "必须承认降采样：{s}");
    // 未手动缩放 → 「适合」。
    assert_eq!(viewer::zoom_readout(true, false, 1.0, 1.0), "适合");
}

// ── S4：外接盘拔掉后，信息栏仍完整（读索引库，不碰文件） ─────────────

#[test]
fn s4_exif_survives_when_photo_is_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("离线相册");
    let path = write_jpeg(&dir, "p.jpg", 64, 48);

    let db = Db::open(tmp.path().join("lib.sqlite")).unwrap();
    // 先按真实入库路径登记 root/folder/photos，拿到真实 photo_id。
    let root = db.upsert_root(&dir.to_string_lossy(), 0, false).unwrap();
    let fid = db.upsert_folder(&dir.to_string_lossy(), &dir.to_string_lossy(), None).unwrap();
    db.set_folder_root(fid, root, None).unwrap();
    db.apply_scan(
        fid,
        &dir.to_string_lossy(),
        &[picasa_db::PhotoInput {
            name: "p.jpg".into(),
            name_key: "p.jpg".into(),
            size_bytes: 1,
            mtime_ns: 1_000_000_000,
            width: Some(64),
            height: Some(48),
            orientation: Some(1),
            taken_at: Some(1_700_000_000),
            taken_at_src: 0,
            format: 1,
        }],
        0,
    )
    .unwrap();
    let row = db
        .photos(Some(&[fid]), picasa_db::SortSpec::default(), 10)
        .unwrap()
        .into_iter()
        .next()
        .expect("刚登记的照片应该在库里");
    // 模拟「已入库并回填完成」。
    db.set_photo_exif(
        row.id,
        &PhotoExif {
            camera_make: Some("SONY".into()),
            camera_model: Some("ILCE-7M3".into()),
            lens_model: Some("FE 35mm F1.8".into()),
            focal_length: Some("35 mm".into()),
            f_number: Some("f/1.8".into()),
            exposure_time: Some("1/250 s".into()),
            iso: Some("ISO 100".into()),
            color_space: Some("sRGB".into()),
            gps: Some("31.23°N, 121.47°E".into()),
            status: 1,
            error: None,
        },
    )
    .unwrap();

    // 用户拔掉外接盘：文件真的不在了。
    std::fs::remove_file(&path).unwrap();
    assert!(!path.exists());

    let cached = db.photo_exif(row.id).unwrap();
    let (summary, status) = viewer::exif_view(&row, Some(&cached));

    assert_eq!(status, "读取成功（索引库）");
    assert_eq!(summary.make.as_deref(), Some("SONY"));
    assert_eq!(summary.model.as_deref(), Some("ILCE-7M3"));
    assert_eq!(
        summary.color_space.as_deref(),
        Some("sRGB"),
        "v10 新增的色彩空间必须能离线读到"
    );
    assert_eq!(
        summary.gps.as_deref(),
        Some("31.23°N, 121.47°E"),
        "v10 新增的 GPS 必须能离线读到"
    );

    // 没回填的照片：如实说「未解析」，不编造参数。
    let (empty, st) = viewer::exif_view(&row, None);
    assert_eq!(st, "未入库");
    assert!(empty.make.is_none());
}

// ── S15：评分与旗标（v11）────────────────────────────────────────────

fn rating_photo(name: &str) -> picasa_db::PhotoInput {
    picasa_db::PhotoInput {
        name: name.to_string(),
        name_key: name.to_ascii_lowercase(),
        size_bytes: 1000,
        mtime_ns: 1_000_000_000,
        width: Some(20),
        height: Some(15),
        orientation: Some(1),
        taken_at: Some(1000),
        taken_at_src: 0,
        format: 1,
    }
}

#[test]
fn s15_rating_and_flag_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let db = picasa_db::Db::open(tmp.path().join("lib.sqlite")).unwrap();
    let root = db.upsert_root("/photos", 0, false).unwrap();
    let fid = db.upsert_folder("/photos", "/photos", None).unwrap();
    db.set_folder_root(fid, root, None).unwrap();
    db.apply_scan(
        fid,
        "/photos",
        &[rating_photo("a.jpg"), rating_photo("b.jpg")],
        0,
    )
    .unwrap();
    let ids: Vec<i64> = db
        .photos(None, Default::default(), 10)
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(ids.len(), 2);

    // 默认未评分、无旗标
    assert_eq!(db.rating_flag_of(ids[0]).unwrap(), (0, false));

    // 打分 + 旗标
    db.set_rating(&ids[..1], 4).unwrap();
    db.set_flag(&ids[..1], true).unwrap();
    assert_eq!(db.rating_flag_of(ids[0]).unwrap(), (4, true));
    // 另一张不受影响
    assert_eq!(db.rating_flag_of(ids[1]).unwrap(), (0, false));

    // 越界夹紧；清除评分
    db.set_rating(&ids[..1], 9).unwrap();
    assert_eq!(db.rating_flag_of(ids[0]).unwrap().0, 5);
    db.set_rating(&ids[..1], 0).unwrap();
    assert_eq!(db.rating_flag_of(ids[0]).unwrap().0, 0);

    // 重新查列表能读回（photo_cols / map_photo 下标对得上）
    let rows = db.photos(None, Default::default(), 10).unwrap();
    let a = rows.iter().find(|p| p.id == ids[0]).unwrap();
    assert_eq!(a.rating, 0);
    assert!(a.flag);
    // 降级探测：迁移失败回退的旧库没有这两列时也必须能读（不能 no such column）
    assert!(db.has_rating_column_for_test());
}

//! M6.1 直读模式的顶栏口径。
//!
//! 直读时 `view` 还停在上一个索引视图上（用户从「梵高」点进 Downloads 的
//! 某个文件夹，`View::Folder(梵高)` 并没有变），如果标题照抄 `view_title`，
//! 就会出现「标题写着梵高、网格里是 Downloads 的照片」。标题与面包屑必须
//! 跟着磁盘目录走，离开直读后再回到索引口径。

use picasa_core::library::View;
use picasa_core::{AppPaths, Library};
use picasa_db::Db;

struct Fixture {
    _tmp: tempfile::TempDir,
    lib: Library,
    dir: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = AppPaths::resolve();
    paths.support = tmp.path().join("support");
    paths.preferences = tmp.path().join("prefs");
    paths.caches = tmp.path().join("caches");
    paths.logs = tmp.path().join("logs");
    paths.ensure().unwrap();

    // 建库（schema），然后按真实尺寸造一个直读目录。
    let db = Db::open(paths.db_file()).unwrap();
    drop(db);
    let dir = tmp.path().join("未命名文件夹");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.jpg"), b"fake").unwrap();

    let lib = Library::open(paths).unwrap();
    Fixture {
        _tmp: tmp,
        lib,
        dir,
    }
}

#[test]
fn direct_root_title_and_breadcrumb_follow_the_directory() {
    let mut f = fixture();
    f.lib.enter_direct_root(&f.dir).unwrap();

    assert_eq!(f.lib.view_title(), "未命名文件夹", "标题 = 磁盘目录名");
    assert_eq!(
        f.lib.view_breadcrumb(),
        vec![
            ("图库".to_string(), None),
            ("未命名文件夹".to_string(), None)
        ],
        "面包屑只有「图库 / 目录名」——磁盘目录没有 DB 祖先链"
    );
}

#[test]
fn leaving_direct_restores_the_indexed_title() {
    let mut f = fixture();
    f.lib.enter_direct_root(&f.dir).unwrap();
    f.lib.set_view(View::All).unwrap();

    assert!(
        f.lib.direct_root_path().is_none(),
        "set_view 必须把直读根清掉"
    );
    assert_eq!(f.lib.view_title(), "所有照片");
    assert_eq!(f.lib.view_breadcrumb(), vec![("图库".to_string(), None)]);
}

//! OP-12：部分失败也发布，但**不静默**。
//!
//! 这里只钉两件产品语义（扫描器怎么数失败项由 `scanner.rs` 的单测管）：
//! 1. 失败记账要一直留着，直到**下一次干净扫描**收尾才撤——否则用户看不到
//!    「库里少了什么」，重扫也就无从谈起；
//! 2. 底栏那行文案要分清「目录读不了」和「文件读不了」。

use picasa_core::library::ScanIssues;
use picasa_core::{AppPaths, CoreEvent, Library};
use picasa_db::Db;

fn fixture() -> (tempfile::TempDir, Library) {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = AppPaths::resolve();
    paths.support = tmp.path().join("support");
    paths.preferences = tmp.path().join("prefs");
    paths.caches = tmp.path().join("caches");
    paths.logs = tmp.path().join("logs");
    paths.ensure().unwrap();
    let db = Db::open(paths.db_file()).unwrap();
    drop(db);
    let lib = Library::open(paths).unwrap();
    (tmp, lib)
}

fn issues() -> CoreEvent {
    CoreEvent::ScanIssues {
        root: "/photos/2026".into(),
        denied: 3,
        unreadable: 9,
        sample: vec!["/photos/2026/locked".into()],
    }
}

#[test]
fn failure_note_survives_the_batch_that_produced_it() {
    let (_tmp, mut lib) = fixture();
    lib.apply_event(CoreEvent::ScanStarted { roots: 1 });
    lib.apply_event(issues());
    assert!(lib.scan_issues.is_some(), "扫描中就要能读到记账");

    // 本批收尾：失败记账**不能**在这里被清掉——用户正好在这时看底栏。
    lib.apply_event(CoreEvent::ScanFinished {
        dirs: 4,
        photos: 120,
        secs: 1.5,
    });
    let note = lib.scan_issues.clone().expect("收尾后仍要保留");
    assert_eq!(note.total(), 12);
    assert_eq!(note.line(), "3 个目录、9 个文件读不了");
}

#[test]
fn a_clean_batch_clears_the_previous_note() {
    let (_tmp, mut lib) = fixture();
    lib.apply_event(CoreEvent::ScanStarted { roots: 1 });
    lib.apply_event(issues());
    lib.apply_event(CoreEvent::ScanFinished {
        dirs: 4,
        photos: 120,
        secs: 1.5,
    });
    assert!(lib.scan_issues.is_some());

    // 下一次扫描完全成功 → 旧的记账作废，底栏不该再挂着上一批的失败。
    lib.apply_event(CoreEvent::ScanStarted { roots: 1 });
    lib.apply_event(CoreEvent::ScanFinished {
        dirs: 4,
        photos: 120,
        secs: 1.2,
    });
    assert!(lib.scan_issues.is_none(), "干净的一批要撤掉旧记账");
}

#[test]
fn the_status_line_names_which_kind_failed() {
    let only_dirs = ScanIssues {
        root: "/a".into(),
        denied: 2,
        unreadable: 0,
        sample: vec![],
    };
    assert_eq!(only_dirs.line(), "2 个目录读不了");

    let only_files = ScanIssues {
        root: "/a".into(),
        denied: 0,
        unreadable: 5,
        sample: vec![],
    };
    assert_eq!(only_files.line(), "5 个文件读不了");
}

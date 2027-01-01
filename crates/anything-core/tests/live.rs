//! M2 端到端验证：在真实卷上启动 LiveIndex，创建/重命名/移动/删除文件，
//! 确认 USN 监控线程把变更增量应用到索引（需要管理员权限；无权限时跳过）。

use std::fs;
use std::time::{Duration, Instant};

use anything_core::live::{LiveConfig, LiveIndex};
use anything_core::search::{parse_scope, search_filename, SearchOptions};

fn wait_for<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 测试目录守卫：无论断言是否失败都清理临时目录
struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn live_usn_reflects_create_rename_move_delete() {
    let tmp = std::env::temp_dir();
    let drive = tmp
        .to_string_lossy()
        .chars()
        .next()
        .unwrap_or('C')
        .to_ascii_uppercase();
    let cfg = LiveConfig {
        poll_interval: Duration::from_millis(100),
        rescan_interval: Duration::from_secs(300),
    };
    let live = LiveIndex::start(cfg, None);
    let has_drive = live.with_index(|idx| idx.volume_pos(drive).is_some());
    if !has_drive {
        eprintln!("跳过：卷 {}: 未被索引（需要管理员权限）", drive);
        return;
    }

    let base = tmp.join(format!(
        "anything_live_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&base).unwrap();
    let _guard = TempDir(base.clone());
    let scope = vec![parse_scope(&base.to_string_lossy()).unwrap()];
    let opts = SearchOptions {
        scope,
        limit: 0,
        ..SearchOptions::default()
    };

    // 1. 新建文件
    let f1 = base.join("live_alpha_1.txt");
    fs::write(&f1, b"hello").unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("live_alpha_1", &opts).total_matches == 1
        }),
        "新建文件未被 USN 更新到索引"
    );

    // 2. 重命名
    let f2 = base.join("live_beta_2.txt");
    fs::rename(&f1, &f2).unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("live_alpha_1", &opts).total_matches == 0
                && live.search("live_beta_2", &opts).total_matches == 1
        }),
        "重命名未被 USN 更新到索引"
    );

    // 3. 新建子目录并在其中建文件
    let sub = base.join("subdir_live");
    fs::create_dir(&sub).unwrap();
    let f3 = sub.join("live_gamma_3.txt");
    fs::write(&f3, b"x").unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("live_gamma_3", &opts).total_matches == 1
        }),
        "子目录内新建文件未被索引"
    );
    let path_ok = live.with_index(|idx| {
        let out = search_filename(idx, "live_gamma_3", &opts);
        out.hits
            .first()
            .map(|h| idx.path(h.volume as usize, h.entry as usize))
            .map(|p| p.ends_with("\\subdir_live\\live_gamma_3.txt"))
            .unwrap_or(false)
    });
    assert!(path_ok, "新建文件路径解析不正确");

    // 4. 移动（改名 + 换父目录）
    let f4 = base.join("live_delta_4.txt");
    fs::rename(&f3, &f4).unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("live_gamma_3", &opts).total_matches == 0
                && live.search("live_delta_4", &opts).total_matches == 1
        }),
        "移动文件未被 USN 更新到索引"
    );
    let moved_path_ok = live.with_index(|idx| {
        let out = search_filename(idx, "live_delta_4", &opts);
        out.hits
            .first()
            .map(|h| idx.path(h.volume as usize, h.entry as usize))
            .map(|p| p.ends_with("\\live_delta_4.txt"))
            .unwrap_or(false)
    });
    assert!(moved_path_ok, "移动后的文件路径不正确");

    // 5. 删除文件与目录
    fs::remove_file(&f2).unwrap();
    fs::remove_file(&f4).unwrap();
    fs::remove_dir_all(&sub).unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("live_beta_2", &opts).total_matches == 0
                && live.search("live_delta_4", &opts).total_matches == 0
        }),
        "删除未被 USN 更新到索引"
    );
    assert!(
        wait_for(Duration::from_secs(10), || {
            live.search("subdir_live", &opts).total_matches == 0
        }),
        "删除的目录未被移除"
    );
}

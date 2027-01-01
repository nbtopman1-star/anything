//! 实时索引：后台线程轮询各卷的 USN 日志，把变更增量应用到内存索引。
//!
//! - 每个卷记录 Journal ID 与下一条 USN 游标，默认每秒轮询一次
//! - 日志 ID 变化、游标回绕（< FirstUsn 或 > NextUsn）、日志消失或读取失败 → 整卷重扫
//! - 卷离线 → 移除该卷条目并标记离线，恢复后重扫
//! - 卷没有启用 USN 日志 → 不擅自开启，退化为定时整卷重扫（默认 5 分钟）

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::index::{Index, VolumeIndex};
use crate::mft;
use crate::search::{search_filename, SearchOptions, SearchOutcome};
use crate::usn::{self, UsnJournal, UsnReadError};

#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// USN 日志轮询间隔
    pub poll_interval: Duration,
    /// 无 USN 日志的卷的定时整卷重扫间隔
    pub rescan_interval: Duration,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            poll_interval: Duration::from_millis(500),
            rescan_interval: Duration::from_secs(300),
        }
    }
}

/// 监控线程产出的事件（供 CLI 展示 / GUI 刷新）。
#[derive(Clone, Debug)]
pub enum LiveEvent {
    Created { drive: char, path: String },
    Renamed { drive: char, old_path: String, new_path: String },
    Deleted { drive: char, path: String },
    Rescan { drive: char, reason: String, entries: usize, elapsed_ms: f64 },
    Offline { drive: char, reason: String },
    Online { drive: char, entries: usize, elapsed_ms: f64 },
    Error { drive: Option<char>, message: String },
}

pub type EventCallback = Box<dyn Fn(LiveEvent) + Send + Sync>;

enum Mode {
    Journal { id: u64, next_usn: i64 },
    NoJournal { last_rescan: Instant },
}

struct VolumeState {
    drive: char,
    online: bool,
    mode: Mode,
    needs_rescan: bool,
    /// 已收到 RENAME_OLD_NAME 但尚未收到 RENAME_NEW_NAME 的待配对改名
    pending_rename: Option<(u64, String)>,
}

#[derive(Clone, Debug)]
struct UsnChange {
    frn: u64,
    parent_frn: u64,
    attrs: u32,
    reason: u32,
    name: String,
}

type Emit = Arc<dyn Fn(LiveEvent) + Send + Sync>;

/// 带后台 USN 监控线程的实时索引。读操作通过 `search` / `with_index` 获取短读锁。
pub struct LiveIndex {
    index: Arc<RwLock<Index>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LiveIndex {
    /// 构建初始索引并启动监控线程。返回前已把扫描期间发生的 USN 变更重放完毕。
    pub fn start(config: LiveConfig, on_event: Option<EventCallback>) -> LiveIndex {
        let emit: Emit = match on_event {
            Some(cb) => Arc::new(cb),
            None => Arc::new(|_| {}),
        };
        let drives = mft::list_fixed_ntfs_volumes();

        // 先取每个卷的日志游标，再扫描 MFT，最后重放游标之后的变更：扫描期间的变化不会漏
        let mut cursors: Vec<(char, Option<UsnJournal>)> = Vec::with_capacity(drives.len());
        for &d in &drives {
            let j = usn::query_journal(d).ok().flatten();
            cursors.push((d, j));
        }

        let mut index = Index::build_all();
        let mut states: Vec<VolumeState> = Vec::with_capacity(drives.len());
        let mut initial_events: Vec<LiveEvent> = Vec::new();

        for (drive, j) in cursors {
            let Some(vol) = index.volumes.iter_mut().find(|v| v.drive == drive) else {
                // 初始构建失败：标记离线，监控线程会持续重试
                states.push(VolumeState {
                    drive,
                    online: false,
                    mode: Mode::NoJournal {
                        last_rescan: Instant::now(),
                    },
                    needs_rescan: false,
                    pending_rename: None,
                });
                continue;
            };
            match j {
                Some(j) => {
                    let mut st = VolumeState {
                        drive,
                        online: true,
                        mode: Mode::Journal {
                            id: j.id,
                            next_usn: j.next_usn,
                        },
                        needs_rescan: false,
                        pending_rename: None,
                    };
                    match read_changes(drive, j.id, j.next_usn) {
                        Ok((new_next, changes)) => {
                            apply_changes(
                                Arc::make_mut(vol),
                                drive,
                                &changes,
                                &mut st.pending_rename,
                                &mut initial_events,
                            );
                            if let Mode::Journal { next_usn, .. } = &mut st.mode {
                                *next_usn = new_next;
                            }
                        }
                        Err(_) => st.needs_rescan = true,
                    }
                    states.push(st);
                }
                None => states.push(VolumeState {
                    drive,
                    online: true,
                    mode: Mode::NoJournal {
                        last_rescan: Instant::now(),
                    },
                    needs_rescan: false,
                    pending_rename: None,
                }),
            }
        }

        for ev in initial_events {
            emit(ev);
        }

        let index = Arc::new(RwLock::new(index));
        let stop = Arc::new(AtomicBool::new(false));
        let index2 = Arc::clone(&index);
        let stop2 = Arc::clone(&stop);
        let emit2 = Arc::clone(&emit);
        let handle = std::thread::Builder::new()
            .name("anything-usn-monitor".into())
            .spawn(move || monitor_loop(config, index2, stop2, states, emit2))
            .expect("启动 USN 监控线程失败");
        LiveIndex {
            index,
            stop,
            handle: Some(handle),
        }
    }

    /// 在索引读锁下执行文件名搜索。
    pub fn search(&self, query: &str, opts: &SearchOptions) -> SearchOutcome {
        let guard = self.index.read().unwrap_or_else(|e| e.into_inner());
        search_filename(&guard, query, opts)
    }

    /// 在索引读锁下访问索引。
    pub fn with_index<R>(&self, f: impl FnOnce(&Index) -> R) -> R {
        let guard = self.index.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// 获取索引句柄的克隆（供内容扫描快照 / 界面在锁外读取索引）。
    pub fn index_handle(&self) -> Arc<RwLock<Index>> {
        Arc::clone(&self.index)
    }

    /// 停止监控线程并等待其退出（`Drop` 时也会调用）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LiveIndex {
    fn drop(&mut self) {
        self.stop();
    }
}

fn monitor_loop(
    config: LiveConfig,
    index: Arc<RwLock<Index>>,
    stop: Arc<AtomicBool>,
    mut states: Vec<VolumeState>,
    emit: Emit,
) {
    while !stop.load(Ordering::Relaxed) {
        for st in states.iter_mut() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            poll_volume(st, &config, &index, &emit);
        }
        // 分段睡眠以便及时响应停止信号
        let mut slept = Duration::ZERO;
        while slept < config.poll_interval && !stop.load(Ordering::Relaxed) {
            let step = Duration::from_millis(50).min(config.poll_interval - slept);
            std::thread::sleep(step);
            slept += step;
        }
    }
}

fn poll_volume(st: &mut VolumeState, config: &LiveConfig, index: &RwLock<Index>, emit: &Emit) {
    if !st.online {
        try_bring_online(st, index, emit);
        return;
    }
    if st.needs_rescan {
        rescan(st, index, emit, "日志回绕或重建");
        return;
    }
    match &mut st.mode {
        Mode::Journal { id, next_usn } => {
            let journal = match usn::query_journal(st.drive) {
                Ok(Some(j)) => j,
                Ok(None) => {
                    rescan(st, index, emit, "USN 日志不存在");
                    return;
                }
                Err(e) => {
                    mark_offline(st, index, emit, &format!("{}", e));
                    return;
                }
            };
            if journal.id != *id {
                rescan(st, index, emit, "USN 日志 ID 变化");
                return;
            }
            if *next_usn < journal.first_usn || *next_usn > journal.next_usn {
                rescan(st, index, emit, "USN 日志回绕");
                return;
            }
            if *next_usn == journal.next_usn {
                return; // 无新记录
            }
            // 该卷快照正被内容扫描持有（Arc 引用计数 > 1）：暂缓应用，游标不前移，
            // 扫描结束后下一次轮询会一次性补齐这段时间的全部变更。
            {
                let guard = index.read().unwrap_or_else(|e| e.into_inner());
                if guard
                    .volumes
                    .iter()
                    .any(|v| v.drive == st.drive && Arc::strong_count(v) > 1)
                {
                    return;
                }
            }
            match read_changes(st.drive, journal.id, *next_usn) {
                Ok((new_next, changes)) => {
                    let mut events = Vec::new();
                    {
                        let mut guard = index.write().unwrap_or_else(|e| e.into_inner());
                        if let Some(vol) = guard.volumes.iter_mut().find(|v| v.drive == st.drive) {
                            apply_changes(
                                Arc::make_mut(vol),
                                st.drive,
                                &changes,
                                &mut st.pending_rename,
                                &mut events,
                            );
                        }
                    }
                    *next_usn = new_next;
                    for ev in events {
                        emit(ev);
                    }
                }
                Err(UsnReadError::Wrapped(_)) | Err(UsnReadError::NoJournal(_)) => {
                    rescan(st, index, emit, "USN 读取失败（日志回绕或删除）");
                }
                Err(UsnReadError::Io(code)) => {
                    // 打不开卷通常是卷离线；否则只报告错误、下轮重试
                    if mft::open_volume(st.drive).is_err() {
                        mark_offline(st, index, emit, &format!("Win32 错误码 {code}"));
                    } else {
                        emit(LiveEvent::Error {
                            drive: Some(st.drive),
                            message: format!("读取 USN 日志失败（Win32 错误码 {code}）"),
                        });
                    }
                }
            }
        }
        Mode::NoJournal { last_rescan } => {
            if last_rescan.elapsed() >= config.rescan_interval {
                rescan(st, index, emit, "定时重扫（无 USN 日志）");
            }
        }
    }
}

/// 卷离线后的恢复尝试：能重新打开并建好索引则上线。
fn try_bring_online(st: &mut VolumeState, index: &RwLock<Index>, emit: &Emit) {
    let drive = st.drive;
    let journal_before = match usn::query_journal(drive) {
        Ok(j) => j,
        Err(_) => return, // 仍然不可访问
    };
    let t0 = Instant::now();
    let mut vol = match VolumeIndex::build(drive) {
        Ok(v) => v,
        Err(_) => return,
    };
    let mut events = Vec::new();
    st.pending_rename = None;
    let mut new_mode = Mode::NoJournal {
        last_rescan: Instant::now(),
    };
    if let Some(j) = journal_before {
        if let Ok((new_next, changes)) = read_changes(drive, j.id, j.next_usn) {
            apply_changes(&mut vol, drive, &changes, &mut st.pending_rename, &mut events);
            new_mode = Mode::Journal {
                id: j.id,
                next_usn: new_next,
            };
        }
    }
    let entries = vol.alive_count();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    {
        let mut guard = index.write().unwrap_or_else(|e| e.into_inner());
        guard.replace_volume(vol);
    }
    st.mode = new_mode;
    st.needs_rescan = false;
    st.online = true;
    emit(LiveEvent::Online {
        drive,
        entries,
        elapsed_ms,
    });
    for ev in events {
        emit(ev);
    }
}

/// 整卷重扫：重新读取 $MFT 构建索引并替换旧卷；先取日志游标、重建后重放期间变更。
fn rescan(st: &mut VolumeState, index: &RwLock<Index>, emit: &Emit, reason: &str) {
    let drive = st.drive;
    let journal_before = match usn::query_journal(drive) {
        Ok(j) => j,
        Err(e) => {
            mark_offline(st, index, emit, &format!("{}", e));
            return;
        }
    };
    let t0 = Instant::now();
    let mut vol = match VolumeIndex::build(drive) {
        Ok(v) => v,
        Err(e) => {
            mark_offline(st, index, emit, &format!("{}", e));
            return;
        }
    };
    let mut events = Vec::new();
    st.pending_rename = None;
    let mut new_mode = Mode::NoJournal {
        last_rescan: Instant::now(),
    };
    if let Some(j) = journal_before {
        match read_changes(drive, j.id, j.next_usn) {
            Ok((new_next, changes)) => {
                apply_changes(&mut vol, drive, &changes, &mut st.pending_rename, &mut events);
                new_mode = Mode::Journal {
                    id: j.id,
                    next_usn: new_next,
                };
            }
            Err(_) => {
                // 无法重放：退化为无日志模式（定时重扫）
            }
        }
    }
    let entries = vol.alive_count();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    {
        let mut guard = index.write().unwrap_or_else(|e| e.into_inner());
        guard.replace_volume(vol);
    }
    st.mode = new_mode;
    st.needs_rescan = false;
    emit(LiveEvent::Rescan {
        drive,
        reason: reason.to_string(),
        entries,
        elapsed_ms,
    });
    for ev in events {
        emit(ev);
    }
}

fn mark_offline(st: &mut VolumeState, index: &RwLock<Index>, emit: &Emit, reason: &str) {
    {
        let mut guard = index.write().unwrap_or_else(|e| e.into_inner());
        guard.remove_volume(st.drive);
    }
    st.online = false;
    st.pending_rename = None;
    emit(LiveEvent::Offline {
        drive: st.drive,
        reason: reason.to_string(),
    });
}

fn read_changes(
    drive: char,
    journal_id: u64,
    start_usn: i64,
) -> Result<(i64, Vec<UsnChange>), UsnReadError> {
    let mut changes = Vec::new();
    let next = usn::read_usn_records(drive, journal_id, start_usn, |frn, parent_frn, attrs, reason, name| {
        changes.push(UsnChange {
            frn,
            parent_frn,
            attrs,
            reason,
            name: String::from_utf16_lossy(name),
        });
    })?;
    Ok((next, changes))
}

/// 把一批 USN 变更依次应用到卷索引。
fn apply_changes(
    vol: &mut VolumeIndex,
    drive: char,
    changes: &[UsnChange],
    pending: &mut Option<(u64, String)>,
    events: &mut Vec<LiveEvent>,
) {
    for r in changes {
        // 重命名前半：记录旧名字，等 RENAME_NEW_NAME 配对
        if r.reason & usn::REASON_RENAME_OLD_NAME != 0
            && r.reason & usn::REASON_RENAME_NEW_NAME == 0
        {
            *pending = Some((r.frn, r.name.clone()));
            continue;
        }
        if r.reason & usn::REASON_RENAME_NEW_NAME != 0 {
            let old = pending
                .take()
                .filter(|(f, _)| *f == r.frn)
                .map(|(_, n)| n);
            if let Some(old_name) = old {
                if let Some(idx) = vol.find_entry(r.frn, &old_name) {
                    let old_path = vol.path_of(idx as usize);
                    vol.rename_entry(idx, r.parent_frn, &r.name);
                    let new_path = vol.path_of(idx as usize);
                    events.push(LiveEvent::Renamed {
                        drive,
                        old_path,
                        new_path,
                    });
                    continue;
                }
            }
            // 没配到旧条目：若新名字不存在则补建（例如旧记录丢失或扫描已看到新名字）
            if vol.find_entry(r.frn, &r.name).is_none() {
                let idx = vol.add_entry(r.frn, r.parent_frn, &r.name, r.attrs);
                events.push(LiveEvent::Created {
                    drive,
                    path: vol.path_of(idx as usize),
                });
            }
            continue;
        }
        if r.reason & usn::REASON_FILE_DELETE != 0 {
            if let Some(idx) = vol.find_entry(r.frn, &r.name) {
                let path = vol.path_of(idx as usize);
                vol.remove_entry(idx);
                events.push(LiveEvent::Deleted { drive, path });
            }
            continue;
        }
        if r.reason & (usn::REASON_FILE_CREATE | usn::REASON_HARD_LINK_CHANGE) != 0 {
            if vol.find_entry(r.frn, &r.name).is_none() {
                let idx = vol.add_entry(r.frn, r.parent_frn, &r.name, r.attrs);
                events.push(LiveEvent::Created {
                    drive,
                    path: vol.path_of(idx as usize),
                });
            }
            continue;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{FLAG_DIR, ROOT_PARENT};

    fn empty_vol(drive: char) -> VolumeIndex {
        VolumeIndex {
            drive,
            frns: Vec::new(),
            parents: Vec::new(),
            name_offs: Vec::new(),
            name_lens: Vec::new(),
            flags: Vec::new(),
            names: Vec::new(),
            sibling: Vec::new(),
            record_map: Vec::new(),
            orphans: 0,
            dirs: 0,
            files: 0,
            reparse: 0,
            deleted: 0,
            records_seen: 0,
            source: "test",
            elapsed: Duration::ZERO,
        }
    }

    fn change(frn: u64, parent: u64, attrs: u32, reason: u32, name: &str) -> UsnChange {
        UsnChange {
            frn,
            parent_frn: parent,
            attrs,
            reason,
            name: name.to_string(),
        }
    }

    #[test]
    fn apply_create_rename_delete() {
        let mut vol = empty_vol('T');
        let mut pending = None;
        let mut events = Vec::new();
        let root = 5u64;
        // 建目录 docs（记录 100）
        let dir_frn = (1u64 << 48) | 100;
        let dir_reason = usn::REASON_FILE_CREATE | usn::REASON_CLOSE;
        apply_changes(
            &mut vol,
            'T',
            &[change(dir_frn, root, 0x10, dir_reason, "docs")],
            &mut pending,
            &mut events,
        );
        assert_eq!(vol.alive_count(), 1);
        assert_eq!(vol.dirs, 1);
        assert!(vol.flags[0] & FLAG_DIR != 0);
        let dir_idx = vol.find_entry(dir_frn, "docs").unwrap();
        assert_eq!(vol.parents[dir_idx as usize], ROOT_PARENT);

        // 在 docs 里建文件 a.txt（记录 101）
        let file_frn = (2u64 << 48) | 101;
        apply_changes(
            &mut vol,
            'T',
            &[change(file_frn, dir_frn, 0x20, dir_reason, "a.txt")],
            &mut pending,
            &mut events,
        );
        assert_eq!(vol.path_of(1), "T:\\docs\\a.txt");

        // 重命名为 b.txt（先 OLD 后 NEW，分两批也成立）
        apply_changes(
            &mut vol,
            'T',
            &[change(
                file_frn,
                dir_frn,
                0x20,
                usn::REASON_RENAME_OLD_NAME,
                "a.txt",
            )],
            &mut pending,
            &mut events,
        );
        assert!(pending.is_some());
        apply_changes(
            &mut vol,
            'T',
            &[change(
                file_frn,
                dir_frn,
                0x20,
                usn::REASON_RENAME_NEW_NAME,
                "b.txt",
            )],
            &mut pending,
            &mut events,
        );
        assert!(pending.is_none());
        assert!(vol.find_entry(file_frn, "a.txt").is_none());
        let idx = vol.find_entry(file_frn, "b.txt").unwrap();
        assert_eq!(vol.path_of(idx as usize), "T:\\docs\\b.txt");
        assert!(matches!(events.last(), Some(LiveEvent::Renamed { .. })));

        // 删除文件
        apply_changes(
            &mut vol,
            'T',
            &[change(
                file_frn,
                dir_frn,
                0x20,
                usn::REASON_FILE_DELETE | usn::REASON_CLOSE,
                "b.txt",
            )],
            &mut pending,
            &mut events,
        );
        assert!(vol.find_entry(file_frn, "b.txt").is_none());
        assert_eq!(vol.alive_count(), 1); // 只剩目录
        assert!(matches!(events.last(), Some(LiveEvent::Deleted { .. })));

        // 重复记录幂等：重复 CREATE 不产生重复条目
        apply_changes(
            &mut vol,
            'T',
            &[change(file_frn, dir_frn, 0x20, dir_reason, "c.txt")],
            &mut pending,
            &mut events,
        );
        apply_changes(
            &mut vol,
            'T',
            &[change(file_frn, dir_frn, 0x20, dir_reason, "c.txt")],
            &mut pending,
            &mut events,
        );
        assert_eq!(vol.alive_count(), 2);
    }

    #[test]
    fn apply_hard_link_and_directory_rename() {
        let mut vol = empty_vol('T');
        let mut pending = None;
        let mut events = Vec::new();
        let root = 5u64;
        let dir_frn = (1u64 << 48) | 200;
        let file_frn = (1u64 << 48) | 201;
        apply_changes(
            &mut vol,
            'T',
            &[
                change(dir_frn, root, 0x10, usn::REASON_FILE_CREATE, "olddir"),
                change(file_frn, dir_frn, 0x20, usn::REASON_FILE_CREATE, "x.txt"),
            ],
            &mut pending,
            &mut events,
        );
        // 目录改名：子条目父下标不变，路径自动跟随
        apply_changes(
            &mut vol,
            'T',
            &[
                change(dir_frn, root, 0x10, usn::REASON_RENAME_OLD_NAME, "olddir"),
                change(dir_frn, root, 0x10, usn::REASON_RENAME_NEW_NAME, "newdir"),
            ],
            &mut pending,
            &mut events,
        );
        let fi = vol.find_entry(file_frn, "x.txt").unwrap();
        assert_eq!(vol.path_of(fi as usize), "T:\\newdir\\x.txt");

        // 硬链接：同一 FRN 出现第二个名字
        apply_changes(
            &mut vol,
            'T',
            &[change(
                file_frn,
                root,
                0x20,
                usn::REASON_HARD_LINK_CHANGE,
                "link.txt",
            )],
            &mut pending,
            &mut events,
        );
        assert!(vol.find_entry(file_frn, "x.txt").is_some());
        assert!(vol.find_entry(file_frn, "link.txt").is_some());
        assert_eq!(vol.alive_count(), 3);
    }
}

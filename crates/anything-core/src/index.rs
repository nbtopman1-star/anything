//! 内存文件名索引：从各固定 NTFS 卷的 MFT 构建紧凑的 SoA 结构。
//!
//! 优先直接解析原始 $MFT（能拿到硬链接的全部文件名），失败或结果为空时回退到
//! `FSCTL_ENUM_USN_DATA`（每条记录一个名字）。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::mft::{self, MftError, ATTR_DIRECTORY, ATTR_REPARSE_POINT};
use crate::mft_raw;

/// 父条目为卷根目录（或父记录缺失的孤儿条目）。
pub const ROOT_PARENT: u32 = u32::MAX;
const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

pub const FLAG_DIR: u8 = 1;
pub const FLAG_REPARSE: u8 = 2;
pub const FLAG_DELETED: u8 = 4;

/// 根目录下的 NTFS 系统元文件目录，与 Everything 一致不进入索引。
const SYSTEM_METAFILE_DIRS: [&str; 5] = [
    "$RmMetadata",
    "$Extend",
    "$Delete",
    "$UsnJrnl",
    "$TxfLog",
];

/// 单卷构建过程中的收集器：过滤元文件、转换文件名并追加到紧凑缓冲区。
struct Builder {
    frns: Vec<u64>,
    parent_frns: Vec<u64>,
    name_offs: Vec<u32>,
    name_lens: Vec<u16>,
    flags: Vec<u8>,
    names: Vec<u8>,
    records_seen: u64,
    excluded: HashSet<u64>,
}

impl Builder {
    fn new() -> Builder {
        Builder {
            frns: Vec::new(),
            parent_frns: Vec::new(),
            name_offs: Vec::new(),
            name_lens: Vec::new(),
            flags: Vec::new(),
            names: Vec::new(),
            records_seen: 0,
            excluded: HashSet::new(),
        }
    }

    fn on_record(&mut self, frn: u64, parent: u64, attrs: u32, name_u16: &[u16]) {
        self.records_seen += 1;
        let record_number = frn & RECORD_MASK;
        // 跳过 NTFS 元文件（$MFT、$LogFile、根目录 "." 等记录号 < 16）
        if record_number < 16 || name_u16.is_empty() {
            return;
        }
        let parent_record = parent & RECORD_MASK;
        // 父记录是 NTFS 元文件（如 $Extend，记录号 11）的子树（$RmMetadata、$ObjId 等）整体排除
        if parent_record < 16 && parent_record != 5 {
            self.excluded.insert(record_number);
            return;
        }
        if self.excluded.contains(&parent_record) {
            self.excluded.insert(record_number);
            return;
        }
        let name = String::from_utf16_lossy(name_u16);
        if parent_record == 5
            && SYSTEM_METAFILE_DIRS
                .iter()
                .any(|s| name.eq_ignore_ascii_case(s))
        {
            self.excluded.insert(record_number);
            return;
        }
        let bytes = name.as_bytes();
        let off = self.names.len() as u32;
        self.names.extend_from_slice(bytes);
        let mut fl = 0u8;
        if attrs & ATTR_DIRECTORY != 0 {
            fl |= FLAG_DIR;
        }
        if attrs & ATTR_REPARSE_POINT != 0 {
            fl |= FLAG_REPARSE;
        }
        self.frns.push(frn);
        self.parent_frns.push(parent);
        self.name_offs.push(off);
        self.name_lens.push(bytes.len() as u16);
        self.flags.push(fl);
    }
}

/// 单个卷的文件名索引（结构体数组拆分存储以节省内存）。
#[derive(Clone)]
pub struct VolumeIndex {
    pub drive: char,
    pub frns: Vec<u64>,
    pub parents: Vec<u32>,
    pub name_offs: Vec<u32>,
    pub name_lens: Vec<u16>,
    pub flags: Vec<u8>,
    pub names: Vec<u8>,
    /// 同一 MFT 记录（硬链接）的下一个条目下标，链尾为 u32::MAX
    pub sibling: Vec<u32>,
    /// 记录号 -> 该记录条目链的表头下标
    pub record_map: Vec<u32>,
    pub orphans: usize,
    pub dirs: usize,
    pub files: usize,
    pub reparse: usize,
    /// 已被 USN 删除（墓碑）的条目数
    pub deleted: usize,
    pub records_seen: u64,
    /// 数据来源："mft"（原始 $MFT 解析）或 "usn"（回退到 USN 枚举）
    pub source: &'static str,
    pub elapsed: Duration,
}

impl VolumeIndex {
    pub fn build(drive: char) -> Result<VolumeIndex, MftError> {
        let t0 = Instant::now();

        // 优先：原始 $MFT 解析（含全部硬链接名）
        let mut b = Builder::new();
        let raw = mft_raw::read_mft(drive, |frn, parent, attrs, name| {
            b.on_record(frn, parent, attrs, name)
        });
        let mut source = "mft";
        if raw.is_err() || b.frns.is_empty() {
            // 回退：FSCTL_ENUM_USN_DATA
            b = Builder::new();
            mft::enum_mft_records(drive, |frn, parent, attrs, name| {
                b.on_record(frn, parent, attrs, name)
            })?;
            source = "usn";
        }
        let Builder {
            frns,
            parent_frns,
            name_offs,
            name_lens,
            flags,
            names,
            records_seen,
            excluded: _,
        } = b;

        let n = frns.len();
        // 记录号 -> 条目链（同一记录可能有多个硬链接名）
        let max_rec = frns
            .iter()
            .map(|f| (f & RECORD_MASK) as usize)
            .max()
            .unwrap_or(0);
        let mut record_map = vec![u32::MAX; max_rec + 1];
        let mut sibling = vec![u32::MAX; n];
        for (i, f) in frns.iter().enumerate() {
            let rec = (f & RECORD_MASK) as usize;
            sibling[i] = record_map[rec];
            record_map[rec] = i as u32;
        }

        // 解析父条目：父 FRN 必须与父条目的完整 FRN（含序列号）一致
        let mut parents = vec![ROOT_PARENT; n];
        let mut orphans = 0usize;
        for i in 0..n {
            let p = parent_frns[i];
            let p_rec = (p & RECORD_MASK) as usize;
            if p_rec == 5 {
                // 父为根目录
                parents[i] = ROOT_PARENT;
            } else if p_rec < record_map.len() {
                let pi = record_map[p_rec];
                if pi != u32::MAX && frns[pi as usize] == p {
                    parents[i] = pi;
                } else {
                    parents[i] = ROOT_PARENT;
                    orphans += 1;
                }
            } else {
                parents[i] = ROOT_PARENT;
                orphans += 1;
            }
        }

        let dirs = flags.iter().filter(|&&f| f & FLAG_DIR != 0).count();
        let reparse = flags.iter().filter(|&&f| f & FLAG_REPARSE != 0).count();
        let files = n - dirs;

        Ok(VolumeIndex {
            drive,
            frns,
            parents,
            name_offs,
            name_lens,
            flags,
            names,
            sibling,
            record_map,
            orphans,
            dirs,
            files,
            reparse,
            deleted: 0,
            records_seen,
            source,
            elapsed: t0.elapsed(),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.frns.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.frns.is_empty()
    }

    /// 存活（未被 USN 删除）的条目数
    #[inline]
    pub fn alive_count(&self) -> usize {
        self.len() - self.deleted
    }

    #[inline]
    pub fn is_deleted(&self, i: usize) -> bool {
        self.flags[i] & FLAG_DELETED != 0
    }

    /// 查找 (完整 FRN, 名称) 对应的存活条目下标。
    pub fn find_entry(&self, frn: u64, name: &str) -> Option<u32> {
        let rec = (frn & RECORD_MASK) as usize;
        if rec >= self.record_map.len() {
            return None;
        }
        let mut cur = self.record_map[rec];
        while cur != u32::MAX {
            let i = cur as usize;
            if !self.is_deleted(i) && self.frns[i] == frn && self.name(i) == name {
                return Some(cur);
            }
            cur = self.sibling[i];
        }
        None
    }

    /// 把父 FRN 解析为父条目下标；找不到（根目录或父记录缺失）返回 ROOT_PARENT。
    pub fn resolve_parent(&self, parent_frn: u64) -> u32 {
        let prec = (parent_frn & RECORD_MASK) as usize;
        if prec == 5 {
            return ROOT_PARENT;
        }
        if prec < self.record_map.len() {
            let pi = self.record_map[prec];
            if pi != u32::MAX {
                let piu = pi as usize;
                if self.frns[piu] == parent_frn && !self.is_deleted(piu) {
                    return pi;
                }
            }
        }
        ROOT_PARENT
    }

    /// 追加一个新条目（USN 新建/硬链接），返回条目下标。
    pub fn add_entry(&mut self, frn: u64, parent_frn: u64, name: &str, attrs: u32) -> u32 {
        let rec = (frn & RECORD_MASK) as usize;
        if rec >= self.record_map.len() {
            self.record_map.resize(rec + 1, u32::MAX);
        }
        let off = self.names.len() as u32;
        self.names.extend_from_slice(name.as_bytes());
        let mut fl = 0u8;
        if attrs & ATTR_DIRECTORY != 0 {
            fl |= FLAG_DIR;
        }
        if attrs & ATTR_REPARSE_POINT != 0 {
            fl |= FLAG_REPARSE;
        }
        let parent = self.resolve_parent(parent_frn);
        let idx = self.frns.len() as u32;
        self.frns.push(frn);
        self.parents.push(parent);
        self.name_offs.push(off);
        self.name_lens.push(name.len() as u16);
        self.flags.push(fl);
        self.sibling.push(self.record_map[rec]);
        self.record_map[rec] = idx;
        if fl & FLAG_DIR != 0 {
            self.dirs += 1;
        } else {
            self.files += 1;
        }
        idx
    }

    /// 删除条目（置墓碑，搜索时跳过）。
    pub fn remove_entry(&mut self, idx: u32) -> bool {
        let i = idx as usize;
        if i >= self.flags.len() || self.is_deleted(i) {
            return false;
        }
        self.flags[i] |= FLAG_DELETED;
        self.deleted += 1;
        if self.flags[i] & FLAG_DIR != 0 {
            self.dirs = self.dirs.saturating_sub(1);
        } else {
            self.files = self.files.saturating_sub(1);
        }
        true
    }

    /// 原地重命名/移动条目：子条目持有的父下标保持有效。
    pub fn rename_entry(&mut self, idx: u32, new_parent_frn: u64, new_name: &str) {
        let i = idx as usize;
        let off = self.names.len() as u32;
        self.names.extend_from_slice(new_name.as_bytes());
        self.name_offs[i] = off;
        self.name_lens[i] = new_name.len() as u16;
        self.parents[i] = self.resolve_parent(new_parent_frn);
    }

    /// 条目名称（原始大小写，UTF-8）。
    #[inline]
    pub fn name(&self, i: usize) -> &str {
        let off = self.name_offs[i] as usize;
        let len = self.name_lens[i] as usize;
        // SAFETY: names 缓冲区只由 String::as_bytes 追加，偏移与长度来自同一处。
        unsafe { std::str::from_utf8_unchecked(&self.names[off..off + len]) }
    }

    #[inline]
    pub fn is_dir(&self, i: usize) -> bool {
        self.flags[i] & FLAG_DIR != 0
    }

    #[inline]
    pub fn is_reparse(&self, i: usize) -> bool {
        self.flags[i] & FLAG_REPARSE != 0
    }

    /// 条目完整路径，例如 `D:\docs\readme.txt`。
    pub fn path_of(&self, i: usize) -> String {
        let mut segs: Vec<&str> = Vec::with_capacity(16);
        let mut cur = i;
        let mut depth = 0usize;
        loop {
            segs.push(self.name(cur));
            let p = self.parents[cur];
            if p == ROOT_PARENT {
                break;
            }
            let pu = p as usize;
            if pu == cur || depth > 1024 {
                break;
            }
            cur = pu;
            depth += 1;
        }
        let name_bytes: usize = segs.iter().map(|s| s.len() + 1).sum();
        let mut out = String::with_capacity(name_bytes + 4);
        out.push(self.drive);
        out.push_str(":\\");
        for (k, s) in segs.iter().rev().enumerate() {
            if k > 0 {
                out.push('\\');
            }
            out.push_str(s);
        }
        out
    }

    pub fn memory_bytes(&self) -> usize {
        self.frns.capacity() * std::mem::size_of::<u64>()
            + self.parents.capacity() * std::mem::size_of::<u32>()
            + self.name_offs.capacity() * std::mem::size_of::<u32>()
            + self.name_lens.capacity() * std::mem::size_of::<u16>()
            + self.flags.capacity()
            + self.names.capacity()
            + self.sibling.capacity() * std::mem::size_of::<u32>()
            + self.record_map.capacity() * std::mem::size_of::<u32>()
    }
}

/// 多卷索引。卷以 `Arc` 共享：内容扫描持有卷快照，USN 重扫替换 `Arc` 不影响进行中的扫描。
pub struct Index {
    pub volumes: Vec<Arc<VolumeIndex>>,
    pub elapsed: Duration,
    pub errors: Vec<MftError>,
}

impl Index {
    /// 枚举所有固定 NTFS 卷并并行构建索引。
    pub fn build_all() -> Index {
        let t0 = Instant::now();
        let drives = mft::list_fixed_ntfs_volumes();
        let results: Vec<Result<VolumeIndex, MftError>> = drives
            .par_iter()
            .map(|&d| VolumeIndex::build(d))
            .collect();
        let mut volumes = Vec::new();
        let mut errors = Vec::new();
        for r in results {
            match r {
                Ok(v) => volumes.push(Arc::new(v)),
                Err(e) => errors.push(e),
            }
        }
        Index {
            volumes,
            elapsed: t0.elapsed(),
            errors,
        }
    }

    pub fn total_entries(&self) -> usize {
        self.volumes.iter().map(|v| v.len()).sum()
    }

    /// 存活条目总数（不含墓碑）
    pub fn alive_entries(&self) -> usize {
        self.volumes.iter().map(|v| v.alive_count()).sum()
    }

    pub fn memory_bytes(&self) -> usize {
        self.volumes.iter().map(|v| v.memory_bytes()).sum()
    }

    pub fn volume_pos(&self, drive: char) -> Option<usize> {
        self.volumes.iter().position(|v| v.drive == drive)
    }

    /// 用新的卷索引替换同盘符的旧索引；不存在则追加。
    pub fn replace_volume(&mut self, vol: VolumeIndex) {
        if let Some(pos) = self.volume_pos(vol.drive) {
            self.volumes[pos] = Arc::new(vol);
        } else {
            self.volumes.push(Arc::new(vol));
        }
    }

    /// 移除某卷的全部条目（卷离线时）。
    pub fn remove_volume(&mut self, drive: char) {
        self.volumes.retain(|v| v.drive != drive);
    }

    /// 按条目下标取名称与路径（volume 下标, entry 下标）。
    pub fn name(&self, volume: usize, entry: usize) -> &str {
        self.volumes[volume].name(entry)
    }

    pub fn path(&self, volume: usize, entry: usize) -> String {
        self.volumes[volume].path_of(entry)
    }
}

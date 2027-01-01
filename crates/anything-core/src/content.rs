//! 内容搜索：按需并行扫描候选文件，流式返回命中。
//!
//! - 不建全文索引；候选集由调用方给定（搜索范围 / 文件名命中集）
//! - 文本文件按编码自动识别（UTF-8、UTF-16 LE/BE、GB18030）后解码匹配
//! - OOXML（docx/xlsx/pptx）按魔数识别并抽取正文；PDF 抽取文本层（失败回退原始字节扫描）
//! - 老式 OLE2（doc/xls/ppt）走原始字节扫描；纯二进制默认跳过，`scan_binary` 可开启原始扫描
//! - 跳过 > max_file_size 的文件（0 表示不限）与重解析点；单文件错误只计数不中断
//! - 按卷探测 SSD/HDD：SSD 全并发，HDD 每盘单线程按路径顺序读

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::index::{Index, VolumeIndex};
use crate::query::{all_terms_match, find_first_match, parse_literal_query, Term};
use crate::search::{entry_in_scope, ScopeDir};

#[derive(Clone, Debug)]
pub struct ContentOptions {
    pub case_sensitive: bool,
    /// 单文件大小上限（字节），0 表示不限
    pub max_file_size: u64,
    /// 是否对纯二进制文件做原始字节扫描（默认跳过）
    pub scan_binary: bool,
    /// 工作线程数，0 表示自动（SSD 用物理核数）
    pub threads: usize,
    /// 最多返回多少条命中，0 表示不限
    pub limit: usize,
}

impl Default for ContentOptions {
    fn default() -> Self {
        ContentOptions {
            case_sensitive: false,
            max_file_size: 64 << 20,
            scan_binary: false,
            threads: 0,
            limit: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub volume: u32,
    pub entry: u32,
}

#[derive(Clone, Debug)]
pub struct ContentHit {
    pub volume: u32,
    pub entry: u32,
    /// 文件名（来自扫描时的卷快照）
    pub name: String,
    /// 完整路径（来自扫描时的卷快照）
    pub path: String,
    /// 命中片段：文本/抽取正文为命中行，原始字节扫描为命中位置附近解码文本
    pub snippet: String,
}

#[derive(Clone, Copy, Debug)]
pub struct ContentStats {
    pub files_done: u64,
    pub bytes_scanned: u64,
    pub hits: u64,
    pub skipped_binary: u64,
    pub skipped_big: u64,
    pub errors: u64,
    pub elapsed: Duration,
    pub stopped: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ProgressSnapshot {
    pub total_files: u64,
    pub files_done: u64,
    pub bytes_scanned: u64,
    pub hits: u64,
    pub skipped_binary: u64,
    pub skipped_big: u64,
    pub errors: u64,
    pub elapsed: Duration,
}

pub enum ContentEvent {
    Hit(ContentHit),
    Done(ContentStats),
}

struct Progress {
    total_files: AtomicU64,
    files_done: AtomicU64,
    bytes_scanned: AtomicU64,
    hits: AtomicU64,
    skipped_binary: AtomicU64,
    skipped_big: AtomicU64,
    errors: AtomicU64,
    started: Instant,
}

impl Progress {
    fn snapshot(&self) -> ProgressSnapshot {
        ProgressSnapshot {
            total_files: self.total_files.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            bytes_scanned: self.bytes_scanned.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            skipped_binary: self.skipped_binary.load(Ordering::Relaxed),
            skipped_big: self.skipped_big.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            elapsed: self.started.elapsed(),
        }
    }
}

/// 正在运行的内容扫描。通过 `rx` 接收流式命中与结束事件；`stop()` 可中止。
pub struct ContentScan {
    pub rx: Receiver<ContentEvent>,
    stop: Arc<AtomicBool>,
    progress: Arc<Progress>,
}

impl ContentScan {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn progress(&self) -> ProgressSnapshot {
        self.progress.snapshot()
    }

    pub fn total_files(&self) -> u64 {
        self.progress.total_files.load(Ordering::Relaxed)
    }
}

/// 收集搜索范围内可扫描的候选文件（存活、非目录、非重解析点）。
pub fn collect_scope_candidates(index: &Index, scope: &[ScopeDir]) -> Vec<Candidate> {
    let per_vol: Vec<Vec<Candidate>> = index
        .volumes
        .par_iter()
        .enumerate()
        .map(|(vi, vol)| {
            let n = vol.len();
            let mut out = Vec::new();
            for i in 0..n {
                if vol.is_deleted(i) || vol.is_dir(i) || vol.is_reparse(i) {
                    continue;
                }
                if !scope.is_empty() && !entry_in_scope(vol, i, scope) {
                    continue;
                }
                out.push(Candidate {
                    volume: vi as u32,
                    entry: i as u32,
                });
            }
            out
        })
        .collect();
    let mut all = Vec::with_capacity(per_vol.iter().map(|v| v.len()).sum());
    for mut v in per_vol {
        all.append(&mut v);
    }
    all
}

/// 过滤文件名命中，得到可做内容扫描的候选（只保留文件：非目录、非重解析点、未删除）。
pub fn candidates_from_entries(
    index: &Index,
    entries: impl IntoIterator<Item = (u32, u32)>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (volume, entry) in entries {
        let Some(vol) = index.volumes.get(volume as usize) else {
            continue;
        };
        let e = entry as usize;
        if e >= vol.len() || vol.is_deleted(e) || vol.is_dir(e) || vol.is_reparse(e) {
            continue;
        }
        out.push(Candidate { volume, entry });
    }
    out
}

/// 物理核数（用于默认并发度）。
pub fn physical_cores() -> usize {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{
            GetLogicalProcessorInformationEx, RelationProcessorCore,
        };
        let mut len: u32 = 0;
        unsafe {
            GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len);
        }
        if len > 0 {
            let mut buf: Vec<u8> = vec![0u8; len as usize];
            let ok = unsafe {
                GetLogicalProcessorInformationEx(
                    RelationProcessorCore,
                    buf.as_mut_ptr() as *mut _,
                    &mut len,
                )
            };
            if ok != 0 {
                let mut count = 0usize;
                let mut off = 0usize;
                while off + 8 <= buf.len() {
                    let size =
                        u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()) as usize;
                    if size == 0 {
                        break;
                    }
                    count += 1;
                    off += size;
                }
                if count > 0 {
                    return count;
                }
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// 探测卷所在磁盘是否有寻道惩罚（HDD）。失败时返回 None。
pub fn incurs_seek_penalty(drive: char) -> Option<bool> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x0002_D1400;
    const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
    const PROPERTY_STANDARD_QUERY: u32 = 0;

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: [u8; 1],
    }

    let handle = crate::mft::open_volume(drive).ok()?;
    let query = StoragePropertyQuery {
        property_id: STORAGE_DEVICE_SEEK_PENALTY_PROPERTY,
        query_type: PROPERTY_STANDARD_QUERY,
        additional: [0],
    };
    let mut out = [0u8; 16];
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &query as *const _ as *const c_void,
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            out.as_mut_ptr() as *mut c_void,
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(handle) };
    if ok != 0 && returned >= 9 {
        Some(out[8] != 0)
    } else {
        None
    }
}

/// 启动内容扫描。`volumes` 为卷索引快照（与 `candidates` 取自同一时刻的索引）；
/// 结果通过返回值的 `rx` 流式接收，命中事件自带文件名与路径。
pub fn start_content_scan(
    volumes: Vec<Arc<VolumeIndex>>,
    query: &str,
    candidates: Vec<Candidate>,
    opts: ContentOptions,
) -> ContentScan {
    let terms = Arc::new(parse_literal_query(query));
    let needles = Arc::new(build_needles(&terms, opts.case_sensitive));
    let progress = Arc::new(Progress {
        total_files: AtomicU64::new(candidates.len() as u64),
        files_done: AtomicU64::new(0),
        bytes_scanned: AtomicU64::new(0),
        hits: AtomicU64::new(0),
        skipped_binary: AtomicU64::new(0),
        skipped_big: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        started: Instant::now(),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<ContentEvent>();
    let scan = ContentScan {
        rx,
        stop: Arc::clone(&stop),
        progress: Arc::clone(&progress),
    };

    if terms.is_empty() || candidates.is_empty() {
        let _ = tx.send(ContentEvent::Done(finish_stats(&progress, &stop)));
        return scan;
    }

    // 按卷分组，并按 SSD/HDD 决定调度方式
    let by_volume: Vec<(u32, Vec<Candidate>)> = {
        let mut groups: std::collections::BTreeMap<u32, Vec<Candidate>> =
            std::collections::BTreeMap::new();
        for c in candidates {
            groups.entry(c.volume).or_default().push(c);
        }
        groups.into_iter().collect()
    };

    let opts = Arc::new(opts);
    let mut hdd_jobs: Vec<(u32, Vec<Candidate>)> = Vec::new();
    let mut ssd_queue: Vec<Candidate> = Vec::new();
    for (vi, cands) in by_volume {
        let drive = volumes[vi as usize].drive;
        let is_hdd = incurs_seek_penalty(drive).unwrap_or(false);
        if is_hdd {
            hdd_jobs.push((vi, cands));
        } else {
            ssd_queue.extend(cands);
        }
    }

    let workers_total = hdd_jobs.len() + if ssd_queue.is_empty() { 0 } else {
        if opts.threads > 0 { opts.threads } else { physical_cores() }
    };
    if workers_total == 0 {
        let _ = tx.send(ContentEvent::Done(finish_stats(&progress, &stop)));
        return scan;
    }
    let remaining = Arc::new(AtomicUsize::new(workers_total));

    // SSD 卷：共享队列，多个工作线程并发拉取
    if !ssd_queue.is_empty() {
        let queue = Arc::new(Mutex::new(VecDeque::from(ssd_queue)));
        let n_workers = workers_total - hdd_jobs.len();
        for _ in 0..n_workers {
            let vols = volumes.clone();
            let terms = Arc::clone(&terms);
            let needles = Arc::clone(&needles);
            let opts = Arc::clone(&opts);
            let progress = Arc::clone(&progress);
            let stop = Arc::clone(&stop);
            let tx = tx.clone();
            let queue = Arc::clone(&queue);
            let remaining = Arc::clone(&remaining);
            std::thread::spawn(move || {
                let mut ctx = WorkerCtx {
                    volumes: &vols,
                    terms: &terms,
                    needles: &needles,
                    opts: &opts,
                    progress: &progress,
                    stop: &stop,
                    tx: &tx,
                    buf: Vec::new(),
                };
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let batch: Vec<Candidate> = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        let take = q.len().min(8);
                        q.drain(..take).collect()
                    };
                    if batch.is_empty() {
                        break;
                    }
                    for c in batch {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        ctx.scan_candidate(c);
                    }
                }
                if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                    let _ = tx.send(ContentEvent::Done(finish_stats(&progress, &stop)));
                }
            });
        }
    }

    // HDD 卷：每盘一个线程，先按路径排序（提升目录局部性）再顺序扫描
    for (vi, cands) in hdd_jobs {
        let vols = volumes.clone();
        let terms = Arc::clone(&terms);
        let needles = Arc::clone(&needles);
        let opts = Arc::clone(&opts);
        let progress = Arc::clone(&progress);
        let stop = Arc::clone(&stop);
        let tx = tx.clone();
        let remaining = Arc::clone(&remaining);
        std::thread::spawn(move || {
            let vol = &vols[vi as usize];
            let mut ordered: Vec<(String, Candidate)> = cands
                .par_iter()
                .map(|c| (vol.path_of(c.entry as usize), *c))
                .collect();
            ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut ctx = WorkerCtx {
                volumes: &vols,
                terms: &terms,
                needles: &needles,
                opts: &opts,
                progress: &progress,
                stop: &stop,
                tx: &tx,
                buf: Vec::new(),
            };
            for (_, c) in ordered {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                ctx.scan_candidate(c);
            }
            if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _ = tx.send(ContentEvent::Done(finish_stats(&progress, &stop)));
            }
        });
    }

    scan
}

fn finish_stats(progress: &Progress, stop: &AtomicBool) -> ContentStats {
    let s = progress.snapshot();
    ContentStats {
        files_done: s.files_done,
        bytes_scanned: s.bytes_scanned,
        hits: s.hits,
        skipped_binary: s.skipped_binary,
        skipped_big: s.skipped_big,
        errors: s.errors,
        elapsed: s.elapsed,
        stopped: stop.load(Ordering::Relaxed),
    }
}

struct WorkerCtx<'a> {
    volumes: &'a [Arc<VolumeIndex>],
    terms: &'a [Term],
    needles: &'a [RawNeedle],
    opts: &'a ContentOptions,
    progress: &'a Progress,
    stop: &'a AtomicBool,
    tx: &'a Sender<ContentEvent>,
    buf: Vec<u8>,
}

impl<'a> WorkerCtx<'a> {
    fn scan_candidate(&mut self, c: Candidate) {
        let vol = &self.volumes[c.volume as usize];
        let entry = c.entry as usize;
        let name = vol.name(entry).to_string();
        let path = vol.path_of(entry);
        let outcome = self.scan_path(&path);
        self.progress.files_done.fetch_add(1, Ordering::Relaxed);
        match outcome {
            FileOutcome::Hit(snippet) => {
                let limit = self.opts.limit;
                let sent = self.progress.hits.load(Ordering::Relaxed);
                if limit > 0 && sent as usize >= limit {
                    self.stop.store(true, Ordering::Relaxed);
                    return;
                }
                self.progress.hits.fetch_add(1, Ordering::Relaxed);
                let _ = self.tx.send(ContentEvent::Hit(ContentHit {
                    volume: c.volume,
                    entry: c.entry,
                    name,
                    path,
                    snippet,
                }));
            }
            FileOutcome::SkippedBig => {
                self.progress.skipped_big.fetch_add(1, Ordering::Relaxed);
            }
            FileOutcome::SkippedBinary => {
                self.progress.skipped_binary.fetch_add(1, Ordering::Relaxed);
            }
            FileOutcome::Error => {
                self.progress.errors.fetch_add(1, Ordering::Relaxed);
            }
            FileOutcome::NoMatch => {}
        }
    }

    fn scan_path(&mut self, path: &str) -> FileOutcome {
        let max = self.opts.max_file_size;
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(_) => return FileOutcome::Error,
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => return FileOutcome::Error,
        };
        let size = meta.len();
        if size == 0 {
            return FileOutcome::NoMatch;
        }
        if max > 0 && size > max {
            return FileOutcome::SkippedBig;
        }
        self.buf.clear();
        // 预留缓冲上限 4MB：小文件一次到位，大文件按需增长，避免每个工作线程长期占着几十 MB
        let want = (size as usize).min(4 << 20);
        if self.buf.capacity() < want {
            self.buf.reserve(want - self.buf.capacity());
        }
        // 先读前 8KB 预判：纯二进制且未开启 scan_binary 时直接跳过，不必读完整文件
        const HEAD: usize = 8192;
        let mut head = [0u8; HEAD];
        let mut head_len = 0usize;
        while head_len < HEAD {
            if self.stop.load(Ordering::Relaxed) {
                return FileOutcome::NoMatch;
            }
            match file.read(&mut head[head_len..]) {
                Ok(0) => break,
                Ok(n) => head_len += n,
                Err(_) => return FileOutcome::Error,
            }
        }
        if head_len == 0 {
            return FileOutcome::NoMatch;
        }
        if !self.opts.scan_binary && prefix_is_binary(&head[..head_len]) {
            self.progress
                .bytes_scanned
                .fetch_add(head_len as u64, Ordering::Relaxed);
            return FileOutcome::SkippedBinary;
        }
        self.buf.extend_from_slice(&head[..head_len]);

        // 读取剩余内容（受 max 限制；分块读以便及时响应中止）
        let limit = if max > 0 { max + 1 } else { u64::MAX };
        let mut remaining = limit.saturating_sub(self.buf.len() as u64);
        let mut chunk = [0u8; 1 << 16];
        while remaining > 0 {
            if self.stop.load(Ordering::Relaxed) {
                return FileOutcome::NoMatch;
            }
            let want = (chunk.len() as u64).min(remaining) as usize;
            match file.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    remaining -= n as u64;
                }
                Err(_) => return FileOutcome::Error,
            }
        }
        if max > 0 && self.buf.len() as u64 > max {
            return FileOutcome::SkippedBig;
        }
        self.progress
            .bytes_scanned
            .fetch_add(self.buf.len() as u64, Ordering::Relaxed);
        let data = std::mem::take(&mut self.buf);
        let outcome = scan_bytes(
            &data,
            self.terms,
            self.needles,
            self.opts.case_sensitive,
            self.opts.scan_binary,
        );
        self.buf = data;
        outcome
    }
}

/// 仅根据文件头部 8KB 判断是否纯二进制（与完整 `classify` 的判定口径一致）。
fn prefix_is_binary(head: &[u8]) -> bool {
    if head.starts_with(b"%PDF-")
        || head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"PK\x07\x08")
        || head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
    {
        return false;
    }
    detect_encoding(head).is_none()
}

enum FileOutcome {
    Hit(String),
    NoMatch,
    SkippedBig,
    SkippedBinary,
    Error,
}

// ---------- 单文件内容扫描 ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text(TextEncoding),
    Ooxml,
    Pdf,
    Ole,
    Binary,
}

fn classify(buf: &[u8]) -> Kind {
    if buf.starts_with(b"%PDF-") {
        return Kind::Pdf;
    }
    if buf.starts_with(b"PK\x03\x04") || buf.starts_with(b"PK\x05\x06") || buf.starts_with(b"PK\x07\x08")
    {
        return Kind::Ooxml;
    }
    if buf.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return Kind::Ole;
    }
    match detect_encoding(buf) {
        Some(e) => Kind::Text(e),
        None => Kind::Binary,
    }
}

/// 识别文本编码；返回 None 表示是二进制数据。
pub fn detect_encoding(buf: &[u8]) -> Option<TextEncoding> {
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Some(TextEncoding::Utf8Bom);
    }
    if buf.starts_with(&[0xFF, 0xFE]) {
        return Some(TextEncoding::Utf16Le);
    }
    if buf.starts_with(&[0xFE, 0xFF]) {
        return Some(TextEncoding::Utf16Be);
    }
    let sample = &buf[..buf.len().min(8192)];
    let mut zero_even = 0usize;
    let mut zero_odd = 0usize;
    for (i, &b) in sample.iter().enumerate() {
        if b == 0 {
            if i % 2 == 0 {
                zero_even += 1;
            } else {
                zero_odd += 1;
            }
        }
    }
    let half = sample.len() / 2;
    if half >= 4 {
        // UTF-16 文本的 ASCII 字符高字节为 0：LE 时 0 在奇数位，BE 时在偶数位；
        // 另一奇偶位不应出现 0，且至少要有 3 个 0 字节才认定为 UTF-16（避免小二进制文件误判）
        if zero_odd >= 3 && zero_odd * 100 / half > 30 && zero_even == 0 {
            return Some(TextEncoding::Utf16Le);
        }
        if zero_even >= 3 && zero_even * 100 / half > 30 && zero_odd == 0 {
            return Some(TextEncoding::Utf16Be);
        }
    }
    if sample.contains(&0) {
        return None;
    }
    if std::str::from_utf8(buf).is_ok() {
        Some(TextEncoding::Utf8)
    } else {
        Some(TextEncoding::Gb18030)
    }
}

/// 按识别出的编码把字节解码为 UTF-8 字符串（无法解码的字节替换为 U+FFFD）。
pub fn decode_text(buf: &[u8], enc: TextEncoding) -> String {
    match enc {
        TextEncoding::Utf8 => String::from_utf8_lossy(buf).into_owned(),
        TextEncoding::Utf8Bom => String::from_utf8_lossy(&buf[3..]).into_owned(),
        TextEncoding::Utf16Le => encoding_rs::UTF_16LE.decode(buf).0.into_owned(),
        TextEncoding::Utf16Be => encoding_rs::UTF_16BE.decode(buf).0.into_owned(),
        TextEncoding::Gb18030 => encoding_rs::GB18030.decode(buf).0.into_owned(),
    }
}

fn scan_bytes(
    buf: &[u8],
    terms: &[Term],
    needles: &[RawNeedle],
    case_sensitive: bool,
    scan_binary: bool,
) -> FileOutcome {
    match classify(buf) {
        Kind::Text(enc) => {
            let text = decode_text(buf, enc);
            if all_terms_match(terms, &text, case_sensitive) {
                FileOutcome::Hit(snippet_from_text(&text, terms, case_sensitive))
            } else {
                FileOutcome::NoMatch
            }
        }
        Kind::Ooxml => match extract_ooxml(buf) {
            ExtractResult::Text(text) => {
                if all_terms_match(terms, &text, case_sensitive) {
                    FileOutcome::Hit(snippet_from_text(&text, terms, case_sensitive))
                } else {
                    FileOutcome::NoMatch
                }
            }
            ExtractResult::NotOoxml | ExtractResult::Failed => {
                if scan_binary {
                    raw_scan_outcome(buf, needles)
                } else {
                    FileOutcome::SkippedBinary
                }
            }
        },
        Kind::Pdf => {
            if let Some(text) = extract_pdf(buf) {
                if all_terms_match(terms, &text, case_sensitive) {
                    return FileOutcome::Hit(snippet_from_text(&text, terms, case_sensitive));
                }
                return FileOutcome::NoMatch;
            }
            // 抽取失败：回退原始字节扫描
            raw_scan_outcome(buf, needles)
        }
        Kind::Ole => raw_scan_outcome(buf, needles),
        Kind::Binary => {
            if scan_binary {
                raw_scan_outcome(buf, needles)
            } else {
                FileOutcome::SkippedBinary
            }
        }
    }
}

fn raw_scan_outcome(buf: &[u8], needles: &[RawNeedle]) -> FileOutcome {
    match raw_match(buf, needles) {
        Some((offset, enc, match_len)) => FileOutcome::Hit(raw_snippet(buf, offset, enc, match_len)),
        None => FileOutcome::NoMatch,
    }
}

// ---------- 命中片段 ----------

fn clean_snippet(s: &str, truncated_head: bool, truncated_tail: bool) -> String {
    let mut out = String::with_capacity(s.len().min(240) + 2);
    if truncated_head {
        out.push('…');
    }
    let mut last_space = false;
    for ch in s.chars() {
        let c = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            ' '
        } else {
            ch
        };
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(c);
    }
    let trimmed = out.trim();
    let mut res = trimmed.to_string();
    if truncated_tail {
        res.push('…');
    }
    res
}

/// 从解码后的文本中提取命中行（截断到约 200 个字符，命中位置居中）。
fn snippet_from_text(text: &str, terms: &[Term], case_sensitive: bool) -> String {
    let pos = find_first_match(terms, text, case_sensitive)
        .unwrap_or(0)
        .min(text.len());
    // 定位所在行
    let line_start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[pos..].find('\n').map(|i| pos + i).unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let rel = pos.saturating_sub(line_start).min(line.len());
    truncate_around(line, rel, 200)
}

fn truncate_around(line: &str, match_rel_byte: usize, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return clean_snippet(line, false, false);
    }
    // 命中位置之前允许保留约 40 个字符
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let match_char = chars
        .iter()
        .position(|(b, _)| *b >= match_rel_byte)
        .unwrap_or(0);
    let start_char = match_char.saturating_sub(40);
    let end_char = (start_char + max_chars).min(total_chars);
    let start_byte = chars.get(start_char).map(|(b, _)| *b).unwrap_or(line.len());
    let end_byte = chars.get(end_char).map(|(b, _)| *b).unwrap_or(line.len());
    clean_snippet(&line[start_byte..end_byte], start_char > 0, end_char < total_chars)
}

// ---------- OOXML 正文抽取 ----------

enum ExtractResult {
    Text(String),
    NotOoxml,
    Failed,
}

fn extract_ooxml(buf: &[u8]) -> ExtractResult {
    let mut archive = match zip::ZipArchive::new(std::io::Cursor::new(buf)) {
        Ok(a) => a,
        Err(_) => return ExtractResult::NotOoxml,
    };
    let names: Vec<String> = archive.file_names().map(|s| s.to_string()).collect();
    let has_word = names.iter().any(|n| n.starts_with("word/"));
    let has_xl = names.iter().any(|n| n.starts_with("xl/"));
    let has_ppt = names.iter().any(|n| n.starts_with("ppt/"));
    if !has_word && !has_xl && !has_ppt {
        return ExtractResult::NotOoxml;
    }
    let mut wanted: Vec<String> = Vec::new();
    for n in &names {
        let low = n.to_ascii_lowercase();
        if has_word
            && (low == "word/document.xml"
                || (low.starts_with("word/header") && low.ends_with(".xml"))
                || (low.starts_with("word/footer") && low.ends_with(".xml"))
                || low == "word/footnotes.xml"
                || low == "word/endnotes.xml")
        {
            wanted.push(n.clone());
        }
        if has_xl
            && (low == "xl/sharedstrings.xml"
                || (low.starts_with("xl/worksheets/sheet") && low.ends_with(".xml")))
        {
            wanted.push(n.clone());
        }
        if has_ppt
            && ((low.starts_with("ppt/slides/slide") && low.ends_with(".xml"))
                || (low.starts_with("ppt/notesslides/") && low.ends_with(".xml")))
        {
            wanted.push(n.clone());
        }
    }
    if wanted.is_empty() {
        return ExtractResult::Failed;
    }
    const MAX_ENTRY_BYTES: u64 = 32 << 20;
    const MAX_TOTAL_BYTES: usize = 64 << 20;
    let mut out = String::new();
    for name in wanted {
        let Ok(file) = archive.by_name(&name) else {
            continue;
        };
        if file.size() > MAX_ENTRY_BYTES {
            continue;
        }
        let mut data = Vec::with_capacity(file.size() as usize);
        if file.take(MAX_ENTRY_BYTES).read_to_end(&mut data).is_err() {
            continue;
        }
        xml_text_into(&data, &mut out);
        if out.len() >= MAX_TOTAL_BYTES {
            let mut cut = MAX_TOTAL_BYTES;
            while cut > 0 && !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            break;
        }
    }
    ExtractResult::Text(out)
}

/// 从 OOXML 的 XML 片段中抽取文本：收集 `<t>` 元素内容，段落/行结束处补换行。
fn xml_text_into(xml: &[u8], out: &mut String) {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut in_text = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == b"t" {
                    in_text = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                let n = name.as_ref();
                if n == b"t" {
                    in_text = false;
                } else if n == b"p" || n == b"row" {
                    out.push('\n');
                } else if n == b"c" {
                    out.push('\t');
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name();
                let n = name.as_ref();
                if n == b"br" {
                    out.push('\n');
                } else if n == b"tab" {
                    out.push('\t');
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    if let Ok(t) = e.unescape() {
                        out.push_str(&t);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_text {
                    if let Ok(t) = e.decode() {
                        out.push_str(&t);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

// ---------- PDF 正文抽取 ----------

fn extract_pdf(buf: &[u8]) -> Option<String> {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let doc = lopdf::Document::load_mem(buf).ok()?;
        let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        if pages.is_empty() {
            return None;
        }
        doc.extract_text(&pages).ok()
    }));
    match r {
        Ok(opt) => opt,
        Err(_) => None,
    }
}

// ---------- 原始字节扫描（OLE / 二进制） ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawEnc {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb,
}

struct RawNeedle {
    utf8: Vec<u8>,
    utf8_ci: bool,
    utf16_units: Vec<u16>,
    utf16_ci: bool,
    gb: Vec<u8>,
    gb_ci: bool,
    gb_same_as_utf8: bool,
}

fn build_needles(terms: &[Term], case_sensitive: bool) -> Vec<RawNeedle> {
    terms
        .iter()
        .filter(|t| !t.has_wildcard)
        .map(|t| {
            let text = &t.text;
            let ascii = text.is_ascii();
            let ci = !case_sensitive && ascii;
            let utf8: Vec<u8> = if ci {
                text.bytes().map(|b| b.to_ascii_lowercase()).collect()
            } else {
                text.as_bytes().to_vec()
            };
            let folded: String = if case_sensitive {
                text.clone()
            } else {
                text.chars().flat_map(|c| c.to_lowercase()).collect()
            };
            let utf16_units: Vec<u16> = folded.encode_utf16().collect();
            let (gb, gb_ci, gb_same_as_utf8) = if ascii {
                (utf8.clone(), ci, true)
            } else {
                let bytes = encoding_rs::GB18030.encode(text).0.into_owned();
                (bytes, false, false)
            };
            RawNeedle {
                utf8,
                utf8_ci: ci,
                utf16_units,
                utf16_ci: ci,
                gb,
                gb_ci,
                gb_same_as_utf8,
            }
        })
        .collect()
}

/// 原始字节扫描：每个关键词可在 UTF-8/ASCII、UTF-16LE、UTF-16BE、GB18030 任一编码中命中；
/// 全部关键词命中才算命中。返回最早命中位置、编码与命中字节长度。
fn raw_match(buf: &[u8], needles: &[RawNeedle]) -> Option<(usize, RawEnc, usize)> {
    if needles.is_empty() {
        return None;
    }
    let mut earliest: Option<(usize, RawEnc, usize)> = None;
    for n in needles {
        let found = find_utf8(buf, &n.utf8, n.utf8_ci)
            .map(|o| (o, RawEnc::Utf8, n.utf8.len()))
            .or_else(|| {
                find_utf16_any(buf, &n.utf16_units, n.utf16_ci, false)
                    .map(|o| (o, RawEnc::Utf16Le, n.utf16_units.len() * 2))
            })
            .or_else(|| {
                find_utf16_any(buf, &n.utf16_units, n.utf16_ci, true)
                    .map(|o| (o, RawEnc::Utf16Be, n.utf16_units.len() * 2))
            })
            .or_else(|| {
                if n.gb_same_as_utf8 {
                    None
                } else {
                    find_utf8(buf, &n.gb, n.gb_ci).map(|o| (o, RawEnc::Gb, n.gb.len()))
                }
            });
        let m = found?;
        earliest = Some(match earliest {
            Some(e) if e.0 <= m.0 => e,
            _ => m,
        });
    }
    earliest
}

fn find_utf8(buf: &[u8], needle: &[u8], ci: bool) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if ci {
        crate::query::find_ascii_ci_pos(buf, needle)
    } else {
        memchr::memmem::find(buf, needle)
    }
}

fn ascii_lower_u16(u: u16) -> u16 {
    if (65..=90).contains(&u) {
        u + 32
    } else {
        u
    }
}

/// 在原始字节中查找 UTF-16 编码的关键词：偶数对齐与奇数对齐都尝试（二进制里文本起点不一定对齐）。
fn find_utf16_any(buf: &[u8], needle: &[u16], ci: bool, be: bool) -> Option<usize> {
    find_utf16(buf, needle, ci, be, 0).or_else(|| find_utf16(buf, needle, ci, be, 1))
}

fn find_utf16(buf: &[u8], needle: &[u16], ci: bool, be: bool, align: usize) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(align.min(buf.len()));
    }
    if buf.len() < align {
        return None;
    }
    let count = (buf.len() - align) / 2;
    if n > count {
        return None;
    }
    let unit_at = |i: usize| -> u16 {
        let p = align + i * 2;
        if be {
            u16::from_be_bytes([buf[p], buf[p + 1]])
        } else {
            u16::from_le_bytes([buf[p], buf[p + 1]])
        }
    };
    'outer: for start in 0..=count - n {
        for k in 0..n {
            let u = unit_at(start + k);
            let eq = if ci {
                ascii_lower_u16(u) == needle[k]
            } else {
                u == needle[k]
            };
            if !eq {
                continue 'outer;
            }
        }
        return Some(align + start * 2);
    }
    None
}

fn raw_snippet(buf: &[u8], offset: usize, enc: RawEnc, match_len: usize) -> String {
    let before = 96usize;
    let after = 160usize;
    let mut start = offset.saturating_sub(before);
    let mut end = (offset + match_len + after).min(buf.len());
    match enc {
        RawEnc::Utf16Le | RawEnc::Utf16Be => {
            // 保持与命中位置相同的字节奇偶对齐，解码结果才是正确的 UTF-16 码元序列
            let parity = offset & 1;
            start = ((start & !1) | parity).min(buf.len());
            end = ((end & !1) | parity).min(buf.len());
            if start >= end {
                start = offset.min(buf.len());
                end = (offset + match_len).min(buf.len());
            }
            let dec = if enc == RawEnc::Utf16Le {
                encoding_rs::UTF_16LE
            } else {
                encoding_rs::UTF_16BE
            };
            let s = dec.decode(&buf[start..end]).0.into_owned();
            clean_snippet(&s, start > 0, end < buf.len())
        }
        RawEnc::Utf8 => {
            let s = String::from_utf8_lossy(&buf[start..end]).into_owned();
            clean_snippet(&s, start > 0, end < buf.len())
        }
        RawEnc::Gb => {
            let s = encoding_rs::GB18030.decode(&buf[start..end]).0.into_owned();
            clean_snippet(&s, start > 0, end < buf.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_detection() {
        assert_eq!(detect_encoding(b"hello world\n"), Some(TextEncoding::Utf8));
        assert_eq!(
            detect_encoding(&[0xEF, 0xBB, 0xBF, b'h', b'i']),
            Some(TextEncoding::Utf8Bom)
        );
        let utf16le: Vec<u8> = "hello".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(detect_encoding(&utf16le), Some(TextEncoding::Utf16Le));
        let utf16be: Vec<u8> = "hello".encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        assert_eq!(detect_encoding(&utf16be), Some(TextEncoding::Utf16Be));
        // 中文 GBK
        let (gbk, _, _) = encoding_rs::GBK.encode("中文测试内容，这是一段GBK编码的文本");
        assert_eq!(detect_encoding(&gbk), Some(TextEncoding::Gb18030));
        // 二进制
        assert_eq!(detect_encoding(&[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02]), None);
    }

    #[test]
    fn decoding() {
        let (gbk, _, _) = encoding_rs::GBK.encode("中文内容");
        assert_eq!(decode_text(&gbk, TextEncoding::Gb18030), "中文内容");
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .iter()
            .copied()
            .chain("你好".encode_utf16().flat_map(|u| u.to_le_bytes()))
            .collect();
        assert_eq!(decode_text(&utf16, TextEncoding::Utf16Le), "你好");
        assert_eq!(decode_text(&[0xEF, 0xBB, 0xBF, b'a', b'b'], TextEncoding::Utf8Bom), "ab");
    }

    #[test]
    fn snippet_line_and_truncation() {
        let terms = parse_literal_query("needle");
        let text = "first line\nsecond line with needle inside\nthird";
        let s = snippet_from_text(text, &terms, false);
        assert_eq!(s, "second line with needle inside");
        // 长行截断
        let long = format!("{}needle{}", "a".repeat(300), "b".repeat(300));
        let s = snippet_from_text(&long, &terms, false);
        assert!(s.contains("needle"));
        assert!(s.chars().count() <= 202);
        assert!(s.starts_with('…'));
    }

    #[test]
    fn raw_scan_utf16_and_gbk() {
        let terms = parse_literal_query("机密");
        let needles = build_needles(&terms, false);
        // UTF-16LE 文本（模拟老式 doc 中的未压缩文本）
        let mut buf = vec![0u8; 64];
        buf.extend("这是机密文件内容".encode_utf16().flat_map(|u| u.to_le_bytes()));
        let m = raw_match(&buf, &needles);
        assert!(m.is_some());
        let (off, enc, _) = m.unwrap();
        assert_eq!(enc, RawEnc::Utf16Le);
        let snip = raw_snippet(&buf, off, enc, 4);
        assert!(snip.contains("机密"));
        // GBK 文本
        let (gbk, _, _) = encoding_rs::GBK.encode("这是机密文件内容");
        assert!(raw_match(&gbk, &needles).is_some());
        // ASCII 大小写不敏感（UTF-16）
        let terms = parse_literal_query("Hello");
        let needles = build_needles(&terms, false);
        let buf: Vec<u8> = "xx HELLO yy".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert!(raw_match(&buf, &needles).is_some());
        // 奇数偏移对齐的 UTF-16LE（二进制里文本起点不一定对齐）
        let mut odd = vec![0xAAu8];
        odd.extend("机密内容".encode_utf16().flat_map(|u| u.to_le_bytes()));
        let terms = parse_literal_query("机密");
        let needles = build_needles(&terms, false);
        let m = raw_match(&odd, &needles).expect("奇数对齐应命中");
        assert_eq!(m.1, RawEnc::Utf16Le);
        assert_eq!(m.0 % 2, 1);
        let snip = raw_snippet(&odd, m.0, m.1, 4);
        assert!(snip.contains("机密内容"), "got {snip:?}");
    }

    #[test]
    fn ooxml_docx_extraction() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("word/document.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>&#x4E16;&#x754C; docx</w:t></w:r></w:p><w:p><w:r><w:t>Second paragraph</w:t></w:r></w:p></w:body></w:document>"#,
        )
        .unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        match extract_ooxml(&bytes) {
            ExtractResult::Text(t) => {
                assert!(t.contains("Hello 世界 docx"), "got: {t:?}");
                assert!(t.contains("Second paragraph"));
            }
            _ => panic!("docx 抽取失败"),
        }
        // 普通 zip 不是 OOXML
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("readme.txt", opts).unwrap();
        zip.write_all(b"plain zip").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        assert!(matches!(extract_ooxml(&bytes), ExtractResult::NotOoxml));
    }

    #[test]
    fn ooxml_xlsx_extraction() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("xl/sharedStrings.xml", opts).unwrap();
        zip.write_all(br#"<sst><si><t>Quarterly</t></si><si><t>Report 2026</t></si></sst>"#).unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zip.write_all(br#"<worksheet><sheetData><row><c r="A1"><v>42</v></c><c r="B1" t="inlineStr"><is><t>InlineText</t></is></c></row></sheetData></worksheet>"#).unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        match extract_ooxml(&bytes) {
            ExtractResult::Text(t) => {
                assert!(t.contains("Quarterly"));
                assert!(t.contains("Report 2026"));
                assert!(t.contains("InlineText"));
            }
            _ => panic!("xlsx 抽取失败"),
        }
    }

    #[test]
    fn scan_bytes_text_and_binary() {
        let terms = parse_literal_query("needle");
        let needles = build_needles(&terms, false);
        let txt = b"some text with Needle inside";
        assert!(matches!(scan_bytes(txt, &terms, &needles, false, false), FileOutcome::Hit(_)));
        let bin = b"\x89PNG\r\n\x1a\n\x00\x00\x00needle\x00\x01";
        assert!(matches!(scan_bytes(bin, &terms, &needles, false, false), FileOutcome::SkippedBinary));
        assert!(matches!(scan_bytes(bin, &terms, &needles, false, true), FileOutcome::Hit(_)));
    }
}

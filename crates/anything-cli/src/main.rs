use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use anything_core::content::{self, ContentEvent, ContentOptions, ContentStats};
use anything_core::index::Index;
use anything_core::live::{LiveConfig, LiveEvent, LiveIndex};
use anything_core::search::{parse_scope, search_filename, HitKind, SearchOptions, ScopeDir};

#[derive(Parser)]
#[command(name = "anything", version, about = "Anything — 快速本地文件搜索")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 搜索文件
    Search(SearchArgs),
    /// 构建索引并输出统计
    Index(IndexArgs),
    /// 运行基准测试
    Bench(BenchArgs),
    /// 实时监听文件系统变化（USN 日志）并输出事件
    Watch(WatchArgs),
}

#[derive(Args)]
struct WatchArgs {
    /// 轮询间隔（毫秒）
    #[arg(long = "interval-ms", default_value_t = 500)]
    interval_ms: u64,
    /// 无 USN 日志的卷的定时整卷重扫间隔（秒）
    #[arg(long = "rescan-secs", default_value_t = 300)]
    rescan_secs: u64,
    /// 运行多少秒后退出，0 表示一直运行（Ctrl+C 退出）
    #[arg(long, default_value_t = 0)]
    seconds: u64,
    /// 每行输出一个 JSON 事件
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct SearchArgs {
    /// 查询词（多个参数以空格连接）
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    /// 按文件名搜索（默认）
    #[arg(long)]
    name: bool,
    /// 按文件内容搜索（与 --name 同用时默认任一满足，加 --all 为同时满足）
    #[arg(long)]
    content: bool,
    /// 同时满足文件名与内容（交集，需同时给出 --name 与 --content）
    #[arg(long)]
    all: bool,
    /// 内容扫描单文件大小上限（MB），0 表示不限
    #[arg(long = "max-size-mb", default_value_t = 64)]
    max_size_mb: u64,
    /// 内容扫描时也扫描二进制文件（原始字节，含图片/视频/压缩包/可执行文件）
    #[arg(long = "scan-binary")]
    scan_binary: bool,
    /// 内容扫描工作线程数，0 表示自动（SSD 用物理核数，HDD 每盘 1 线程）
    #[arg(long, default_value_t = 0)]
    threads: usize,
    /// 区分大小写
    #[arg(long)]
    case: bool,
    /// 匹配完整路径而不是仅文件名
    #[arg(long = "match-path")]
    match_path: bool,
    /// 限定搜索目录，可重复指定
    #[arg(long = "path")]
    paths: Vec<PathBuf>,
    /// 最多显示多少条结果，0 表示不限
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// 只输出路径，每行一条（供脚本对账使用）
    #[arg(long = "paths-only")]
    paths_only: bool,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct IndexArgs {
    /// 输出统计信息（默认行为）
    #[arg(long)]
    stats: bool,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct BenchArgs {
    /// 查询集文件
    #[arg(long, default_value = "bench/queries.toml")]
    queries: PathBuf,
    /// 每个查询运行次数
    #[arg(long, default_value_t = 5)]
    runs: usize,
    /// 每次搜索保留的结果上限（0 表示不限）
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// 与 Everything 命令行 es.exe 对照：对每条查询运行 `es.exe -get-result-count`
    #[arg(long = "compare-es")]
    compare_es: Option<PathBuf>,
    /// 同时运行查询集中的内容查询（[[content]] 条目，每条指定查询词与目录）
    #[arg(long)]
    content: bool,
    /// 每条内容查询运行次数
    #[arg(long = "content-runs", default_value_t = 1)]
    content_runs: usize,
    /// 内容查询时扫描二进制文件（原始字节）
    #[arg(long = "scan-binary")]
    scan_binary: bool,
    /// 内容查询单文件大小上限（MB），0 表示不限
    #[arg(long = "max-size-mb", default_value_t = 64)]
    max_size_mb: u64,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::Search(a) => run_search(a),
        Commands::Index(a) => run_index(a),
        Commands::Bench(a) => run_bench(a),
        Commands::Watch(a) => run_watch(a),
    }
}

// ---------- watch ----------

fn fmt_clock() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn event_json(ev: &LiveEvent) -> String {
    let v = match ev {
        LiveEvent::Created { drive, path } => serde_json::json!({
            "time": fmt_clock(), "kind": "created", "drive": format!("{}:", drive), "path": path
        }),
        LiveEvent::Renamed { drive, old_path, new_path } => serde_json::json!({
            "time": fmt_clock(), "kind": "renamed", "drive": format!("{}:", drive),
            "old_path": old_path, "new_path": new_path
        }),
        LiveEvent::Deleted { drive, path } => serde_json::json!({
            "time": fmt_clock(), "kind": "deleted", "drive": format!("{}:", drive), "path": path
        }),
        LiveEvent::Rescan { drive, reason, entries, elapsed_ms } => serde_json::json!({
            "time": fmt_clock(), "kind": "rescan", "drive": format!("{}:", drive),
            "reason": reason, "entries": entries, "elapsed_ms": elapsed_ms
        }),
        LiveEvent::Offline { drive, reason } => serde_json::json!({
            "time": fmt_clock(), "kind": "offline", "drive": format!("{}:", drive), "reason": reason
        }),
        LiveEvent::Online { drive, entries, elapsed_ms } => serde_json::json!({
            "time": fmt_clock(), "kind": "online", "drive": format!("{}:", drive),
            "entries": entries, "elapsed_ms": elapsed_ms
        }),
        LiveEvent::Error { drive, message } => serde_json::json!({
            "time": fmt_clock(), "kind": "error",
            "drive": drive.map(|d| format!("{}:", d)), "message": message
        }),
    };
    v.to_string()
}

fn event_text(ev: &LiveEvent) -> String {
    match ev {
        LiveEvent::Created { drive, path } => format!("+ [{}:] {}", drive, path),
        LiveEvent::Renamed { drive, old_path, new_path } => {
            format!("~ [{}:] {} -> {}", drive, old_path, new_path)
        }
        LiveEvent::Deleted { drive, path } => format!("- [{}:] {}", drive, path),
        LiveEvent::Rescan { drive, reason, entries, elapsed_ms } => format!(
            "* [{}:] 整卷重扫（{}）：{} 条，{:.0} ms",
            drive, reason, fmt_num(*entries), elapsed_ms
        ),
        LiveEvent::Offline { drive, reason } => format!("! [{}:] 卷离线：{}", drive, reason),
        LiveEvent::Online { drive, entries, elapsed_ms } => format!(
            "* [{}:] 卷恢复：{} 条，{:.0} ms",
            drive, fmt_num(*entries), elapsed_ms
        ),
        LiveEvent::Error { drive, message } => match drive {
            Some(d) => format!("! [{}:] {}", d, message),
            None => format!("! {}", message),
        },
    }
}

fn run_watch(args: WatchArgs) -> ExitCode {
    use std::io::Write;
    let config = LiveConfig {
        poll_interval: Duration::from_millis(args.interval_ms.max(50)),
        rescan_interval: Duration::from_secs(args.rescan_secs.max(1)),
    };
    let json = args.json;
    let cb = move |ev: LiveEvent| {
        if json {
            println!("{}", event_json(&ev));
        } else {
            println!("[{}] {}", fmt_clock(), event_text(&ev));
        }
        let _ = std::io::stdout().flush();
    };
    let live = LiveIndex::start(config, Some(Box::new(cb)));
    let empty = live.with_index(|idx| {
        if idx.volumes.is_empty() {
            true
        } else {
            let parts: Vec<String> = idx
                .volumes
                .iter()
                .map(|v| format!("{}: {} 条", v.drive, fmt_num(v.alive_count())))
                .collect();
            eprintln!(
                "已索引 {} 个卷（{}），开始监听变化（轮询间隔 {} ms）……",
                idx.volumes.len(),
                parts.join("，"),
                args.interval_ms
            );
            false
        }
    });
    if empty {
        eprintln!("错误：未能索引任何 NTFS 卷（需要管理员权限）。");
        return ExitCode::from(1);
    }
    if args.seconds > 0 {
        let deadline = Instant::now() + Duration::from_secs(args.seconds);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    } else {
        // 一直运行，直到 Ctrl+C 终止进程
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    drop(live);
    ExitCode::SUCCESS
}

// ---------- 通用格式化 ----------

fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{} B", n);
    }
    let mut v = n as f64;
    let mut u = 0usize;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{:.1} {}", v, UNITS[u])
}

fn fmt_mem(n: usize) -> String {
    format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
}

fn fmt_time(t: Option<std::time::SystemTime>) -> String {
    match t {
        Some(st) => {
            let dt: chrono::DateTime<chrono::Local> = st.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => "-".to_string(),
    }
}

fn pad_right(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - w))
    }
}

fn pad_left(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{}", " ".repeat(width - w), s)
    }
}

fn truncate_display(s: &str, max_w: usize) -> String {
    if UnicodeWidthStr::width(s) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max_w {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    if ok != 0 {
        (pmc.WorkingSetSize as u64, pmc.PagefileUsage as u64)
    } else {
        (0, 0)
    }
}

// ---------- index ----------

#[derive(Serialize)]
struct VolumeStatsJson {
    drive: String,
    entries: usize,
    files: usize,
    dirs: usize,
    reparse: usize,
    orphans: usize,
    records_seen: u64,
    source: &'static str,
    name_bytes: usize,
    memory_bytes: usize,
    elapsed_ms: f64,
}

#[derive(Serialize)]
struct IndexStatsJson {
    volumes: Vec<VolumeStatsJson>,
    total_entries: usize,
    index_memory_bytes: usize,
    working_set_bytes: u64,
    private_bytes: u64,
    elapsed_ms: f64,
    errors: Vec<String>,
}

fn run_index(args: IndexArgs) -> ExitCode {
    let index = Index::build_all();
    let (ws, private) = process_memory();

    if args.json {
        let out = IndexStatsJson {
            volumes: index
                .volumes
                .iter()
                .map(|v| VolumeStatsJson {
                    drive: format!("{}:", v.drive),
                    entries: v.len(),
                    files: v.files,
                    dirs: v.dirs,
                    reparse: v.reparse,
                    orphans: v.orphans,
                    records_seen: v.records_seen,
                    source: v.source,
                    name_bytes: v.names.len(),
                    memory_bytes: v.memory_bytes(),
                    elapsed_ms: v.elapsed.as_secs_f64() * 1000.0,
                })
                .collect(),
            total_entries: index.total_entries(),
            index_memory_bytes: index.memory_bytes(),
            working_set_bytes: ws,
            private_bytes: private,
            elapsed_ms: index.elapsed.as_secs_f64() * 1000.0,
            errors: index.errors.iter().map(|e| e.to_string()).collect(),
        };
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!("Anything 索引统计");
        println!(
            "{:<4} {:<4} {:>12} {:>12} {:>10} {:>8} {:>6} {:>11} {:>11} {:>9}",
            "卷", "来源", "条目数", "文件数", "目录数", "重解析点", "孤儿", "名称内存", "索引内存", "耗时ms"
        );
        for v in &index.volumes {
            println!(
                "{:<4} {:<4} {:>12} {:>12} {:>10} {:>8} {:>6} {:>11} {:>11} {:>9.0}",
                format!("{}:", v.drive),
                v.source,
                fmt_num(v.len()),
                fmt_num(v.files),
                fmt_num(v.dirs),
                fmt_num(v.reparse),
                fmt_num(v.orphans),
                fmt_mem(v.names.len()),
                fmt_mem(v.memory_bytes()),
                v.elapsed.as_secs_f64() * 1000.0
            );
        }
        println!(
            "{:<4} {:<4} {:>12} {:>12} {:>10} {:>8} {:>6} {:>11} {:>11} {:>9.0}",
            "合计",
            "",
            fmt_num(index.total_entries()),
            fmt_num(index.volumes.iter().map(|v| v.files).sum()),
            fmt_num(index.volumes.iter().map(|v| v.dirs).sum()),
            fmt_num(index.volumes.iter().map(|v| v.reparse).sum()),
            fmt_num(index.volumes.iter().map(|v| v.orphans).sum()),
            fmt_mem(index.volumes.iter().map(|v| v.names.len()).sum()),
            fmt_mem(index.memory_bytes()),
            index.elapsed.as_secs_f64() * 1000.0
        );
        println!(
            "总耗时: {:.2} s    进程内存: 工作集 {} / 私有 {}",
            index.elapsed.as_secs_f64(),
            fmt_bytes(ws),
            fmt_bytes(private)
        );
    }

    for e in &index.errors {
        eprintln!("警告：{e}");
    }
    if index.volumes.is_empty() {
        eprintln!("错误：未能索引任何 NTFS 卷（需要管理员权限）。");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

// ---------- search ----------

struct Row {
    name: String,
    path: String,
    size: Option<u64>,
    modified: Option<std::time::SystemTime>,
    kind: HitKind,
    snippet: Option<String>,
}

fn run_search(args: SearchArgs) -> ExitCode {
    let content_mode = args.content;
    let name_mode = args.name || !content_mode;
    let both_and = args.name && args.content && args.all;
    if args.all && !both_and {
        eprintln!("提示：--all 需要同时开启 --name 和 --content；已忽略 --all。");
    }
    let query = args.query.join(" ");
    let query = query.trim();
    if query.is_empty() {
        eprintln!("错误：查询词不能为空。");
        return ExitCode::from(2);
    }

    let t_index = Instant::now();
    let index = Arc::new(Index::build_all());
    let index_ms = t_index.elapsed().as_secs_f64() * 1000.0;
    if index.volumes.is_empty() {
        eprintln!("错误：未能索引任何 NTFS 卷（需要管理员权限）。");
        for e in &index.errors {
            eprintln!("  {e}");
        }
        return ExitCode::from(1);
    }
    for e in &index.errors {
        eprintln!("警告：{e}");
    }

    let mut scope = Vec::new();
    for p in &args.paths {
        let s = p.to_string_lossy();
        match parse_scope(&s) {
            Some(sc) => scope.push(sc),
            None => eprintln!("警告：忽略无效的路径过滤 {s}（需为 X:\\目录 形式）"),
        }
    }
    if content_mode {
        return run_content_search(index, query, &args, scope, index_ms, name_mode, both_and);
    }
    let opts = SearchOptions {
        case_sensitive: args.case,
        match_path: args.match_path,
        scope,
        limit: args.limit,
    };
    let outcome = search_filename(&index, query, &opts);
    let query_ms = outcome.elapsed.as_secs_f64() * 1000.0;

    let mut rows = Vec::with_capacity(outcome.hits.len());
    for h in &outcome.hits {
        let vol = &index.volumes[h.volume as usize];
        let name = vol.name(h.entry as usize).to_string();
        let path = vol.path_of(h.entry as usize);
        let (size, modified) = if args.paths_only && !args.json {
            (None, None)
        } else {
            let meta = std::fs::metadata(&path).ok();
            (
                meta.as_ref().map(|m| m.len()),
                meta.as_ref().and_then(|m| m.modified().ok()),
            )
        };
        rows.push(Row {
            name,
            path,
            size,
            modified,
            kind: h.kind,
            snippet: None,
        });
    }

    if args.json {
        #[derive(Serialize)]
        struct OutRow {
            name: String,
            path: String,
            size: Option<u64>,
            modified: Option<String>,
            #[serde(rename = "type")]
            kind: &'static str,
        }
        #[derive(Serialize)]
        struct Out {
            query_ms: f64,
            index_ms: f64,
            total_matches: usize,
            scanned_entries: usize,
            shown: usize,
            results: Vec<OutRow>,
        }
        let out = Out {
            query_ms,
            index_ms,
            total_matches: outcome.total_matches,
            scanned_entries: outcome.scanned_entries,
            shown: rows.len(),
            results: rows
                .iter()
                .map(|r| OutRow {
                    name: r.name.clone(),
                    path: r.path.clone(),
                    size: r.size,
                    modified: r.modified.map(|t| fmt_time(Some(t))),
                    kind: r.kind.as_str(),
                })
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else if args.paths_only {
        for r in &rows {
            println!("{}", r.path);
        }
    } else if rows.is_empty() {
        println!("（无结果）");
    } else {
        let name_w = rows
            .iter()
            .map(|r| UnicodeWidthStr::width(r.name.as_str()))
            .max()
            .unwrap_or(4)
            .clamp(12, 48);
        let path_w = rows
            .iter()
            .map(|r| UnicodeWidthStr::width(r.path.as_str()))
            .max()
            .unwrap_or(4);
        println!(
            "{}  {}  {}  {}",
            pad_right("名称", name_w),
            pad_right("路径", path_w),
            pad_left("大小", 10),
            "修改时间"
        );
        for r in &rows {
            let size = r.size.map(fmt_bytes).unwrap_or_else(|| "-".to_string());
            println!(
                "{}  {}  {}  {}",
                pad_right(&truncate_display(&r.name, name_w), name_w),
                pad_right(&r.path, path_w),
                pad_left(&size, 10),
                fmt_time(r.modified)
            );
        }
    }

    eprintln!(
        "查询耗时 {:.3} ms，命中 {} 条，显示 {} 条，扫描 {} 个条目，索引构建 {:.0} ms",
        query_ms,
        outcome.total_matches,
        rows.len(),
        fmt_num(outcome.scanned_entries),
        index_ms
    );
    ExitCode::SUCCESS
}

// ---------- content search ----------

#[derive(Serialize)]
struct JsonRow {
    name: String,
    path: String,
    size: Option<u64>,
    modified: Option<String>,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    snippet: Option<String>,
}

fn row_to_json(r: &Row) -> JsonRow {
    JsonRow {
        name: r.name.clone(),
        path: r.path.clone(),
        size: r.size,
        modified: r.modified.map(|t| fmt_time(Some(t))),
        kind: r.kind.as_str(),
        snippet: r.snippet.clone(),
    }
}

fn build_row(
    index: &Index,
    volume: u32,
    entry: u32,
    kind: HitKind,
    snippet: Option<String>,
    with_meta: bool,
) -> Row {
    let vol = &index.volumes[volume as usize];
    let name = vol.name(entry as usize).to_string();
    let path = vol.path_of(entry as usize);
    let (size, modified) = if with_meta {
        let meta = std::fs::metadata(&path).ok();
        (
            meta.as_ref().map(|m| m.len()),
            meta.as_ref().and_then(|m| m.modified().ok()),
        )
    } else {
        (None, None)
    };
    Row {
        name,
        path,
        size,
        modified,
        kind,
        snippet,
    }
}

fn cmp_row_name(a: &Row, b: &Row) -> std::cmp::Ordering {
    let al = a.name.to_lowercase();
    let bl = b.name.to_lowercase();
    al.cmp(&bl).then_with(|| a.path.cmp(&b.path))
}

fn print_scan_progress(p: &content::ProgressSnapshot) {
    use std::io::Write;
    let pct = if p.total_files > 0 {
        p.files_done as f64 * 100.0 / p.total_files as f64
    } else {
        100.0
    };
    eprint!(
        "\r扫描中 {}/{} ({:.1}%) 读取 {} 命中 {} 跳过二进制 {} 跳过超大 {} 错误 {} 用时 {:.1}s",
        fmt_num(p.files_done as usize),
        fmt_num(p.total_files as usize),
        pct,
        fmt_bytes(p.bytes_scanned),
        fmt_num(p.hits as usize),
        fmt_num(p.skipped_binary as usize),
        fmt_num(p.skipped_big as usize),
        fmt_num(p.errors as usize),
        p.elapsed.as_secs_f64()
    );
    let _ = std::io::stderr().flush();
}

#[allow(clippy::too_many_arguments)]
fn run_content_search(
    index: Arc<Index>,
    query: &str,
    args: &SearchArgs,
    scope: Vec<ScopeDir>,
    index_ms: f64,
    name_mode: bool,
    both_and: bool,
) -> ExitCode {
    let name_opts = SearchOptions {
        case_sensitive: args.case,
        match_path: args.match_path,
        scope: scope.clone(),
        limit: 0,
    };
    let content_opts = ContentOptions {
        case_sensitive: args.case,
        max_file_size: args.max_size_mb.saturating_mul(1024 * 1024),
        scan_binary: args.scan_binary,
        threads: args.threads,
        // 交集模式下候选集就是文件名命中集，核心层直接按显示上限提前停止
        limit: if both_and && args.limit > 0 { args.limit } else { 0 },
    };

    // 文件名命中：交集模式用作候选集；并集模式用于去重与"两者"标记
    let mut name_hits: Vec<(u32, u32)> = Vec::new();
    let mut name_set: HashSet<(u32, u32)> = HashSet::new();
    if name_mode {
        let out = search_filename(&index, query, &name_opts);
        for h in &out.hits {
            name_hits.push((h.volume, h.entry));
            name_set.insert((h.volume, h.entry));
        }
    }
    let candidates = if both_and {
        content::candidates_from_entries(&index, name_hits.iter().copied())
    } else {
        content::collect_scope_candidates(&index, &scope)
    };

    let scan = content::start_content_scan(index.volumes.clone(), query, candidates, content_opts);
    let total_candidates = scan.total_files();
    let limit = args.limit;
    let json = args.json;

    // JSON 模式收集
    struct Collected {
        volume: u32,
        entry: u32,
        kind: HitKind,
        snippet: Option<String>,
    }
    let mut collected: Vec<Collected> = Vec::new();
    let mut collected_pos: HashMap<(u32, u32), usize> = HashMap::new();

    // 文本模式流式输出
    let mut printed_rows = 0usize;
    let mut printed_entries: HashSet<(u32, u32)> = HashSet::new();
    if name_mode && !both_and {
        for &(volume, entry) in &name_hits {
            if json {
                collected_pos.insert((volume, entry), collected.len());
                collected.push(Collected {
                    volume,
                    entry,
                    kind: HitKind::Filename,
                    snippet: None,
                });
            } else {
                if limit > 0 && printed_rows >= limit {
                    scan.stop();
                    break;
                }
                let path = index.volumes[volume as usize].path_of(entry as usize);
                println!("[文件名] {}", path);
                printed_entries.insert((volume, entry));
                printed_rows += 1;
            }
        }
    }

    let mut last_progress = Instant::now();
    let mut progress_shown = false;
    let mut stats: Option<ContentStats> = None;
    loop {
        match scan.rx.recv_timeout(Duration::from_millis(200)) {
            Ok(ContentEvent::Hit(hit)) => {
                let key = (hit.volume, hit.entry);
                if json {
                    if both_and {
                        collected_pos.insert(key, collected.len());
                        collected.push(Collected {
                            volume: hit.volume,
                            entry: hit.entry,
                            kind: HitKind::Both,
                            snippet: Some(hit.snippet),
                        });
                    } else if let Some(&pos) = collected_pos.get(&key) {
                        collected[pos].kind = HitKind::Both;
                        collected[pos].snippet = Some(hit.snippet);
                    } else {
                        collected_pos.insert(key, collected.len());
                        collected.push(Collected {
                            volume: hit.volume,
                            entry: hit.entry,
                            kind: HitKind::Content,
                            snippet: Some(hit.snippet),
                        });
                    }
                } else if both_and {
                    if limit > 0 && printed_rows >= limit {
                        scan.stop();
                        continue;
                    }
                    println!("[文件名+内容] {}", hit.path);
                    println!("    {}", hit.snippet);
                    printed_rows += 1;
                } else if printed_entries.contains(&key) {
                    // 已作为文件名命中显示：补充内容片段，标记为两者，不重复计数
                    println!("[文件名+内容] {}", hit.path);
                    println!("    {}", hit.snippet);
                } else {
                    if limit > 0 && printed_rows >= limit {
                        scan.stop();
                        continue;
                    }
                    println!("[内容] {}", hit.path);
                    println!("    {}", hit.snippet);
                    printed_entries.insert(key);
                    printed_rows += 1;
                }
            }
            Ok(ContentEvent::Done(s)) => {
                stats = Some(s);
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if !json && last_progress.elapsed() >= Duration::from_millis(500) {
                    print_scan_progress(&scan.progress());
                    last_progress = Instant::now();
                    progress_shown = true;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if progress_shown {
        eprintln!();
    }
    let stats = stats.unwrap_or_else(|| {
        let p = scan.progress();
        ContentStats {
            files_done: p.files_done,
            bytes_scanned: p.bytes_scanned,
            hits: p.hits,
            skipped_binary: p.skipped_binary,
            skipped_big: p.skipped_big,
            errors: p.errors,
            elapsed: p.elapsed,
            stopped: true,
        }
    });

    if json {
        let mut rows: Vec<Row> = collected
            .into_iter()
            .map(|c| build_row(&index, c.volume, c.entry, c.kind, c.snippet, true))
            .collect();
        rows.sort_by(cmp_row_name);
        let total_matches = rows.len();
        if limit > 0 && rows.len() > limit {
            rows.truncate(limit);
        }
        #[derive(Serialize)]
        struct Out {
            index_ms: f64,
            scan_ms: f64,
            candidates: u64,
            files_done: u64,
            bytes_scanned: u64,
            skipped_binary: u64,
            skipped_big: u64,
            errors: u64,
            total_matches: usize,
            shown: usize,
            results: Vec<JsonRow>,
        }
        let out = Out {
            index_ms,
            scan_ms: stats.elapsed.as_secs_f64() * 1000.0,
            candidates: total_candidates,
            files_done: stats.files_done,
            bytes_scanned: stats.bytes_scanned,
            skipped_binary: stats.skipped_binary,
            skipped_big: stats.skipped_big,
            errors: stats.errors,
            total_matches,
            shown: rows.len(),
            results: rows.iter().map(row_to_json).collect(),
        };
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        if printed_rows == 0 {
            println!("（无结果）");
        }
        eprintln!(
            "内容扫描完成：候选 {}，处理 {}，读取 {}，命中 {}，跳过二进制 {}，跳过超大 {}，错误 {}，用时 {:.2}s，索引构建 {:.0} ms",
            fmt_num(total_candidates as usize),
            fmt_num(stats.files_done as usize),
            fmt_bytes(stats.bytes_scanned),
            fmt_num(stats.hits as usize),
            fmt_num(stats.skipped_binary as usize),
            fmt_num(stats.skipped_big as usize),
            fmt_num(stats.errors as usize),
            stats.elapsed.as_secs_f64(),
            index_ms
        );
    }
    ExitCode::SUCCESS
}

// ---------- bench ----------

#[derive(Deserialize, Default)]
struct QueryFile {
    #[serde(default)]
    filename: Vec<String>,
    #[serde(default)]
    content: Vec<ContentQuery>,
}

#[derive(Deserialize, Clone)]
struct ContentQuery {
    query: String,
    path: String,
}

#[derive(Serialize)]
struct BenchContentOut {
    query: String,
    path: String,
    matches: usize,
    elapsed_ms: f64,
    files_done: u64,
    bytes_scanned: u64,
    skipped_binary: u64,
    skipped_big: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    es_matches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    es_ms: Option<f64>,
}

#[derive(Serialize)]
struct BenchQueryOut {
    query: String,
    matches: usize,
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    es_matches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    es_ms: Option<f64>,
}

#[derive(Serialize)]
struct BenchSummaryOut {
    query_count: usize,
    runs: usize,
    samples: usize,
    median_ms: f64,
    mean_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Serialize)]
struct BenchOut {
    queries: Vec<BenchQueryOut>,
    summary: BenchSummaryOut,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    content: Vec<BenchContentOut>,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn run_bench(args: BenchArgs) -> ExitCode {
    let text = match std::fs::read_to_string(&args.queries) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("错误：无法读取查询集 {}：{e}", args.queries.display());
            return ExitCode::from(2);
        }
    };
    let qf: QueryFile = match toml::from_str(&text) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("错误：查询集格式无效：{e}");
            return ExitCode::from(2);
        }
    };
    if qf.filename.is_empty() {
        eprintln!("错误：查询集中没有 filename 查询。");
        return ExitCode::from(2);
    }

    let index = Index::build_all();
    if index.volumes.is_empty() {
        eprintln!("错误：未能索引任何 NTFS 卷（需要管理员权限）。");
        return ExitCode::from(1);
    }
    let opts = SearchOptions {
        limit: args.limit,
        ..SearchOptions::default()
    };
    let runs = args.runs.max(1);

    let mut per_query: Vec<BenchQueryOut> = Vec::with_capacity(qf.filename.len());
    let mut all_samples: Vec<f64> = Vec::with_capacity(qf.filename.len() * runs);
    for q in &qf.filename {
        let mut samples: Vec<f64> = Vec::with_capacity(runs);
        let mut matches = 0usize;
        for _ in 0..runs {
            let out = search_filename(&index, q, &opts);
            samples.push(out.elapsed.as_secs_f64() * 1000.0);
            matches = out.total_matches;
        }
        let mut sorted = samples.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        all_samples.extend_from_slice(&samples);
        let (es_matches, es_ms) = match &args.compare_es {
            Some(es_path) => {
                let t = Instant::now();
                // es.exe 把带空格的单个参数当作字面短语；多关键词需拆成多个参数才等价于空格 AND
                let mut cmd = std::process::Command::new(es_path);
                cmd.arg("-get-result-count");
                for part in q.split_whitespace() {
                    cmd.arg(part);
                }
                let out = cmd.output();
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let count = out.ok().and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<usize>()
                        .ok()
                });
                (count, Some(ms))
            }
            None => (None, None),
        };
        per_query.push(BenchQueryOut {
            query: q.clone(),
            matches,
            median_ms: median(&sorted),
            min_ms: *sorted.first().unwrap(),
            max_ms: *sorted.last().unwrap(),
            es_matches,
            es_ms,
        });
    }
    let mut all_sorted = all_samples.clone();
    all_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = if all_samples.is_empty() {
        0.0
    } else {
        all_samples.iter().sum::<f64>() / all_samples.len() as f64
    };
    let summary = BenchSummaryOut {
        query_count: qf.filename.len(),
        runs,
        samples: all_samples.len(),
        median_ms: median(&all_sorted),
        mean_ms: mean,
        p95_ms: percentile(&all_sorted, 95.0),
        p99_ms: percentile(&all_sorted, 99.0),
        max_ms: *all_sorted.last().unwrap_or(&0.0),
    };
    // 内容查询基准（可选）
    let mut content_out: Vec<BenchContentOut> = Vec::new();
    if args.content {
        if qf.content.is_empty() {
            eprintln!("提示：查询集中没有 [[content]] 内容查询条目。");
        }
        let copts = ContentOptions {
            case_sensitive: false,
            max_file_size: args.max_size_mb.saturating_mul(1024 * 1024),
            scan_binary: args.scan_binary,
            threads: 0,
            limit: 0,
        };
        for cq in &qf.content {
            let Some(sc) = parse_scope(&cq.path) else {
                eprintln!("警告：内容查询路径无效，已跳过：{}", cq.path);
                continue;
            };
            let scope = vec![sc];
            let candidates = content::collect_scope_candidates(&index, &scope);
            let cruns = args.content_runs.max(1);
            let mut samples: Vec<f64> = Vec::with_capacity(cruns);
            let mut hits = 0usize;
            let mut last_stats: Option<ContentStats> = None;
            for _ in 0..cruns {
                let scan = content::start_content_scan(
                    index.volumes.clone(),
                    &cq.query,
                    candidates.clone(),
                    copts.clone(),
                );
                let mut h = 0usize;
                let mut done: Option<ContentStats> = None;
                loop {
                    match scan.rx.recv() {
                        Ok(ContentEvent::Hit(_)) => h += 1,
                        Ok(ContentEvent::Done(st)) => {
                            done = Some(st);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if let Some(st) = done {
                    samples.push(st.elapsed.as_secs_f64() * 1000.0);
                    last_stats = Some(st);
                }
                hits = h;
            }
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let elapsed_ms = median(&samples);
            let (es_matches, es_ms) = match &args.compare_es {
                Some(es_path) => {
                    let t = Instant::now();
                    let out = std::process::Command::new(es_path)
                        .arg("-get-result-count")
                        .arg("-path")
                        .arg(&cq.path)
                        .arg(format!("content:{}", cq.query))
                        .output();
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    let count = out.ok().and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .trim()
                            .parse::<usize>()
                            .ok()
                    });
                    (count, Some(ms))
                }
                None => (None, None),
            };
            let st = last_stats.unwrap_or(ContentStats {
                files_done: 0,
                bytes_scanned: 0,
                hits: hits as u64,
                skipped_binary: 0,
                skipped_big: 0,
                errors: 0,
                elapsed: Duration::ZERO,
                stopped: false,
            });
            content_out.push(BenchContentOut {
                query: cq.query.clone(),
                path: cq.path.clone(),
                matches: hits,
                elapsed_ms,
                files_done: st.files_done,
                bytes_scanned: st.bytes_scanned,
                skipped_binary: st.skipped_binary,
                skipped_big: st.skipped_big,
                es_matches,
                es_ms,
            });
        }
    }

    let out = BenchOut {
        queries: per_query,
        summary,
        content: content_out,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "索引构建 {:.0} ms，条目 {}，查询数 {}，每查询 {} 次",
            index.elapsed.as_secs_f64() * 1000.0,
            fmt_num(index.total_entries()),
            out.summary.query_count,
            runs
        );
        let qw = out
            .queries
            .iter()
            .map(|q| UnicodeWidthStr::width(q.query.as_str()))
            .max()
            .unwrap_or(4)
            .clamp(12, 40);
        if args.compare_es.is_some() {
            println!(
                "{}  {:>8}  {:>8}  {:>6}  {:>10}  {:>10}",
                pad_right("查询", qw),
                pad_left("Anything", 8),
                pad_left("ES", 8),
                pad_left("差", 6),
                pad_left("Anything中位ms", 10),
                pad_left("ES进程ms", 10)
            );
            for q in &out.queries {
                let es = q.es_matches;
                let diff = es
                    .map(|e| q.matches as i64 - e as i64)
                    .map(|d| format!("{:+}", d))
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{}  {:>8}  {:>8}  {:>6}  {:>10.3}  {:>10.1}",
                    pad_right(&truncate_display(&q.query, qw), qw),
                    fmt_num(q.matches),
                    es.map(fmt_num).unwrap_or_else(|| "-".to_string()),
                    diff,
                    q.median_ms,
                    q.es_ms.unwrap_or(0.0)
                );
            }
        } else {
            println!(
                "{}  {:>8}  {:>10}  {:>10}  {:>10}",
                pad_right("查询", qw),
                pad_left("命中数", 8),
                pad_left("中位数ms", 10),
                pad_left("最小ms", 10),
                pad_left("最大ms", 10)
            );
            for q in &out.queries {
                println!(
                    "{}  {:>8}  {:>10.3}  {:>10.3}  {:>10.3}",
                    pad_right(&truncate_display(&q.query, qw), qw),
                    fmt_num(q.matches),
                    q.median_ms,
                    q.min_ms,
                    q.max_ms
                );
            }
        }
        let s = &out.summary;
        println!(
            "汇总（{} 个查询 × {} 次 = {} 样本）：中位数 {:.3} ms，平均 {:.3} ms，P95 {:.3} ms，P99 {:.3} ms，最大 {:.3} ms",
            s.query_count, s.runs, s.samples, s.median_ms, s.mean_ms, s.p95_ms, s.p99_ms, s.max_ms
        );
        if !out.content.is_empty() {
            println!();
            println!(
                "内容查询基准（每查询 {} 次；Anything 为进程内扫描计时，ES 为 es.exe 端到端耗时）",
                args.content_runs.max(1)
            );
            let cqw = out
                .content
                .iter()
                .map(|c| UnicodeWidthStr::width(c.query.as_str()))
                .max()
                .unwrap_or(4)
                .clamp(8, 24);
            let pw = 34usize;
            println!(
                "{}  {}  {:>9}  {:>9}  {:>7}  {:>12}  {:>10}  {:>7}",
                pad_right("查询", cqw),
                pad_right("目录", pw),
                pad_left("Anything", 9),
                pad_left("ES", 9),
                pad_left("差", 7),
                pad_left("Anything ms", 12),
                pad_left("ES ms", 10),
                pad_left("加速比", 7)
            );
            for c in &out.content {
                let es = c.es_matches;
                let diff = es
                    .map(|e| c.matches as i64 - e as i64)
                    .map(|d| format!("{:+}", d))
                    .unwrap_or_else(|| "-".to_string());
                let speedup = match (es, c.elapsed_ms > 0.0) {
                    (Some(_), true) => format!("{:.1}x", c.es_ms.unwrap_or(0.0) / c.elapsed_ms),
                    _ => "-".to_string(),
                };
                let dir = truncate_display(&c.path, pw);
                println!(
                    "{}  {}  {:>9}  {:>9}  {:>7}  {:>12.1}  {:>10}  {:>7}",
                    pad_right(&truncate_display(&c.query, cqw), cqw),
                    pad_right(&dir, pw),
                    fmt_num(c.matches),
                    es.map(fmt_num).unwrap_or_else(|| "-".to_string()),
                    diff,
                    c.elapsed_ms,
                    c.es_ms
                        .map(|m| format!("{:.0}", m))
                        .unwrap_or_else(|| "-".to_string()),
                    speedup
                );
            }
        }
    }
    ExitCode::SUCCESS
}

#[allow(dead_code)]
fn _unused(_: Duration) {}

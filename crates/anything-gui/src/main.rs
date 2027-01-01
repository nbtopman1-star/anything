//! Anything GUI（egui/eframe）：搜索框 + 文件名/内容勾选 + 虚拟结果表 + 命中片段预览。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};

use anything_core::content::{
    self, ContentEvent, ContentHit, ContentOptions, ContentScan, ContentStats,
};
use anything_core::index::Index;
use anything_core::live::{LiveConfig, LiveEvent, LiveIndex};
use anything_core::query::{parse_query, Term};
use anything_core::search::{
    parse_scope, search_filename, HitKind, ScopeDir, SearchHit, SearchOptions,
};

// ---------- 配置 ----------

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    window_w: f32,
    window_h: f32,
    check_name: bool,
    check_content: bool,
    match_all: bool,
    case_sensitive: bool,
    match_path: bool,
    scan_binary: bool,
    max_size_mb: u64,
    sort_key: String,
    sort_asc: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            window_w: 1180.0,
            window_h: 720.0,
            check_name: true,
            check_content: false,
            match_all: false,
            case_sensitive: false,
            match_path: false,
            scan_binary: false,
            max_size_mb: 64,
            sort_key: "name".into(),
            sort_asc: true,
        }
    }
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("anything").join("config.toml")
}

fn load_config() -> Config {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &Config) {
    let p = config_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = toml::to_string_pretty(cfg) {
        let _ = std::fs::write(p, s);
    }
}

// ---------- 排序 ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Path,
    Size,
    Modified,
    Kind,
}

impl SortKey {
    fn as_str(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Path => "path",
            SortKey::Size => "size",
            SortKey::Modified => "modified",
            SortKey::Kind => "kind",
        }
    }
    fn from_str(s: &str) -> SortKey {
        match s {
            "path" => SortKey::Path,
            "size" => SortKey::Size,
            "modified" => SortKey::Modified,
            "kind" => SortKey::Kind,
            _ => SortKey::Name,
        }
    }
}

// ---------- 结果模型 ----------

#[derive(Clone, Copy)]
enum RowRef {
    Name(u32),
    Content(u32),
}

struct ContentRow {
    volume: u32,
    entry: u32,
    name: String,
    name_ci: String,
    path: String,
    snippet: String,
    kind: HitKind,
}

struct RowView {
    key: (u32, u32),
    name: String,
    path: String,
    is_dir: bool,
    kind: HitKind,
    snippet: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanMode {
    ContentOnly,
    Or,
    And,
}

enum MenuAction {
    Open,
    OpenFolder,
    CopyPath,
}

// ---------- 应用 ----------

struct AnythingApp {
    live_rx: Receiver<Result<LiveIndex, String>>,
    live: Option<LiveIndex>,
    live_events: Receiver<LiveEvent>,
    startup_error: Option<String>,

    cfg: Config,

    query: String,
    focus_requested: bool,
    refocus_search: bool,
    search_has_focus: bool,

    path_filters: Vec<(String, ScopeDir)>,

    // 文件名结果（紧凑引用，按名称升序）
    name_hits: Vec<SearchHit>,
    // 内容结果
    name_set: HashMap<(u32, u32), u32>,
    content_rows: Vec<ContentRow>,
    both_keys: HashSet<(u32, u32)>,
    snippets: HashMap<(u32, u32), String>,
    order: Vec<RowRef>,
    order_dirty: bool,
    last_resort: Instant,
    sort_key: SortKey,
    sort_asc: bool,
    sort_note: Option<String>,

    selected: Option<usize>,
    scroll_to_selected: bool,

    scan: Option<ContentScan>,
    scan_mode: ScanMode,
    scan_query: String,
    scan_finished: Option<ContentStats>,

    meta_cache: HashMap<(u32, u32), (Option<u64>, Option<SystemTime>)>,
    icons: icons::IconCache,

    search_dirty: bool,
    last_edit: Instant,
    last_search: Instant,

    index_count: usize,
    volume_count: usize,
    status_msg: String,
}

impl AnythingApp {
    fn new(cc: &eframe::CreationContext<'_>, cfg: Config) -> Self {
        install_cjk_font(&cc.egui_ctx);
        let ctx_for_events = cc.egui_ctx.clone();
        let (live_tx, live_rx) = channel::<Result<LiveIndex, String>>();
        let (ev_tx, live_events) = channel::<LiveEvent>();
        std::thread::Builder::new()
            .name("anything-gui-init".into())
            .spawn(move || {
                let ev_tx = std::sync::Mutex::new(ev_tx);
                let live = LiveIndex::start(
                    LiveConfig::default(),
                    Some(Box::new(move |ev| {
                        if let Ok(tx) = ev_tx.lock() {
                            let _ = tx.send(ev);
                        }
                        ctx_for_events.request_repaint();
                    })),
                );
                let _ = live_tx.send(Ok(live));
            })
            .expect("启动索引线程失败");

        let sort_key = SortKey::from_str(&cfg.sort_key);
        AnythingApp {
            live_rx,
            live: None,
            live_events,
            startup_error: None,
            sort_key,
            sort_asc: cfg.sort_asc,
            cfg,
            query: String::new(),
            focus_requested: true,
            refocus_search: false,
            search_has_focus: true,
            path_filters: Vec::new(),
            name_hits: Vec::new(),
            name_set: HashMap::new(),
            content_rows: Vec::new(),
            both_keys: HashSet::new(),
            snippets: HashMap::new(),
            order: Vec::new(),
            order_dirty: false,
            last_resort: Instant::now(),
            sort_note: None,
            selected: None,
            scroll_to_selected: false,
            scan: None,
            scan_mode: ScanMode::ContentOnly,
            scan_query: String::new(),
            scan_finished: None,
            meta_cache: HashMap::new(),
            icons: icons::IconCache::new(),
            search_dirty: false,
            last_edit: Instant::now(),
            last_search: Instant::now(),
            index_count: 0,
            volume_count: 0,
            status_msg: String::new(),
        }
    }

    /// 是否处于"同时满足"模式：文件名与内容都勾选且选择了交集
    fn and_active(&self) -> bool {
        self.cfg.check_name && self.cfg.check_content && self.cfg.match_all
    }

    fn search_options(&self) -> SearchOptions {
        SearchOptions {
            case_sensitive: self.cfg.case_sensitive,
            match_path: self.cfg.match_path,
            scope: self.path_filters.iter().map(|(_, s)| s.clone()).collect(),
            limit: 0,
        }
    }

    fn refresh_name_results(&mut self, reset_content: bool) {
        let Some(live) = &self.live else {
            return;
        };
        let query = self.query.trim().to_string();
        let index_arc = live.index_handle();
        let guard = index_arc.read().unwrap_or_else(|e| e.into_inner());
        if query.is_empty() || !self.cfg.check_name || self.and_active() {
            self.name_hits.clear();
        } else {
            let opts = self.search_options();
            let out = search_filename(&guard, &query, &opts);
            self.name_hits = out.hits;
        }
        drop(guard);
        if reset_content {
            self.content_rows.clear();
            self.both_keys.clear();
            self.snippets.clear();
            self.name_set.clear();
            self.scan_finished = None;
        }
        self.last_search = Instant::now();
        self.resort();
    }

    fn stop_scan(&mut self) {
        if let Some(scan) = self.scan.take() {
            scan.stop();
            self.status_msg = "已停止内容扫描".into();
        }
    }

    /// 查询词或选项变化：停止扫描、清空内容结果、触发文件名重新搜索。
    fn on_query_or_options_changed(&mut self, query_changed: bool) {
        if self.scan.is_some() {
            self.stop_scan();
        }
        self.content_rows.clear();
        self.both_keys.clear();
        self.snippets.clear();
        self.name_set.clear();
        self.scan_finished = None;
        self.order_dirty = false;
        self.meta_cache.clear();
        if query_changed {
            self.search_dirty = true;
            self.last_edit = Instant::now();
            if !self.cfg.check_name {
                self.name_hits.clear();
                self.resort();
            }
        } else {
            self.refresh_name_results(true);
        }
    }

    /// 追加一个路径过滤目录（大小写不敏感去重）；返回是否新增。
    fn add_path_filter(&mut self, disp: &str) -> bool {
        let Some(scope) = parse_scope(disp) else {
            return false;
        };
        if self.path_filters.iter().any(|(d, _)| d.eq_ignore_ascii_case(disp)) {
            return false;
        }
        self.path_filters.push((disp.to_string(), scope));
        true
    }

    fn start_content_scan(&mut self) {
        let Some(index_arc) = self.live.as_ref().map(|l| l.index_handle()) else {
            return;
        };
        let query = self.query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.stop_scan();
        let guard = index_arc.read().unwrap_or_else(|e| e.into_inner());
        let opts = self.search_options();
        let both_and = self.and_active();

        self.content_rows.clear();
        self.both_keys.clear();
        self.snippets.clear();
        self.name_set.clear();
        self.scan_finished = None;
        self.meta_cache.clear();

        let candidates;
        if both_and {
            // 同时满足：候选集 = 文件名命中集中的文件
            let out = search_filename(&guard, &query, &opts);
            let refs: Vec<(u32, u32)> = out.hits.iter().map(|h| (h.volume, h.entry)).collect();
            candidates = content::candidates_from_entries(&guard, refs);
            self.name_hits.clear();
            self.scan_mode = ScanMode::And;
        } else if self.cfg.check_name {
            // 任一满足：文件名命中即时显示，内容扫描全部候选
            let out = search_filename(&guard, &query, &opts);
            self.name_hits = out.hits;
            self.name_set = self
                .name_hits
                .iter()
                .enumerate()
                .map(|(i, h)| ((h.volume, h.entry), i as u32))
                .collect();
            candidates = content::collect_scope_candidates(&guard, &opts.scope);
            self.scan_mode = ScanMode::Or;
        } else {
            self.name_hits.clear();
            candidates = content::collect_scope_candidates(&guard, &opts.scope);
            self.scan_mode = ScanMode::ContentOnly;
        }
        let volumes = guard.volumes.clone();
        drop(guard);

        let content_opts = ContentOptions {
            case_sensitive: self.cfg.case_sensitive,
            max_file_size: self.cfg.max_size_mb.saturating_mul(1024 * 1024),
            scan_binary: self.cfg.scan_binary,
            threads: 0,
            limit: 0,
        };
        let scan = content::start_content_scan(volumes, &query, candidates, content_opts);
        self.scan = Some(scan);
        self.scan_query = query;
        self.status_msg = "正在扫描内容…（按 Esc 停止，修改查询词会自动中止）".into();
        self.resort();
    }

    fn on_content_hit(&mut self, hit: ContentHit) {
        let key = (hit.volume, hit.entry);
        if self.scan_mode == ScanMode::And {
            self.content_rows.push(ContentRow {
                volume: hit.volume,
                entry: hit.entry,
                name_ci: hit.name.to_lowercase(),
                name: hit.name,
                path: hit.path,
                snippet: hit.snippet,
                kind: HitKind::Both,
            });
            self.order_dirty = true;
        } else if self.scan_mode == ScanMode::Or && self.name_set.contains_key(&key) {
            self.both_keys.insert(key);
            self.snippets.insert(key, hit.snippet);
            if self.sort_key == SortKey::Kind {
                self.order_dirty = true;
            }
        } else {
            self.content_rows.push(ContentRow {
                volume: hit.volume,
                entry: hit.entry,
                name_ci: hit.name.to_lowercase(),
                name: hit.name,
                path: hit.path,
                snippet: hit.snippet,
                kind: HitKind::Content,
            });
            self.order_dirty = true;
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        let Some(scan) = &self.scan else {
            return;
        };
        let mut hits: Vec<ContentHit> = Vec::new();
        let mut done: Option<ContentStats> = None;
        let mut disconnected = false;
        for _ in 0..4000 {
            match scan.rx.try_recv() {
                Ok(ContentEvent::Hit(h)) => hits.push(h),
                Ok(ContentEvent::Done(s)) => {
                    done = Some(s);
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        for h in hits {
            self.on_content_hit(h);
        }
        if let Some(s) = done {
            self.scan = None;
            self.scan_finished = Some(s);
            self.status_msg = format!(
                "内容扫描完成：命中 {} 条，读取 {}，用时 {:.2}s",
                s.hits,
                fmt_bytes(s.bytes_scanned),
                s.elapsed.as_secs_f64()
            );
            self.resort();
        } else if disconnected {
            self.scan = None;
        } else {
            if self.order_dirty && self.last_resort.elapsed() >= Duration::from_millis(250) {
                self.resort();
            }
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    fn row_key(&self, r: RowRef) -> (u32, u32) {
        match r {
            RowRef::Name(i) => {
                let h = self.name_hits[i as usize];
                (h.volume, h.entry)
            }
            RowRef::Content(i) => {
                let c = &self.content_rows[i as usize];
                (c.volume, c.entry)
            }
        }
    }

    fn resolve_row(&self, r: RowRef, g: Option<&Index>) -> Option<RowView> {
        match r {
            RowRef::Name(i) => {
                let h = *self.name_hits.get(i as usize)?;
                let g = g?;
                let vol = g.volumes.get(h.volume as usize)?;
                let entry = h.entry as usize;
                let key = (h.volume, h.entry);
                let kind = if self.both_keys.contains(&key) {
                    HitKind::Both
                } else {
                    HitKind::Filename
                };
                Some(RowView {
                    key,
                    name: vol.name(entry).to_string(),
                    path: vol.path_of(entry),
                    is_dir: vol.is_dir(entry),
                    kind,
                    snippet: self.snippets.get(&key).cloned(),
                })
            }
            RowRef::Content(i) => {
                let c = self.content_rows.get(i as usize)?;
                Some(RowView {
                    key: (c.volume, c.entry),
                    name: c.name.clone(),
                    path: c.path.clone(),
                    is_dir: false,
                    kind: c.kind,
                    snippet: Some(c.snippet.clone()),
                })
            }
        }
    }

    fn resort(&mut self) {
        self.order_dirty = false;
        self.last_resort = Instant::now();
        let n_name = self.name_hits.len();
        let n_content = self.content_rows.len();
        let total = n_name + n_content;
        if total == 0 {
            self.order.clear();
            self.selected = None;
            return;
        }
        let selected_key = self
            .selected
            .and_then(|i| self.order.get(i).copied())
            .map(|r| self.row_key(r));
        let index_arc = self.live.as_ref().map(|l| l.index_handle());
        let guard = index_arc
            .as_ref()
            .map(|a| a.read().unwrap_or_else(|e| e.into_inner()));
        let g: Option<&Index> = guard.as_deref();

        let mut note: Option<String> = None;
        let mut order: Vec<RowRef> = Vec::with_capacity(total);
        let name_order = |asc: bool, out: &mut Vec<RowRef>| {
            if asc {
                for i in 0..n_name {
                    out.push(RowRef::Name(i as u32));
                }
            } else {
                for i in (0..n_name).rev() {
                    out.push(RowRef::Name(i as u32));
                }
            }
        };

        match self.sort_key {
            SortKey::Name if n_content == 0 => name_order(self.sort_asc, &mut order),
            SortKey::Kind => {
                for i in 0..n_name {
                    order.push(RowRef::Name(i as u32));
                }
                for i in 0..n_content {
                    order.push(RowRef::Content(i as u32));
                }
                let name_hits = &self.name_hits;
                let content_rows = &self.content_rows;
                let both_keys = &self.both_keys;
                let kind_rank = |r: RowRef| -> u8 {
                    match r {
                        RowRef::Name(i) => {
                            let h = name_hits[i as usize];
                            if both_keys.contains(&(h.volume, h.entry)) {
                                2
                            } else {
                                0
                            }
                        }
                        RowRef::Content(i) => {
                            if content_rows[i as usize].kind == HitKind::Both {
                                2
                            } else {
                                1
                            }
                        }
                    }
                };
                let name_of = |r: RowRef| -> &str {
                    match r {
                        RowRef::Name(i) => {
                            let h = name_hits[i as usize];
                            g.and_then(|ix| {
                                ix.volumes
                                    .get(h.volume as usize)
                                    .map(|v| v.name(h.entry as usize))
                            })
                            .unwrap_or("")
                        }
                        RowRef::Content(i) => &content_rows[i as usize].name_ci,
                    }
                };
                order.sort_by(|&a, &b| {
                    kind_rank(a)
                        .cmp(&kind_rank(b))
                        .then_with(|| cmp_name_ci(name_of(a), name_of(b)))
                });
                if !self.sort_asc {
                    order.reverse();
                }
            }
            SortKey::Path => {
                if total > 300_000 {
                    note = Some(format!(
                        "结果 {} 条超过 30 万，按路径排序已忽略，保持按名称排序",
                        total
                    ));
                    name_order(self.sort_asc, &mut order);
                } else {
                    let mut keyed: Vec<(String, RowRef)> = Vec::with_capacity(total);
                    for i in 0..n_name {
                        let h = self.name_hits[i];
                        let p = g
                            .and_then(|ix| {
                                ix.volumes
                                    .get(h.volume as usize)
                                    .map(|v| v.path_of(h.entry as usize))
                            })
                            .unwrap_or_default();
                        keyed.push((p.to_lowercase(), RowRef::Name(i as u32)));
                    }
                    for i in 0..n_content {
                        keyed.push((
                            self.content_rows[i].path.to_lowercase(),
                            RowRef::Content(i as u32),
                        ));
                    }
                    keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                    order = keyed.into_iter().map(|(_, r)| r).collect();
                    if !self.sort_asc {
                        order.reverse();
                    }
                }
            }
            SortKey::Size | SortKey::Modified => {
                if total > 20_000 {
                    note = Some(format!(
                        "结果 {} 条超过 2 万，按大小/修改时间排序已忽略，保持按名称排序",
                        total
                    ));
                    name_order(self.sort_asc, &mut order);
                } else {
                    let want_size = self.sort_key == SortKey::Size;
                    let mut keyed: Vec<(i64, RowRef)> = Vec::with_capacity(total);
                    for i in 0..n_name {
                        let h = self.name_hits[i];
                        let p = g
                            .and_then(|ix| {
                                ix.volumes
                                    .get(h.volume as usize)
                                    .map(|v| v.path_of(h.entry as usize))
                            })
                            .unwrap_or_default();
                        keyed.push((meta_sort_key(&p, want_size), RowRef::Name(i as u32)));
                    }
                    for i in 0..n_content {
                        keyed.push((
                            meta_sort_key(&self.content_rows[i].path, want_size),
                            RowRef::Content(i as u32),
                        ));
                    }
                    keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                    order = keyed.into_iter().map(|(_, r)| r).collect();
                    if !self.sort_asc {
                        order.reverse();
                    }
                }
            }
            SortKey::Name => {
                for i in 0..n_name {
                    order.push(RowRef::Name(i as u32));
                }
                for i in 0..n_content {
                    order.push(RowRef::Content(i as u32));
                }
                let name_hits = &self.name_hits;
                let content_rows = &self.content_rows;
                let name_of = |r: RowRef| -> &str {
                    match r {
                        RowRef::Name(i) => {
                            let h = name_hits[i as usize];
                            g.and_then(|ix| {
                                ix.volumes
                                    .get(h.volume as usize)
                                    .map(|v| v.name(h.entry as usize))
                            })
                            .unwrap_or("")
                        }
                        RowRef::Content(i) => &content_rows[i as usize].name_ci,
                    }
                };
                order.sort_by(|&a, &b| cmp_name_ci(name_of(a), name_of(b)));
                if !self.sort_asc {
                    order.reverse();
                }
            }
        }
        drop(guard);
        self.order = order;
        self.sort_note = note;
        self.selected = selected_key.and_then(|k| {
            self.order
                .iter()
                .position(|r| self.row_key(*r) == k)
        });
    }

    fn toggle_sort(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_key = key;
            self.sort_asc = true;
        }
        self.cfg.sort_key = self.sort_key.as_str().to_string();
        self.cfg.sort_asc = self.sort_asc;
        self.resort();
    }

    fn selected_view(&self) -> Option<RowView> {
        let r = self.order.get(self.selected?)?;
        let index_arc = self.live.as_ref().map(|l| l.index_handle());
        let guard = index_arc
            .as_ref()
            .map(|a| a.read().unwrap_or_else(|e| e.into_inner()));
        self.resolve_row(*r, guard.as_deref())
    }
}

impl Drop for AnythingApp {
    fn drop(&mut self) {
        if let Some(scan) = self.scan.take() {
            scan.stop();
        }
        save_config(&self.cfg);
    }
}

fn meta_sort_key(path: &str, want_size: bool) -> i64 {
    let (size, modified) = stat_info(path);
    if want_size {
        size.map(|s| s as i64).unwrap_or(-1)
    } else {
        modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(-1)
    }
}

fn cmp_name_ci(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
            .then_with(|| a.cmp(b))
    } else {
        a.chars()
            .flat_map(|c| c.to_lowercase())
            .cmp(b.chars().flat_map(|c| c.to_lowercase()))
            .then_with(|| a.cmp(b))
    }
}

impl eframe::App for AnythingApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // 记住窗口大小（退出时写入配置）
        let sz = ctx.content_rect().size();
        if sz.x > 200.0 && sz.y > 150.0 {
            self.cfg.window_w = sz.x;
            self.cfg.window_h = sz.y;
        }

        // 启动：等待后台线程建好索引
        if self.live.is_none() && self.startup_error.is_none() {
            match self.live_rx.try_recv() {
                Ok(Ok(live)) => {
                    let (count, vols) = live.with_index(|ix| (ix.alive_entries(), ix.volumes.len()));
                    self.index_count = count;
                    self.volume_count = vols;
                    if vols == 0 {
                        self.status_msg = "未能索引任何 NTFS 卷（需要管理员权限运行）".into();
                    }
                    self.live = Some(live);
                }
                Ok(Err(e)) => self.startup_error = Some(e),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.startup_error = Some("索引线程异常退出".into());
                }
            }
        }

        // 消费 USN 事件：更新索引计数并刷新文件名结果
        let mut got_event = false;
        while self.live_events.try_recv().is_ok() {
            got_event = true;
        }
        if got_event {
            if let Some(live) = &self.live {
                let (count, vols) = live.with_index(|ix| (ix.alive_entries(), ix.volumes.len()));
                self.index_count = count;
                self.volume_count = vols;
            }
            if self.scan.is_none()
                && !self.search_dirty
                && !self.and_active()
                && self.cfg.check_name
                && !self.query.trim().is_empty()
                && self.last_search.elapsed() >= Duration::from_millis(400)
            {
                self.refresh_name_results(false);
            }
        }

        // 防抖后的文件名搜索
        if self.search_dirty && self.last_edit.elapsed() >= Duration::from_millis(50) {
            self.search_dirty = false;
            if self.cfg.check_name {
                self.refresh_name_results(true);
            } else {
                self.resort();
            }
        } else if self.search_dirty {
            ctx.request_repaint_after(Duration::from_millis(20));
        }

        // 拖入文件夹 → 添加路径过滤
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let mut changed = false;
            for p in dropped {
                if p.is_dir() {
                    let disp = p.to_string_lossy().to_string();
                    if self.add_path_filter(&disp) {
                        changed = true;
                    }
                }
            }
            if changed {
                self.on_query_or_options_changed(false);
            }
        }

        // 键盘
        let (enter, esc, up, down, copy) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.modifiers.command && i.key_pressed(egui::Key::C),
            )
        });

        // 内容扫描事件轮询
        self.poll_scan(&ctx);

        let mut action: Option<(MenuAction, String)> = None;

        if esc {
            if self.scan.is_some() {
                self.stop_scan();
            } else if !self.query.is_empty() {
                self.query.clear();
                self.on_query_or_options_changed(true);
            }
        }
        if !self.order.is_empty() {
            if down {
                let n = self.order.len();
                self.selected = Some(match self.selected {
                    Some(i) => (i + 1).min(n - 1),
                    None => 0,
                });
                self.scroll_to_selected = true;
            }
            if up {
                self.selected = Some(match self.selected {
                    Some(i) => i.saturating_sub(1),
                    None => 0,
                });
                self.scroll_to_selected = true;
            }
        }
        if copy && !self.search_has_focus {
            if let Some(v) = self.selected_view() {
                ctx.copy_text(v.path.clone());
                self.status_msg = format!("已复制路径：{}", v.path);
            }
        }
        if enter {
            let scan_pending = self.cfg.check_content
                && !self.query.trim().is_empty()
                && self.scan.is_none()
                && (self.scan_finished.is_none() || self.scan_query != self.query.trim());
            if scan_pending {
                self.start_content_scan();
                self.refocus_search = true;
            } else if let Some(v) = self.selected_view() {
                action = Some((MenuAction::Open, v.path));
            }
        }

        // ---- 顶部搜索区 ----
        let mut toggle_sort: Option<SortKey> = None;
        let mut pick_dirs = false;
        egui::Panel::top("search_panel").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let btn_w = 86.0;
                let edit_w = (ui.available_width() - btn_w - 8.0).max(200.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("输入关键词搜索文件名；勾选“内容”后按 Enter 搜索文件内容")
                        .desired_width(edit_w)
                        .font(egui::TextStyle::Heading),
                );
                if self.focus_requested || self.refocus_search {
                    resp.request_focus();
                    self.focus_requested = false;
                    self.refocus_search = false;
                }
                self.search_has_focus = resp.has_focus();
                if resp.changed() {
                    self.on_query_or_options_changed(true);
                }
                if ui
                    .add_enabled(
                        self.cfg.check_content,
                        egui::Button::new("搜索内容"),
                    )
                    .on_hover_text("按 Enter 同样可以开始内容搜索")
                    .clicked()
                {
                    self.start_content_scan();
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // 两个维度独立勾选，允许都不勾（此时不执行搜索并给出提示）
                let mut changed = false;
                if ui.checkbox(&mut self.cfg.check_name, "文件名").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut self.cfg.check_content, "内容").changed() {
                    changed = true;
                }
                if self.cfg.check_name && self.cfg.check_content {
                    ui.separator();
                    if ui
                        .selectable_value(&mut self.cfg.match_all, false, "任一满足")
                        .on_hover_text("文件名命中或内容命中都算结果（并集）")
                        .clicked()
                    {
                        changed = true;
                    }
                    if ui
                        .selectable_value(&mut self.cfg.match_all, true, "同时满足")
                        .on_hover_text("文件必须既文件名命中又内容命中（交集，只扫描文件名命中的文件）")
                        .clicked()
                    {
                        changed = true;
                    }
                }
                ui.separator();
                if ui.checkbox(&mut self.cfg.case_sensitive, "区分大小写").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut self.cfg.match_path, "匹配路径").changed() {
                    changed = true;
                }
                if ui
                    .checkbox(&mut self.cfg.scan_binary, "扫描二进制")
                    .on_hover_text("对图片/视频/压缩包/可执行文件也做原始字节扫描")
                    .changed()
                {
                    changed = true;
                }
                if changed {
                    self.on_query_or_options_changed(false);
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let mut remove_idx: Option<usize> = None;
                for (i, (disp, _)) in self.path_filters.iter().enumerate() {
                    let label = format!("📁 {}  ✕", disp);
                    if ui
                        .small_button(label)
                        .on_hover_text("点击移除该路径过滤")
                        .clicked()
                    {
                        remove_idx = Some(i);
                    }
                }
                if let Some(i) = remove_idx {
                    self.path_filters.remove(i);
                    self.on_query_or_options_changed(false);
                }
                if ui
                    .small_button("📁 选择目录…")
                    .on_hover_text("选择要限定搜索范围的文件夹（可多选）")
                    .clicked()
                {
                    pick_dirs = true;
                }
                if self.path_filters.is_empty() {
                    ui.weak("拖入文件夹或点击「选择目录…」可限定搜索范围");
                }
            });
            ui.add_space(4.0);
        });

        if pick_dirs {
            let dlg = rfd::FileDialog::new()
                .set_title("选择要限定搜索范围的目录")
                .set_parent(frame);
            if let Some(dirs) = dlg.pick_folders() {
                let mut changed = false;
                for p in dirs {
                    let disp = p.to_string_lossy().to_string();
                    if self.add_path_filter(&disp) {
                        changed = true;
                    }
                }
                if changed {
                    self.on_query_or_options_changed(false);
                }
            }
        }

        // ---- 底部状态栏 ----
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let total = self.order.len();
                ui.label(format!("结果 {} 条", fmt_num(total)));
                if self.cfg.check_name && self.cfg.check_content {
                    ui.separator();
                    if self.scan_mode == ScanMode::And {
                        ui.label("交集：仅显示既命中文件名又命中内容的文件");
                    } else {
                        ui.label(format!(
                            "文件名 {} · 内容 {} · 两者 {}",
                            fmt_num(self.name_hits.len()),
                            fmt_num(self.content_rows.len()),
                            fmt_num(self.both_keys.len())
                        ));
                    }
                }
                ui.separator();
                if self.live.is_some() {
                    ui.label(format!(
                        "索引 {} 条 / {} 卷",
                        fmt_num(self.index_count),
                        self.volume_count
                    ));
                }
                if let Some(scan) = &self.scan {
                    ui.separator();
                    let p = scan.progress();
                    let pct = if p.total_files > 0 {
                        p.files_done as f64 * 100.0 / p.total_files as f64
                    } else {
                        0.0
                    };
                    ui.label(format!(
                        "内容扫描 {}/{} ({:.1}%) 读取 {} 命中 {}",
                        fmt_num(p.files_done as usize),
                        fmt_num(p.total_files as usize),
                        pct,
                        fmt_bytes(p.bytes_scanned),
                        fmt_num(p.hits as usize)
                    ));
                }
                if !self.status_msg.is_empty() {
                    ui.separator();
                    ui.weak(&self.status_msg);
                }
                if let Some(note) = &self.sort_note {
                    ui.separator();
                    ui.colored_label(egui::Color32::from_rgb(230, 170, 60), note);
                }
            });
        });

        // ---- 命中片段预览 ----
        let sel_view = self.selected_view();
        egui::Panel::bottom("preview_panel")
            .resizable(false)
            .show(ui, |ui| {
                ui.add_space(2.0);
                match &sel_view {
                    Some(v) => {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let icon_key = icons::IconKey::for_entry(&v.name, v.is_dir);
                            icons::draw(ui, &mut self.icons, &icon_key);
                            ui.label(kind_text(v.kind));
                            ui.add(egui::Label::new(egui::RichText::new(&v.path).weak()).truncate());
                        });
                        match &v.snippet {
                            Some(s) => {
                                ui.add(egui::Label::new(s).wrap());
                            }
                            None => {
                                ui.weak("（文件名命中，无内容片段；勾选“内容”后按 Enter 可查看内容命中片段）");
                            }
                        }
                    }
                    None => {
                        ui.weak("↑/↓ 选择结果 · Enter 打开（勾选“内容”时先触发内容搜索）· Esc 停止扫描/清空 · 双击打开 · 右键更多 · 拖入文件夹限定范围");
                    }
                }
                ui.add_space(2.0);
            });

        // ---- 结果区 ----
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(err) = &self.startup_error {
                ui.centered_and_justified(|ui| {
                    ui.label(format!("启动失败：{err}"));
                });
                return;
            }
            if self.live.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在建立索引（读取 NTFS MFT，约 3 秒）……");
                    });
                });
                return;
            }
            if self.order.is_empty() {
                ui.centered_and_justified(|ui| {
                    let hint = if !self.cfg.check_name && !self.cfg.check_content {
                        "请至少勾选「文件名」或「内容」"
                    } else if self.query.trim().is_empty() {
                        "输入关键词开始搜索"
                    } else if self.scan.is_some() {
                        "正在扫描文件内容……"
                    } else if self.cfg.check_content
                        && (!self.cfg.check_name || self.and_active())
                        && self.scan_finished.is_none()
                    {
                        "按 Enter 开始内容搜索"
                    } else {
                        "没有匹配的结果"
                    };
                    ui.weak(hint);
                });
                return;
            }
            if let Some(key) = self.draw_results(ui, &mut action) {
                toggle_sort = Some(key);
            }
        });

        if let Some(key) = toggle_sort {
            self.toggle_sort(key);
        }
        if let Some((act, path)) = action {
            match act {
                MenuAction::Open => shell_open(&path),
                MenuAction::OpenFolder => open_containing_folder(&path),
                MenuAction::CopyPath => {
                    ctx.copy_text(path.clone());
                    self.status_msg = format!("已复制路径：{}", path);
                }
            }
        }
    }
}

impl AnythingApp {
    /// 绘制虚拟结果表；返回被点击的排序列表头。
    fn draw_results(
        &mut self,
        ui: &mut egui::Ui,
        action: &mut Option<(MenuAction, String)>,
    ) -> Option<SortKey> {
        let hl_terms = parse_query(self.query.trim());
        let case_sensitive = self.cfg.case_sensitive;
        let total = self.order.len();
        let order = std::mem::take(&mut self.order);
        let mut meta_cache = std::mem::take(&mut self.meta_cache);
        let mut icons = std::mem::take(&mut self.icons);
        let index_arc = self.live.as_ref().map(|l| l.index_handle());
        let guard = index_arc
            .as_ref()
            .map(|a| a.read().unwrap_or_else(|e| e.into_inner()));
        let g: Option<&Index> = guard.as_deref();

        let mut sort_click: Option<SortKey> = None;
        let mut clicked: Option<usize> = None;
        let mut double_clicked: Option<usize> = None;
        let mut menu_action: Option<(usize, MenuAction)> = None;
        let selected = self.selected;
        let scroll_to = if self.scroll_to_selected {
            self.scroll_to_selected = false;
            self.selected
        } else {
            None
        };

        let sort_key = self.sort_key;
        let sort_asc = self.sort_asc;
        let name_hits = &self.name_hits;
        let content_rows = &self.content_rows;
        let both_keys = &self.both_keys;
        let snippets = &self.snippets;

        let resolve = |r: RowRef| -> Option<RowView> {
            match r {
                RowRef::Name(i) => {
                    let h = *name_hits.get(i as usize)?;
                    let g = g?;
                    let vol = g.volumes.get(h.volume as usize)?;
                    let entry = h.entry as usize;
                    let key = (h.volume, h.entry);
                    let kind = if both_keys.contains(&key) {
                        HitKind::Both
                    } else {
                        HitKind::Filename
                    };
                    Some(RowView {
                        key,
                        name: vol.name(entry).to_string(),
                        path: vol.path_of(entry),
                        is_dir: vol.is_dir(entry),
                        kind,
                        snippet: snippets.get(&key).cloned(),
                    })
                }
                RowRef::Content(i) => {
                    let c = content_rows.get(i as usize)?;
                    Some(RowView {
                        key: (c.volume, c.entry),
                        name: c.name.clone(),
                        path: c.path.clone(),
                        is_dir: false,
                        kind: c.kind,
                        snippet: Some(c.snippet.clone()),
                    })
                }
            }
        };

        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(280.0).at_least(120.0).clip(true))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::initial(90.0).at_least(64.0))
            .column(Column::initial(140.0).at_least(110.0))
            .column(Column::initial(80.0).at_least(60.0));
        if let Some(sel) = scroll_to {
            table = table.scroll_to_row(sel, Some(egui::Align::Center));
        }
        table
            .header(24.0, |mut header| {
                header.col(|ui| {
                    if sort_header(ui, "名称", sort_key == SortKey::Name, sort_asc).clicked() {
                        sort_click = Some(SortKey::Name);
                    }
                });
                header.col(|ui| {
                    if sort_header(ui, "路径", sort_key == SortKey::Path, sort_asc).clicked() {
                        sort_click = Some(SortKey::Path);
                    }
                });
                header.col(|ui| {
                    if sort_header(ui, "大小", sort_key == SortKey::Size, sort_asc).clicked() {
                        sort_click = Some(SortKey::Size);
                    }
                });
                header.col(|ui| {
                    if sort_header(ui, "修改时间", sort_key == SortKey::Modified, sort_asc).clicked()
                    {
                        sort_click = Some(SortKey::Modified);
                    }
                });
                header.col(|ui| {
                    if sort_header(ui, "命中类型", sort_key == SortKey::Kind, sort_asc).clicked() {
                        sort_click = Some(SortKey::Kind);
                    }
                });
            })
            .body(|body| {
                body.rows(20.0, total, |mut row| {
                    let i = row.index();
                    row.set_selected(selected == Some(i));
                    let Some(view) = resolve(order[i]) else {
                        return;
                    };
                    row.col(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let icon_key = icons::IconKey::for_entry(&view.name, view.is_dir);
                        icons::draw(ui, &mut icons, &icon_key);
                        let job = highlight_job(
                            &view.name,
                            &hl_terms,
                            case_sensitive,
                            ui.style(),
                            ui.visuals(),
                        );
                        ui.add(egui::Label::new(job).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&view.path).weak())
                                .truncate()
                                .selectable(false),
                        )
                        .on_hover_text(&view.path);
                    });
                    row.col(|ui| {
                        let (size, _) = ensure_meta(&mut meta_cache, &view.key, &view.path);
                        let text = size.map(fmt_bytes).unwrap_or_else(|| "-".to_string());
                        ui.add(egui::Label::new(text).selectable(false));
                    });
                    row.col(|ui| {
                        let (_, modified) = ensure_meta(&mut meta_cache, &view.key, &view.path);
                        ui.add(egui::Label::new(fmt_time(modified)).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(kind_text(view.kind)).selectable(false));
                    });
                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        clicked = Some(i);
                    }
                    if resp.double_clicked() {
                        double_clicked = Some(i);
                    }
                    resp.context_menu(|ui| {
                        if ui.button("打开").clicked() {
                            menu_action = Some((i, MenuAction::Open));
                            ui.close();
                        }
                        if ui.button("打开所在文件夹").clicked() {
                            menu_action = Some((i, MenuAction::OpenFolder));
                            ui.close();
                        }
                        if ui.button("复制路径").clicked() {
                            menu_action = Some((i, MenuAction::CopyPath));
                            ui.close();
                        }
                    });
                });
            });

        self.order = order;
        self.meta_cache = meta_cache;
        self.icons = icons;

        if let Some(i) = clicked {
            self.selected = Some(i);
        }
        if let Some(i) = double_clicked {
            self.selected = Some(i);
            if let Some(v) = resolve(self.order[i]) {
                *action = Some((MenuAction::Open, v.path));
            }
        }
        if let Some((i, act)) = menu_action {
            self.selected = Some(i);
            if let Some(v) = resolve(self.order[i]) {
                *action = Some((act, v.path));
            }
        }
        drop(guard);
        sort_click
    }
}

// ---------- 组件辅助 ----------

fn sort_header(ui: &mut egui::Ui, label: &str, active: bool, asc: bool) -> egui::Response {
    let text = if active {
        format!("{} {}", label, if asc { "▲" } else { "▼" })
    } else {
        label.to_string()
    };
    ui.add(egui::Button::new(egui::RichText::new(text).strong()).frame(false))
}

fn kind_text(kind: HitKind) -> egui::RichText {
    match kind {
        HitKind::Filename => egui::RichText::new("文件名"),
        HitKind::Content => egui::RichText::new("内容").color(egui::Color32::from_rgb(110, 170, 255)),
        HitKind::Both => egui::RichText::new("两者").color(egui::Color32::from_rgb(120, 210, 140)),
    }
}

fn ensure_meta(
    cache: &mut HashMap<(u32, u32), (Option<u64>, Option<SystemTime>)>,
    key: &(u32, u32),
    path: &str,
) -> (Option<u64>, Option<SystemTime>) {
    *cache
        .entry(*key)
        .or_insert_with(|| stat_info(path))
}

fn stat_info(path: &str) -> (Option<u64>, Option<SystemTime>) {
    match std::fs::metadata(path) {
        Ok(m) => (Some(m.len()), m.modified().ok()),
        Err(_) => (None, None),
    }
}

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

fn fmt_time(t: Option<SystemTime>) -> String {
    match t {
        Some(st) => {
            let dt: chrono::DateTime<chrono::Local> = st.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => "-".to_string(),
    }
}

/// 生成带关键词高亮的名称布局（通配符词不高亮）。
fn highlight_job(
    text: &str,
    terms: &[Term],
    case_sensitive: bool,
    style: &egui::Style,
    visuals: &egui::Visuals,
) -> egui::text::LayoutJob {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        if t.has_wildcard || t.text.is_empty() {
            continue;
        }
        if case_sensitive {
            let needle = t.text.as_str();
            let mut start = 0usize;
            while let Some(pos) = text[start..].find(needle) {
                let a = start + pos;
                ranges.push((a, a + needle.len()));
                start = a + needle.len();
                if start >= text.len() {
                    break;
                }
            }
        } else {
            let hay = text.to_lowercase();
            if hay.len() != text.len() {
                continue; // 大小写折叠改变长度时放弃该词高亮，避免错位
            }
            let needle = t.text.to_lowercase();
            if needle.is_empty() {
                continue;
            }
            let mut start = 0usize;
            while let Some(pos) = hay[start..].find(&needle) {
                let a = start + pos;
                ranges.push((a, a + needle.len()));
                start = a + needle.len();
                if start >= hay.len() {
                    break;
                }
            }
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in ranges {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }

    let font_id = egui::TextStyle::Body.resolve(style);
    let text_color = visuals.text_color();
    let hl_bg = egui::Color32::from_rgb(255, 226, 102);
    let hl_fg = egui::Color32::from_rgb(20, 20, 20);
    let plain = egui::TextFormat {
        font_id: font_id.clone(),
        color: text_color,
        ..Default::default()
    };
    let hl = egui::TextFormat {
        font_id,
        color: hl_fg,
        background: hl_bg,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    let mut cur = 0usize;
    for (a, b) in merged {
        if a > cur {
            job.append(&text[cur..a], 0.0, plain.clone());
        }
        job.append(&text[a..b], 0.0, hl.clone());
        cur = b;
    }
    if cur < text.len() {
        job.append(&text[cur..], 0.0, plain);
    }
    job
}

// ---------- 字体与系统集成 ----------

fn install_cjk_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn shell_open(path: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let p: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            p.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn open_containing_folder(path: &str) {
    let _ = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path))
        .spawn();
}

fn main() -> eframe::Result {
    let cfg = load_config();
    // 运行时窗口图标（标题栏/任务栏），与 exe 内嵌图标同源（assets/make_icon.py 生成）
    let icon = egui::IconData {
        rgba: include_bytes!("../../../assets/anything_64.rgba").to_vec(),
        width: 64,
        height: 64,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([cfg.window_w, cfg.window_h])
            .with_min_inner_size([640.0, 420.0])
            .with_title("Anything")
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };
    eframe::run_native(
        "Anything",
        options,
        Box::new(move |cc| Ok(Box::new(AnythingApp::new(cc, cfg)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn highlighted(job: &egui::text::LayoutJob) -> Vec<std::ops::Range<usize>> {
        job.sections
            .iter()
            .filter(|s| s.format.background != egui::Color32::TRANSPARENT)
            .map(|s| s.byte_range.start.0..s.byte_range.end.0)
            .collect()
    }

    #[test]
    fn highlight_plain_terms() {
        let style = egui::Style::default();
        let visuals = egui::Visuals::dark();
        let terms = parse_query("readme");
        let job = highlight_job("ReadMe.txt", &terms, false, &style, &visuals);
        assert_eq!(highlighted(&job), vec![0..6]);
        // 区分大小写时不命中
        let job = highlight_job("ReadMe.txt", &terms, true, &style, &visuals);
        assert!(highlighted(&job).is_empty());
        // 通配符不高亮
        let terms = parse_query("*.txt");
        let job = highlight_job("ReadMe.txt", &terms, false, &style, &visuals);
        assert!(highlighted(&job).is_empty());
        // 多关键词（含中文）
        let terms = parse_query("报告 2024");
        let job = highlight_job("年度报告2024.docx", &terms, false, &style, &visuals);
        // 相邻命中合并为一个高亮区间
        let ranges = highlighted(&job);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&"年度报告2024.docx"[ranges[0].clone()], "报告2024");
    }

    #[test]
    fn name_sort_compare() {
        assert_eq!(cmp_name_ci("apple", "Banana"), std::cmp::Ordering::Less);
        // 不区分大小写相等时按原串决胜（大写字母在前）
        assert_eq!(cmp_name_ci("Readme", "readme"), std::cmp::Ordering::Less);
        assert_eq!(cmp_name_ci("年度", "报告"), std::cmp::Ordering::Less);
    }
}


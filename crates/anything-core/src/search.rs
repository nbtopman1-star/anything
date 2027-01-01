//! 文件名搜索：并行匹配、路径过滤、排序与截断。

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::index::{Index, VolumeIndex, ROOT_PARENT};
use crate::query::{all_terms_match, parse_query};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Filename,
    Content,
    Both,
}

impl HitKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            HitKind::Filename => "filename",
            HitKind::Content => "content",
            HitKind::Both => "both",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SearchHit {
    pub volume: u32,
    pub entry: u32,
    pub kind: HitKind,
}

/// 解析后的路径过滤目录：盘符 + 小写化的各级目录名。
#[derive(Clone, Debug)]
pub struct ScopeDir {
    pub drive: char,
    pub segments: Vec<String>,
}

/// 把 `D:\docs\`、`D:/docs`、`D:` 之类的输入解析为过滤目录；无效返回 None。
/// 路径存在时先解析为长路径（消除 8.3 短名、相对路径等别名），保证与索引中的名字一致。
pub fn parse_scope(p: &str) -> Option<ScopeDir> {
    let resolved;
    let trimmed_len = p.trim_end_matches(|c| c == '\\' || c == '/').len();
    let p = if trimmed_len > 2 {
        match std::fs::canonicalize(p) {
            Ok(c) => {
                let s = c.to_string_lossy().into_owned();
                resolved = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
                resolved.as_str()
            }
            Err(_) => p,
        }
    } else {
        p
    };
    let s = p.replace('/', "\\");
    let s = s.trim_end_matches('\\');
    let mut chars = s.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
        return None;
    }
    let rest: String = chars.collect();
    let segments = rest
        .split('\\')
        .filter(|x| !x.is_empty())
        .map(|x| x.to_lowercase())
        .collect();
    Some(ScopeDir {
        drive: drive.to_ascii_uppercase(),
        segments,
    })
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    /// 匹配完整路径而不是仅文件名
    pub match_path: bool,
    /// 限定目录（空表示全部）
    pub scope: Vec<ScopeDir>,
    /// 最多保留多少条结果，0 表示不限
    pub limit: usize,
}

pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    pub total_matches: usize,
    pub scanned_entries: usize,
    pub elapsed: Duration,
}

#[inline]
fn name_eq_ci(name: &str, seg_lower: &str) -> bool {
    if name.is_ascii() && seg_lower.is_ascii() {
        name.eq_ignore_ascii_case(seg_lower)
    } else {
        name.chars()
            .flat_map(|c| c.to_lowercase())
            .eq(seg_lower.chars())
    }
}

/// 判断条目是否位于任一过滤目录之下（不构造完整路径，零分配）。
pub(crate) fn entry_in_scope(vol: &VolumeIndex, entry: usize, scopes: &[ScopeDir]) -> bool {
    for sc in scopes {
        if sc.drive != vol.drive {
            continue;
        }
        if sc.segments.is_empty() {
            return true; // 整个卷
        }
        let nseg = sc.segments.len();
        let mut a = vol.parents[entry];
        let mut depth = 0usize;
        while a != ROOT_PARENT && depth < 1024 {
            let ai = a as usize;
            if name_eq_ci(vol.name(ai), &sc.segments[nseg - 1]) {
                // 从该祖先向上核对剩余目录段
                let mut ok = true;
                let mut cur = ai;
                let mut k = nseg - 1;
                while k > 0 {
                    let p = vol.parents[cur];
                    if p == ROOT_PARENT {
                        ok = false;
                        break;
                    }
                    cur = p as usize;
                    k -= 1;
                    if !name_eq_ci(vol.name(cur), &sc.segments[k]) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return true;
                }
            }
            a = vol.parents[ai];
            depth += 1;
        }
    }
    false
}

/// 文件名搜索。返回按名称升序（不区分大小写）排序并截断到 `limit` 的结果。
pub fn search_filename(index: &Index, query: &str, opts: &SearchOptions) -> SearchOutcome {
    let t0 = Instant::now();
    let terms = parse_query(query);

    // 切分为跨卷的任务块，交给 rayon 并行匹配
    const CHUNK: usize = 32 * 1024;
    let mut tasks: Vec<(usize, usize, usize)> = Vec::new();
    for (vi, vol) in index.volumes.iter().enumerate() {
        let n = vol.len();
        let mut start = 0usize;
        while start < n {
            let end = (start + CHUNK).min(n);
            tasks.push((vi, start, end));
            start = end;
        }
    }

    let per_task: Vec<Vec<SearchHit>> = tasks
        .par_iter()
        .map(|&(vi, start, end)| {
            let vol = &index.volumes[vi];
            let mut local: Vec<SearchHit> = Vec::new();
            for i in start..end {
                if vol.is_deleted(i) {
                    continue;
                }
                if opts.match_path {
                    let path = vol.path_of(i);
                    if !opts.scope.is_empty() && !entry_in_scope(vol, i, &opts.scope) {
                        continue;
                    }
                    if all_terms_match(&terms, &path, opts.case_sensitive) {
                        local.push(SearchHit {
                            volume: vi as u32,
                            entry: i as u32,
                            kind: HitKind::Filename,
                        });
                    }
                } else {
                    let name = vol.name(i);
                    if !all_terms_match(&terms, name, opts.case_sensitive) {
                        continue;
                    }
                    if !opts.scope.is_empty() && !entry_in_scope(vol, i, &opts.scope) {
                        continue;
                    }
                    local.push(SearchHit {
                        volume: vi as u32,
                        entry: i as u32,
                        kind: HitKind::Filename,
                    });
                }
            }
            local
        })
        .collect();

    let scanned_entries = tasks.iter().map(|&(_, s, e)| e - s).sum();
    let total_matches: usize = per_task.iter().map(|v| v.len()).sum();
    let mut hits: Vec<SearchHit> = Vec::with_capacity(total_matches);
    for mut v in per_task {
        hits.append(&mut v);
    }

    // 默认按名称升序（不区分大小写）
    if opts.limit > 0 && hits.len() > opts.limit {
        hits.select_nth_unstable_by(opts.limit, |a, b| cmp_hits(index, a, b));
        hits.truncate(opts.limit);
    }
    hits.sort_unstable_by(|a, b| cmp_hits(index, a, b));

    SearchOutcome {
        hits,
        total_matches,
        scanned_entries,
        elapsed: t0.elapsed(),
    }
}

fn cmp_hits(index: &Index, a: &SearchHit, b: &SearchHit) -> Ordering {
    let va = &index.volumes[a.volume as usize];
    let vb = &index.volumes[b.volume as usize];
    let na = va.name(a.entry as usize);
    let nb = vb.name(b.entry as usize);
    cmp_name_ci(na, nb)
        .then_with(|| a.volume.cmp(&b.volume))
        .then_with(|| a.entry.cmp(&b.entry))
}

fn cmp_name_ci(a: &str, b: &str) -> Ordering {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_parsing() {
        let s = parse_scope("D:\\docs\\").unwrap();
        assert_eq!(s.drive, 'D');
        assert_eq!(s.segments, vec!["docs"]);
        let s = parse_scope("d:/Docs/Sub").unwrap();
        assert_eq!(s.drive, 'D');
        assert_eq!(s.segments, vec!["docs", "sub"]);
        let s = parse_scope("D:\\").unwrap();
        assert!(s.segments.is_empty());
        let s = parse_scope("D:").unwrap();
        assert!(s.segments.is_empty());
        assert!(parse_scope("relative\\path").is_none());
        assert!(parse_scope("").is_none());
    }

    #[test]
    fn scope_chain_matching() {
        // 手工构造卷索引：D:\docs\sub\a.txt，D:\docs2\b.txt，D:\c.txt
        let mut vol = VolumeIndex {
            drive: 'D',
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
        };
        let mut add = |name: &str, parent: u32| -> usize {
            let off = vol.names.len() as u32;
            vol.names.extend_from_slice(name.as_bytes());
            vol.name_offs.push(off);
            vol.name_lens.push(name.len() as u16);
            vol.parents.push(parent);
            vol.frns.push(0);
            vol.flags.push(0);
            vol.frns.len() - 1
        };
        let docs = add("docs", ROOT_PARENT) as u32;
        let docs2 = add("docs2", ROOT_PARENT) as u32;
        let sub = add("sub", docs) as u32;
        let a = add("a.txt", sub);
        let b = add("b.txt", docs2);
        let c = add("c.txt", ROOT_PARENT);
        let scope = vec![parse_scope("D:\\docs").unwrap()];
        assert!(entry_in_scope(&vol, a, &scope));
        assert!(!entry_in_scope(&vol, docs as usize, &scope)); // 目录本身不算"之内"
        assert!(!entry_in_scope(&vol, b, &scope));
        assert!(!entry_in_scope(&vol, c, &scope));
        let root = vec![parse_scope("D:\\").unwrap()];
        assert!(entry_in_scope(&vol, c, &root));
        let other_drive = vec![parse_scope("E:\\docs").unwrap()];
        assert!(!entry_in_scope(&vol, a, &other_drive));
    }
}

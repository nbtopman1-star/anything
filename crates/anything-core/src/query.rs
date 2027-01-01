//! 查询解析与匹配：空格分隔多关键词 AND；支持 `*` `?` 通配符；默认不区分大小写。
//!
//! 通配符匹配整个名称，普通关键词为子串匹配。

#[derive(Clone, Debug, PartialEq, Eq)]
enum PatToken {
    Lit(char),
    AnySeq,
    AnyChar,
}

#[derive(Clone, Debug)]
enum FastWildcard {
    None,
    /// 形如 `*.ext`：前缀 `*` + 纯 ASCII 字面量后缀（folded, raw）
    Suffix(Vec<u8>, Vec<u8>),
    /// 形如 `prefix*`：纯 ASCII 字面量前缀 + 尾部 `*`（folded, raw）
    Prefix(Vec<u8>, Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Term {
    pub text: String,
    pub has_wildcard: bool,
    /// 通配符词元（不区分大小写时已折叠为小写字符）。
    pattern: Vec<PatToken>,
    /// 通配符词元（保留原始大小写，用于区分大小写匹配）。
    pattern_raw: Vec<PatToken>,
    /// 折叠后的模式是否全部由 ASCII 字符组成。
    pattern_ascii: bool,
    /// 原始（未折叠）模式是否全部由 ASCII 字符组成。
    pattern_raw_ascii: bool,
    /// 模式中是否含有 `?`。
    pattern_has_anychar: bool,
    /// `*.ext` / `prefix*` 形式的快速匹配。
    fast: FastWildcard,
    /// 普通词且为纯 ASCII 时，预先小写化的字节，用于快速子串搜索。
    plain_ascii_lower: Option<Vec<u8>>,
    /// 普通词且含非 ASCII 字符时，预先折叠（Unicode 小写）后的字符串。
    plain_folded: Option<String>,
}

fn lits_to_bytes(pat: &[PatToken]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(pat.len());
    for t in pat {
        match t {
            PatToken::Lit(c) if c.is_ascii() => out.push(*c as u8),
            _ => return None,
        }
    }
    Some(out)
}

impl Term {
    fn parse(word: &str) -> Term {
        let has_wildcard = word.contains('*') || word.contains('?');
        let mut pattern = Vec::new();
        let mut pattern_raw = Vec::new();
        if has_wildcard {
            for ch in word.chars() {
                match ch {
                    '*' => {
                        if pattern.last() != Some(&PatToken::AnySeq) {
                            pattern.push(PatToken::AnySeq);
                        }
                        if pattern_raw.last() != Some(&PatToken::AnySeq) {
                            pattern_raw.push(PatToken::AnySeq);
                        }
                    }
                    '?' => {
                        pattern.push(PatToken::AnyChar);
                        pattern_raw.push(PatToken::AnyChar);
                    }
                    c => {
                        for lc in c.to_lowercase() {
                            pattern.push(PatToken::Lit(lc));
                        }
                        pattern_raw.push(PatToken::Lit(c));
                    }
                }
            }
        }
        let pattern_ascii = pattern.iter().all(|t| match t {
            PatToken::Lit(c) => c.is_ascii(),
            _ => true,
        });
        let pattern_raw_ascii = pattern_raw.iter().all(|t| match t {
            PatToken::Lit(c) => c.is_ascii(),
            _ => true,
        });
        let pattern_has_anychar = pattern.iter().any(|t| matches!(t, PatToken::AnyChar));

        // 识别 `*.ext` 与 `prefix*` 两种常见形式
        let fast = if has_wildcard && pattern_ascii && !pattern_has_anychar {
            if pattern.len() >= 1 && pattern[0] == PatToken::AnySeq {
                if let Some(folded) = lits_to_bytes(&pattern[1..]) {
                    if let Some(raw) = lits_to_bytes(&pattern_raw[1..]) {
                        FastWildcard::Suffix(folded, raw)
                    } else {
                        FastWildcard::None
                    }
                } else {
                    FastWildcard::None
                }
            } else if pattern.len() >= 1 && pattern[pattern.len() - 1] == PatToken::AnySeq {
                if let Some(folded) = lits_to_bytes(&pattern[..pattern.len() - 1]) {
                    if let Some(raw) = lits_to_bytes(&pattern_raw[..pattern_raw.len() - 1]) {
                        FastWildcard::Prefix(folded, raw)
                    } else {
                        FastWildcard::None
                    }
                } else {
                    FastWildcard::None
                }
            } else {
                FastWildcard::None
            }
        } else {
            FastWildcard::None
        };

        let plain_ascii_lower = if !has_wildcard && word.is_ascii() {
            Some(word.bytes().map(|b| b.to_ascii_lowercase()).collect())
        } else {
            None
        };
        let plain_folded = if !has_wildcard && !word.is_ascii() {
            Some(word.chars().flat_map(|c| c.to_lowercase()).collect())
        } else {
            None
        };
        Term {
            text: word.to_string(),
            has_wildcard,
            pattern,
            pattern_raw,
            pattern_ascii,
            pattern_raw_ascii,
            pattern_has_anychar,
            fast,
            plain_ascii_lower,
            plain_folded,
        }
    }

    fn parse_literal(word: &str) -> Term {
        let plain_ascii_lower = if word.is_ascii() {
            Some(word.bytes().map(|b| b.to_ascii_lowercase()).collect())
        } else {
            None
        };
        let plain_folded = if !word.is_ascii() {
            Some(word.chars().flat_map(|c| c.to_lowercase()).collect())
        } else {
            None
        };
        Term {
            text: word.to_string(),
            has_wildcard: false,
            pattern: Vec::new(),
            pattern_raw: Vec::new(),
            pattern_ascii: true,
            pattern_raw_ascii: true,
            pattern_has_anychar: false,
            fast: FastWildcard::None,
            plain_ascii_lower,
            plain_folded,
        }
    }
}

/// 把查询串解析为关键词列表（按空白分割，支持 `*` `?` 通配符）。
pub fn parse_query(query: &str) -> Vec<Term> {
    query
        .split_whitespace()
        .filter(|w| !w.is_empty())
        .map(Term::parse)
        .collect()
}

/// 把查询串解析为字面量关键词列表（`*` `?` 也按普通字符处理，用于内容搜索）。
pub fn parse_literal_query(query: &str) -> Vec<Term> {
    query
        .split_whitespace()
        .filter(|w| !w.is_empty())
        .map(Term::parse_literal)
        .collect()
}

/// 文本是否满足全部关键词（AND）。
pub fn all_terms_match(terms: &[Term], text: &str, case_sensitive: bool) -> bool {
    terms.iter().all(|t| term_matches(t, text, case_sensitive))
}

/// 单个关键词是否命中文本。
pub fn term_matches(term: &Term, text: &str, case_sensitive: bool) -> bool {
    if term.has_wildcard {
        wildcard_match(term, text, case_sensitive)
    } else if case_sensitive {
        memchr::memmem::find(text.as_bytes(), term.text.as_bytes()).is_some()
    } else if let Some(needle) = &term.plain_ascii_lower {
        find_ascii_ci(text.as_bytes(), needle)
    } else if let Some(needle) = &term.plain_folded {
        // 非 ASCII 关键词（已预先折叠为小写）
        if text.is_ascii() {
            // 纯 ASCII 文本折叠后仍是 ASCII：只有关键词折叠后也全为 ASCII 才可能命中
            needle.is_ascii() && find_ascii_ci(text.as_bytes(), needle.as_bytes())
        } else {
            let hay: String = text.chars().flat_map(|c| c.to_lowercase()).collect();
            hay.contains(needle.as_str())
        }
    } else {
        false
    }
}

/// ASCII 大小写不敏感子串搜索，返回命中起始字节偏移。
/// 对 UTF-8 文本同样安全：非 ASCII 字节均 ≥ 0x80，不会与 ASCII 关键词字节混淆。
pub(crate) fn find_ascii_ci_pos(hay: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let n = needle_lower.len();
    if n == 0 {
        return Some(0);
    }
    if n > hay.len() {
        return None;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let mut pos = 0usize;
    while pos + n <= hay.len() {
        let idx = if first == first_upper {
            memchr::memchr(first, &hay[pos..])
        } else {
            memchr::memchr2(first, first_upper, &hay[pos..])
        };
        let Some(rel) = idx else {
            return None;
        };
        let start = pos + rel;
        if start + n > hay.len() {
            return None;
        }
        if hay[start..start + n].eq_ignore_ascii_case(needle_lower) {
            return Some(start);
        }
        pos = start + 1;
    }
    None
}

fn find_ascii_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    find_ascii_ci_pos(hay, needle_lower).is_some()
}

/// 非 ASCII 关键词（已折叠为小写）在文本中的位置：返回原文中的起始字节偏移。
fn find_folded_pos(text: &str, folded_needle: &str) -> Option<usize> {
    if folded_needle.is_empty() {
        return Some(0);
    }
    let mut folded = String::with_capacity(text.len());
    let mut map: Vec<usize> = Vec::with_capacity(text.len());
    for (byte_idx, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            folded.push(lc);
            map.push(byte_idx);
        }
    }
    let pos = folded.find(folded_needle)?;
    let char_idx = folded[..pos].chars().count();
    map.get(char_idx).copied()
}

/// 返回任一关键词在文本中最早命中的字节偏移（用于提取命中片段）。
pub fn find_first_match(terms: &[Term], text: &str, case_sensitive: bool) -> Option<usize> {
    let mut best: Option<usize> = None;
    for t in terms {
        if t.has_wildcard {
            continue;
        }
        let pos = if case_sensitive {
            memchr::memmem::find(text.as_bytes(), t.text.as_bytes())
        } else if let Some(needle) = &t.plain_ascii_lower {
            find_ascii_ci_pos(text.as_bytes(), needle)
        } else if let Some(folded) = &t.plain_folded {
            if text.is_ascii() {
                if folded.is_ascii() {
                    find_ascii_ci_pos(text.as_bytes(), folded.as_bytes())
                } else {
                    None
                }
            } else {
                find_folded_pos(text, folded)
            }
        } else {
            None
        };
        if let Some(p) = pos {
            best = Some(match best {
                Some(b) => b.min(p),
                None => p,
            });
        }
    }
    best
}

fn wildcard_match(term: &Term, text: &str, case_sensitive: bool) -> bool {
    // 常见形式快速路径：`*.ext` 后缀匹配 / `prefix*` 前缀匹配，零分配。
    match &term.fast {
        FastWildcard::Suffix(folded, raw) => {
            let lit = if case_sensitive { raw } else { folded };
            return bytes_has_suffix(text.as_bytes(), lit, !case_sensitive);
        }
        FastWildcard::Prefix(folded, raw) => {
            let lit = if case_sensitive { raw } else { folded };
            return bytes_has_prefix(text.as_bytes(), lit, !case_sensitive);
        }
        FastWildcard::None => {}
    }
    // 快速路径：ASCII 模式直接在字节上匹配，零分配。
    // - 不含 `?` 时，对任意 UTF-8 文本按字节匹配都正确：ASCII 字面字节（<0x80）
    //   不会出现在多字节字符的内部字节（≥0x80）中，`*` 吞掉整段字节即可。
    // - 含 `?` 时需要 `?` 恰好对应一个字符，因此只对纯 ASCII 文本走字节路径。
    if case_sensitive {
        if !term.pattern_raw_ascii && text.is_ascii() {
            return false;
        }
        if term.pattern_ascii && text.is_ascii() {
            return wildcard_match_bytes(text.as_bytes(), &term.pattern_raw, false);
        }
    } else if !term.pattern_ascii && text.is_ascii() {
        return false;
    } else if term.pattern_ascii && (!term.pattern_has_anychar || text.is_ascii()) {
        return wildcard_match_bytes(text.as_bytes(), &term.pattern, true);
    }
    wildcard_match_generic(term, text, case_sensitive)
}

#[inline]
fn byte_eq(a: u8, b: u8, ci: bool) -> bool {
    if ci {
        a.to_ascii_lowercase() == b
    } else {
        a == b
    }
}

/// `hay` 是否以 `lit`（已小写的 ASCII 字节）结尾；`ci` 为真时忽略 ASCII 大小写。
fn bytes_has_suffix(hay: &[u8], lit: &[u8], ci: bool) -> bool {
    let n = lit.len();
    if n > hay.len() {
        return false;
    }
    let start = hay.len() - n;
    for k in 0..n {
        if !byte_eq(hay[start + k], lit[k], ci) {
            return false;
        }
    }
    true
}

fn bytes_has_prefix(hay: &[u8], lit: &[u8], ci: bool) -> bool {
    let n = lit.len();
    if n > hay.len() {
        return false;
    }
    for k in 0..n {
        if !byte_eq(hay[k], lit[k], ci) {
            return false;
        }
    }
    true
}

/// 字节级通配符匹配（贪心 + 星号回溯）。`ci` 为真时做 ASCII 大小写不敏感比较。
fn wildcard_match_bytes(hay: &[u8], pat: &[PatToken], ci: bool) -> bool {
    let mut s = 0usize;
    let mut p = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_s = 0usize;
    while s < hay.len() {
        if p < pat.len() {
            match pat[p] {
                PatToken::AnySeq => {
                    star_p = Some(p);
                    star_s = s;
                    p += 1;
                    continue;
                }
                PatToken::AnyChar => {
                    s += 1;
                    p += 1;
                    continue;
                }
                PatToken::Lit(c) => {
                    let cb = c as u32;
                    if cb < 128 {
                        let b = hay[s];
                        let eq = if ci {
                            b.to_ascii_lowercase() == cb as u8
                        } else {
                            b == cb as u8
                        };
                        if eq {
                            s += 1;
                            p += 1;
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(sp) = star_p {
            p = sp + 1;
            star_s += 1;
            s = star_s;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == PatToken::AnySeq {
        p += 1;
    }
    p == pat.len()
}

/// 通用字符级通配符匹配（处理非 ASCII 模式 / 区分大小写）。
fn wildcard_match_generic(term: &Term, text: &str, case_sensitive: bool) -> bool {
    let pat: &[PatToken] = if case_sensitive {
        &term.pattern_raw
    } else {
        &term.pattern
    };
    let hay: Vec<char> = if case_sensitive {
        text.chars().collect()
    } else {
        text.chars().flat_map(|c| c.to_lowercase()).collect()
    };

    let mut s = 0usize;
    let mut p = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_s = 0usize;
    while s < hay.len() {
        if p < pat.len() {
            match pat[p] {
                PatToken::AnySeq => {
                    star_p = Some(p);
                    star_s = s;
                    p += 1;
                    continue;
                }
                PatToken::AnyChar => {
                    s += 1;
                    p += 1;
                    continue;
                }
                PatToken::Lit(c) if c == hay[s] => {
                    s += 1;
                    p += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_p {
            p = sp + 1;
            star_s += 1;
            s = star_s;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == PatToken::AnySeq {
        p += 1;
    }
    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(query: &str, text: &str, case_sensitive: bool) -> bool {
        all_terms_match(&parse_query(query), text, case_sensitive)
    }

    #[test]
    fn plain_substring() {
        assert!(m("read", "ReadMe.txt", false));
        assert!(m("README", "readme.txt", false));
        assert!(!m("README", "readme.txt", true));
        assert!(m("readme", "readme.txt", true));
        assert!(!m("xyz", "readme.txt", false));
    }

    #[test]
    fn multi_terms_and() {
        assert!(m("read txt", "readme.txt", false));
        assert!(!m("read doc", "readme.txt", false));
    }

    #[test]
    fn wildcards() {
        assert!(m("*.txt", "readme.txt", false));
        assert!(!m("*.txt", "readme.txt.bak", false));
        assert!(m("read?e", "readme", false));
        assert!(m("r*d*e", "readme", false));
        assert!(m("*.TXT", "readme.txt", false));
        assert!(!m("*.TXT", "readme.txt", true));
        assert!(m("a*b*c", "aXXbYYc", false));
        assert!(!m("a*b*c", "aXXbYY", false));
    }

    #[test]
    fn unicode_case_folding() {
        assert!(m("über", "ÜBER.txt", false));
        assert!(!m("über", "ÜBER.txt", true));
        assert!(m("报告", "年度报告2024.docx", false));
    }

    #[test]
    fn ascii_needle_in_utf8_text() {
        assert!(m("txt", "中文名称.txt", false));
        assert!(!m("abc", "中文名称.txt", false));
    }

    #[test]
    fn wildcards_on_utf8_text() {
        assert!(m("*.txt", "中文名称.txt", false));
        assert!(m("中文*", "中文名称.txt", false));
        assert!(m("中*.txt", "中文名称.txt", false));
        assert!(!m("中*.doc", "中文名称.txt", false));
        assert!(m("?.txt", "中.txt", false));
        assert!(!m("??.txt", "中.txt", false));
        assert!(m("?文*", "中文名称.txt", false));
    }
}

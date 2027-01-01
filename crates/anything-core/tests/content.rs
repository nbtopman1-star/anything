//! M3 端到端验证：在真实索引上对临时目录里的夹具文件做内容扫描。
//! 夹具覆盖 UTF-8 / GBK / UTF-16 LE / UTF-16 BE 文本、docx / xlsx / pptx、PDF、
//! 二进制文件、超大文件与无命中文件。需要管理员权限；无权限时跳过。

use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use anything_core::content::{
    collect_scope_candidates, start_content_scan, ContentEvent, ContentHit, ContentOptions,
};
use anything_core::index::Index;
use anything_core::search::parse_scope;

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn build_pdf(text: &str) -> Vec<u8> {
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        {
            let stream = format!("BT /F1 12 Tf 72 100 Td ({}) Tj ET", text);
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                stream.len(),
                stream
            )
        },
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, obj));
    }
    let xref_pos = out.len();
    out.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
    out.push_str("0000000000 65535 f \n");
    for off in &offsets {
        out.push_str(&format!("{:010} 00000 n \n", off));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        xref_pos
    ));
    out.into_bytes()
}

fn write_ooxml(path: &std::path::Path, entry: &str, xml: &str) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("[Content_Types].xml", opts).unwrap();
    zip.write_all(b"<Types/>").unwrap();
    zip.start_file(entry, opts).unwrap();
    zip.write_all(xml.as_bytes()).unwrap();
    zip.finish().unwrap();
}

fn run_scan(
    index: &Arc<Index>,
    scope: &[anything_core::search::ScopeDir],
    query: &str,
    opts: ContentOptions,
) -> (Vec<(String, String)>, anything_core::content::ContentStats) {
    let candidates = collect_scope_candidates(index, scope);
    let scan = start_content_scan(Arc::clone(index), query, candidates, opts);
    let mut hits: Vec<(String, String)> = Vec::new();
    let stats;
    loop {
        match scan.rx.recv_timeout(Duration::from_secs(30)) {
            Ok(ContentEvent::Hit(ContentHit {
                volume,
                entry,
                snippet,
            })) => {
                let path = index.path(volume as usize, entry as usize);
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                hits.push((name, snippet));
            }
            Ok(ContentEvent::Done(s)) => {
                stats = s;
                break;
            }
            Err(e) => panic!("等待内容扫描结束失败：{e:?}"),
        }
    }
    hits.sort();
    (hits, stats)
}

#[test]
fn content_scan_fixtures() {
    let tmp = std::env::temp_dir();
    let base = tmp.join(format!(
        "anything_content_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&base).unwrap();
    let _guard = TempDir(base.clone());

    // 夹具
    fs::write(
        base.join("utf8.txt"),
        "UTF-8 文本 live_content_alpha 标记一\n第二行",
    )
    .unwrap();
    let (gbk, _, _) = encoding_rs::GBK.encode("GBK 文本 live_content_alpha 标记二");
    fs::write(base.join("gbk.txt"), &gbk).unwrap();
    let mut le = vec![0xFF, 0xFE];
    le.extend("UTF16LE live_content_alpha 标记三".encode_utf16().flat_map(|u| u.to_le_bytes()));
    fs::write(base.join("utf16le.txt"), &le).unwrap();
    let mut be = vec![0xFE, 0xFF];
    be.extend("UTF16BE live_content_alpha 标记四".encode_utf16().flat_map(|u| u.to_be_bytes()));
    fs::write(base.join("utf16be.txt"), &be).unwrap();
    write_ooxml(
        &base.join("doc.docx"),
        "word/document.xml",
        r#"<w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Word 文档 live_content_alpha 标记五</w:t></w:r></w:p></w:body></w:document>"#,
    );
    write_ooxml(
        &base.join("sheet.xlsx"),
        "xl/sharedStrings.xml",
        r#"<sst><si><t>Excel 单元格 live_content_alpha 标记六</t></si></sst>"#,
    );
    write_ooxml(
        &base.join("slides.pptx"),
        "ppt/slides/slide1.xml",
        r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><a:p><a:r><a:t>PPT 幻灯片 live_content_alpha 标记七</a:t></a:r></a:p></p:cSld></p:sld>"#,
    );
    fs::write(base.join("sample.pdf"), build_pdf("PDF sample live_content_alpha")).unwrap();
    fs::write(
        base.join("binary.bin"),
        b"\x00\x01\x02\x89PNG\r\n\x1a\n\x00\x00live_content_alpha\x00\x01\x02",
    )
    .unwrap();
    let mut big = vec![b'a'; 2 * 1024 * 1024];
    big.extend_from_slice(b" live_content_alpha");
    fs::write(base.join("big.txt"), &big).unwrap();
    fs::write(base.join("nohit.txt"), "nothing relevant here").unwrap();

    let index = Arc::new(Index::build_all());
    let scope = vec![parse_scope(&base.to_string_lossy()).unwrap()];
    let drive = base.to_string_lossy().chars().next().unwrap().to_ascii_uppercase();
    if index.volume_pos(drive).is_none() {
        eprintln!("跳过：卷 {}: 未被索引（需要管理员权限）", drive);
        return;
    }

    // 1. 默认选项：1MB 上限、不扫二进制
    let opts = ContentOptions {
        max_file_size: 1024 * 1024,
        threads: 2,
        ..ContentOptions::default()
    };
    let (hits, stats) = run_scan(&index, &scope, "live_content_alpha", opts.clone());
    let names: Vec<&str> = hits.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "doc.docx",
            "gbk.txt",
            "sample.pdf",
            "sheet.xlsx",
            "slides.pptx",
            "utf16be.txt",
            "utf16le.txt",
            "utf8.txt",
        ],
        "默认扫描命中集合不符"
    );
    for (name, snippet) in &hits {
        assert!(
            snippet.to_lowercase().contains("live_content_alpha"),
            "{name} 的命中片段缺少关键词：{snippet:?}"
        );
    }
    assert_eq!(stats.skipped_binary, 1, "binary.bin 应被跳过");
    assert_eq!(stats.skipped_big, 1, "big.txt 应因超过上限被跳过");
    assert_eq!(stats.hits, 8);

    // 2. 开启二进制原始扫描 + 不限大小：binary.bin 与 big.txt 也命中
    let opts2 = ContentOptions {
        max_file_size: 0,
        scan_binary: true,
        threads: 2,
        ..ContentOptions::default()
    };
    let (hits2, stats2) = run_scan(&index, &scope, "live_content_alpha", opts2);
    let names2: Vec<&str> = hits2.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names2.contains(&"binary.bin"), "scan_binary 应命中二进制文件");
    assert!(names2.contains(&"big.txt"), "max_file_size=0 应扫描大文件");
    assert_eq!(hits2.len(), 10);
    assert_eq!(stats2.skipped_binary, 0);
    assert_eq!(stats2.skipped_big, 0);
    let bin_snip = &hits2.iter().find(|(n, _)| n == "binary.bin").unwrap().1;
    assert!(bin_snip.to_lowercase().contains("live_content_alpha"));

    // 3. 多关键词 AND（中文关键词，来自 UTF-16 文件）
    let (hits3, _) = run_scan(&index, &scope, "live_content_alpha 标记三", opts.clone());
    let names3: Vec<&str> = hits3.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names3, vec!["utf16le.txt"]);

    // 4. 大小写：默认不区分；--case 时全大写查询不命中
    let (hits4, _) = run_scan(&index, &scope, "LIVE_CONTENT_ALPHA", opts.clone());
    assert_eq!(hits4.len(), 8);
    let mut case_opts = opts.clone();
    case_opts.case_sensitive = true;
    let (hits5, _) = run_scan(&index, &scope, "LIVE_CONTENT_ALPHA", case_opts);
    assert_eq!(hits5.len(), 0);

    // 5. 通配符在内容搜索中按字面量处理
    let (hits6, _) = run_scan(&index, &scope, "live_*alpha", opts);
    assert_eq!(hits6.len(), 0);
}

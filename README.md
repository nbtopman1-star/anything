# Perch

Windows 本地文件搜索工具：按文件名（MFT 内存索引，即时返回）或按文件内容（按需并行扫描，流式返回）查找文件。目标与验收标准见 `docs/adr/0003-faster-than-everything-criteria.md`，领域术语见 `GLOSSARY.md`。

## 当前进度

- **M1（已完成）**：核心文件名索引 + CLI 文件名搜索
  - 直接解析各固定 NTFS 卷的原始 `$MFT`（含全部硬链接名），每次启动重建，不落盘
  - 查询：子串、`*` `?` 通配符、多关键词 AND、大小写折叠、`--path` 目录过滤、`--match-path`
  - 基准对照：`perch bench --compare-es tools/es/es.exe`，结果见 `docs/benchmarks.md`
- M2：USN 日志实时增量更新（计划中）
- M3：内容扫描引擎（编码识别、OOXML/PDF 正文抽取、流式、中止、进度）+ CLI（计划中）
- M4：egui 桌面 GUI（计划中）
- M5：与 Everything 完整基准对比与调优（计划中）

## 构建

需要 Rust 工具链（本机在 `~/.cargo/bin`）与管理员权限的终端（读取卷的 $MFT 需要提权）。

```bash
cargo build --release
# 产物：target/release/perch.exe
```

## CLI 用法

```bash
# 索引统计（每卷条目数、耗时、内存）
perch index --stats

# 文件名搜索（默认最多显示 100 条，0 表示不限）
perch search readme
perch search "*.rs" --path F:\Orca\anything --limit 20
perch search "readme txt" --case --match-path
perch search 报告 --json

# 只输出路径（脚本对账用）
perch search "*" --path D:\ --limit 0 --paths-only

# 基准测试（可选与 Everything es.exe 对照命中数）
perch bench --queries bench/queries.toml --runs 5
perch bench --compare-es tools/es/es.exe
```

`--content`（内容搜索）在 M3 实现，当前传入会提示未实现。

## 目录结构

- `crates/perch-core`：MFT 原始解析（`mft_raw.rs`）、USN 枚举回退（`mft.rs`）、内存索引（`index.rs`）、查询匹配（`query.rs`）、文件名搜索（`search.rs`）
- `crates/perch-cli`：`perch` 命令行（`search` / `index` / `bench`）
- `bench/queries.toml`：基准查询集
- `GLOSSARY.md`、`docs/adr/`：领域词汇表与架构决策记录
- `docs/benchmarks.md`：基准测试记录

# Anything

Windows 本地文件搜索工具：按文件名（MFT 内存索引，即时返回）或按文件内容（按需并行扫描，流式返回）查找文件。目标与验收标准见 `docs/adr/0003-faster-than-everything-criteria.md`，领域术语见 `GLOSSARY.md`。

## 当前进度

- **M1（已完成）**：核心文件名索引 + CLI 文件名搜索
  - 直接解析各固定 NTFS 卷的原始 `$MFT`（含全部硬链接名），每次启动重建，不落盘
  - 查询：子串、`*` `?` 通配符、多关键词 AND、大小写折叠、`--path` 目录过滤、`--match-path`
  - 基准对照：`anything bench --compare-es tools/es/es.exe`，结果见 `docs/benchmarks.md`
- **M2（已完成）**：USN 日志实时增量更新
  - 每卷记录 Journal ID 与 USN 游标，默认每秒轮询，增量应用新建/重命名/移动/删除/硬链接变更
  - 日志 ID 变化、游标回绕、日志消失、读取失败 → 整卷重扫；卷离线移除条目、恢复后重扫
  - 无 USN 日志的卷不擅自开启，退化为定时整卷重扫（默认 5 分钟）
  - 索引放在读写锁后：查询短读锁，监控线程写锁应用变更；`anything watch` 实时输出变更事件
- **M3（已完成）**：内容扫描引擎 + CLI 内容搜索
  - 按需并行扫描，不建全文索引；候选集为搜索范围内的存活文件（非目录、非重解析点）
  - 编码自动识别：UTF-8（含 BOM）、UTF-16 LE/BE（BOM 或 NUL 模式）、GB18030/GBK
  - OOXML（docx/xlsx/pptx）按魔数识别并抽取正文（ZIP + XML）；PDF 抽取文本层（lopdf，失败回退原始字节扫描）
  - 老式 OLE2（doc/xls/ppt）走原始字节扫描（UTF-8/UTF-16LE/BE/GB18030 多编码）；纯二进制默认跳过（先读 8KB 预判，不读完整文件），`--scan-binary` 可开启原始扫描
  - 默认跳过 >64MB 文件（`--max-size-mb` 可调，0 不限）；流式结果 + 进度 + 中止；命中片段（文本/抽取正文取命中行，原始字节取周边解码）
  - SSD 卷全并发（默认物理核数），HDD 卷每盘单线程按路径排序顺序读；`--all` 交集模式下候选集 = 文件名命中集
- M4：egui 桌面 GUI（计划中）
- M5：与 Everything 完整基准对比与调优（计划中）

## 构建

需要 Rust 工具链（本机在 `~/.cargo/bin`）与管理员权限的终端（读取卷的 $MFT / USN 日志需要提权）。

```bash
cargo build --release
# 产物：target/release/anything.exe
cargo test        # 单元测试 + 真实卷上的 USN 实时更新端到端测试
```

## CLI 用法

```bash
# 索引统计（每卷条目数、耗时、内存）
anything index --stats

# 文件名搜索（默认最多显示 100 条，0 表示不限）
anything search readme
anything search "*.rs" --path F:\Orca\anything --limit 20
anything search "readme txt" --case --match-path
anything search 报告 --json

# 内容搜索（按 Enter 语义：执行即扫描；流式输出 [内容] 路径 + 命中片段）
anything search 量子猫计划 --content --path F:\docs
anything search "license" --content --path "D:\Program Files" --limit 5
anything search 用户 --content --path F:\docs --json --limit 20
anything search foo --name --content              # 任一满足（并集）
anything search foo --name --content --all        # 同时满足（交集，候选集=文件名命中）
anything search foo --content --scan-binary       # 二进制也做原始字节扫描
anything search foo --content --max-size-mb 0     # 不限单文件大小

# 只输出路径（脚本对账用）
anything search "*" --path D:\ --limit 0 --paths-only

# 实时监听文件系统变化（USN 日志），输出 + 新建 / ~ 重命名 / - 删除 等事件
anything watch
anything watch --seconds 10 --interval-ms 200 --json

# 基准测试（可选与 Everything es.exe 对照命中数）
anything bench --queries bench/queries.toml --runs 5
anything bench --compare-es tools/es/es.exe
```

内容搜索的流式输出与进度显示在 stderr，结果在 stdout；`--json` 时输出单个 JSON 对象。

## 目录结构

- `crates/anything-core`：MFT 原始解析（`mft_raw.rs`）、USN 枚举回退（`mft.rs`）、内存索引与增量修改（`index.rs`）、USN 日志读取（`usn.rs`）、实时监控（`live.rs`）、查询匹配（`query.rs`）、文件名搜索（`search.rs`）、内容扫描与正文抽取（`content.rs`）
- `crates/anything-cli`：`anything` 命令行（`search` / `index` / `bench` / `watch`）
- `bench/queries.toml`：基准查询集
- `GLOSSARY.md`、`docs/adr/`：领域词汇表与架构决策记录
- `docs/benchmarks.md`：基准测试记录

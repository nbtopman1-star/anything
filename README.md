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
- M3：内容扫描引擎（编码识别、OOXML/PDF 正文抽取、流式、中止、进度）+ CLI（计划中）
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

# 只输出路径（脚本对账用）
anything search "*" --path D:\ --limit 0 --paths-only

# 实时监听文件系统变化（USN 日志），输出 + 新建 / ~ 重命名 / - 删除 等事件
anything watch
anything watch --seconds 10 --interval-ms 200 --json

# 基准测试（可选与 Everything es.exe 对照命中数）
anything bench --queries bench/queries.toml --runs 5
anything bench --compare-es tools/es/es.exe
```

`--content`（内容搜索）在 M3 实现，当前传入会提示未实现。

## 目录结构

- `crates/anything-core`：MFT 原始解析（`mft_raw.rs`）、USN 枚举回退（`mft.rs`）、内存索引与增量修改（`index.rs`）、USN 日志读取（`usn.rs`）、实时监控（`live.rs`）、查询匹配（`query.rs`）、文件名搜索（`search.rs`）
- `crates/anything-cli`：`anything` 命令行（`search` / `index` / `bench` / `watch`）
- `bench/queries.toml`：基准查询集
- `GLOSSARY.md`、`docs/adr/`：领域词汇表与架构决策记录
- `docs/benchmarks.md`：基准测试记录

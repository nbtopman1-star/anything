# 基准测试记录

## M1（2027-01-01）：文件名索引与搜索

环境：Windows 11 Pro 22631，4 个固定 NTFS 卷（C: 500GB、D: 2TB、E: 4TB、F: 4TB），
Anything 索引条目 2,521,347（文件 2,182,588 / 目录 338,759）。
基线：Everything 1.4.1.1005（`D:\Program Files (x86)\Everything`）+ ES 1.1.1.40（`tools/es/es.exe`）。
查询集：`bench/queries.toml` 的 50 条 filename 查询，每查询 5 次。

### 索引构建（`anything index --stats`）

| 卷 | 条目数 | 耗时 | 来源 |
|---|---:|---:|---|
| C: | 1,168,411 | 1.57 s | 原始 $MFT |
| D: | 709,992 | 1.26 s | 原始 $MFT |
| E: | 212,141 | 2.00 s | 原始 $MFT |
| F: | 430,803 | 3.05 s | 原始 $MFT |
| 合计 | 2,521,347 | **3.05 s**（四卷并行） | |

- 进程内存：工作集 **118.2 MB** / 私有 **158.4 MB**（Everything 运行时：工作集 242.4 MB / 私有 229.6 MB）。
- 冷启动到可查询：Anything 约 **3–4 s**；Everything 强制结束后重启到响应第一条 `es.exe` 查询约 **14.3 s**（加载 106 MB `Everything.db` 并同步日志）。

### 查询延迟（`anything bench --runs 5`，进程内计时，250 样本）

| 指标 | 数值 |
|---|---:|
| 中位数 | **5.95 ms** |
| 平均 | 5.61 ms |
| P95 | 9.09 ms |
| P99 | 10.21 ms |
| 最大 | 12.80 ms |

- 通配符 `*.png`（252,433 条命中）最慢，约 10.2 ms；中文关键词约 7 ms。
- `es.exe -get-result-count` 端到端耗时约 28–46 ms/次（含进程启动与 IPC），不可与进程内查询延迟直接比较，仅作参考。

### 命中数与 Everything 对照（`anything bench --compare-es tools/es/es.exe`）

50 条查询中 47 条命中数与 Everything **完全一致**；其余 3 条差值为 ±1~+5
（`error` -1、`data` +3、`*.exe` +5），来自基准运行期间文件系统并发变化，而非匹配语义差异。

全量条目数对照（同一时刻导出）：

| 卷 | Anything | Everything | 说明 |
|---|---:|---:|---|
| C: | 1,168,411 | 1,168,405 | 差值为对照后新建的临时文件 |
| D: | 709,992 | 709,992 | 完全一致 |
| E: | 212,141 | 212,141 | 完全一致 |
| F: | 430,803 | 431,182 | 对照时 F: 正在构建（target 目录频繁增删）；剩余差异为 es.exe GBK 输出的编码丢失 |

### 已知差异与说明

- 硬链接：Anything 解析原始 $MFT，覆盖全部 `$FILE_NAME` 属性（含 WinSxS / WindowsApps / 微信文件的硬链接名），与 Everything 一致；DOS 8.3 短名（namespace 2）不收录。
- 元文件：`$MFT`、`$Extend`、`$RmMetadata` 等 NTFS 系统元文件及其子树不收录，与 Everything 一致。
- 重解析点/联接点条目计入索引（与 Everything 一致），内容扫描时跳过。
- `FSCTL_ENUM_USN_DATA` 枚举保留为原始 $MFT 解析失败时的回退路径。

## M2（2027-01-01）：USN 日志实时增量更新

- 端到端测试 `cargo test -p anything-core --test live`：在真实 C: 卷上启动 `LiveIndex`（轮询 100ms），依次验证新建文件、重命名、在新建子目录内建文件、跨目录移动、删除文件与目录，均在 1 秒内反映到搜索索引，路径解析正确。全部通过（测试耗时约 6s，含建索引）。
- 手工验证 `anything watch --interval-ms 200`：新建 / 重命名 / 删除探针文件均产生对应事件（`+` / `~` / `-`），事件路径与真实路径一致；同时正确跟随系统上 Chrome 等程序的文件替换改名。
- 实现要点：先取日志游标再扫描 MFT，扫描后重放游标之后的变更，避免扫描窗口内漏变更；重命名按 `RENAME_OLD_NAME`/`RENAME_NEW_NAME` 配对并原地更新条目，子条目父下标保持有效；删除置墓碑，搜索跳过。

## M3（2027-01-01）：内容扫描引擎

### 端到端夹具测试（`cargo test -p anything-core --test content`）

临时目录 11 个夹具文件，查询 `live_content_alpha`：
- 默认选项（1MB 上限、不扫二进制）命中 8 个：UTF-8、GBK、UTF-16LE、UTF-16BE 文本，docx、xlsx、pptx，PDF；`binary.bin` 计入跳过二进制、2MB 的 `big.txt` 计入跳过超大；`nohit.txt` 不命中。
- `scan_binary=true, max_file_size=0`：命中 10 个（含二进制原始扫描与 2MB 大文件）。
- 多关键词 AND（`live_content_alpha 标记三`）只命中 UTF-16LE 文件；`--case` 时全大写查询不命中；通配符 `*` 在内容搜索中按字面量处理不命中。
- 全部通过（测试耗时约 12s，含建索引）。

### 真实数据验证

- 微信文件目录 `D:\WeChat Files\...\FileStorage\File\2025-07`（273 个候选，查询"用户"，limit 5）：
  - 真实 `.docx` 抽出正文并命中片段"创建数据库用户"
  - 真实 `.xlsx` 抽出单元格文本（含中文）
  - 真实中文 `.pdf` 经 lopdf ToUnicode 抽取命中"未实现管理用户的权限分离。"
  - 老式 `.doc`（OLE2）经原始字节扫描命中可读中文片段；老式 `.xls` 命中但片段为尽力解码的混合文本
  - 处理 49 个文件 / 23.0 MB / 0.09 s（命中 5 条后提前停止）
- `D:\Program Files`（SSD，55,996 个候选）无命中查询全量扫描：读取 2.0 GB、跳过二进制 24,520、跳过超大 45，用时 **1.84 s**（约 1.1 GB/s 有效吞吐；8KB 头部预判避免读完整二进制文件，优化前读 8.7 GB / 4.80 s）。
- `F:\Orca\anything\perch\target`（HDD，3,743 个候选，路径排序后单线程顺序读）：1.0 GB / 0.66 s。
- CLI 模式验证：仅内容、任一满足（`--name --content`）、同时满足（`--all`）、`--scan-binary`、`--limit`、`--json` 输出均符合预期；同一文件既文件名命中又内容命中时标记为"文件名+内容"且只占一行。

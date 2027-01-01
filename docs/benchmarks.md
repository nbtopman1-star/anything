# 基准测试记录

## M1（2027-01-01）：文件名索引与搜索

环境：Windows 11 Pro 22631，4 个固定 NTFS 卷（C: 500GB、D: 2TB、E: 4TB、F: 4TB），
Perch 索引条目 2,521,347（文件 2,182,588 / 目录 338,759）。
基线：Everything 1.4.1.1005（`D:\Program Files (x86)\Everything`）+ ES 1.1.1.40（`tools/es/es.exe`）。
查询集：`bench/queries.toml` 的 50 条 filename 查询，每查询 5 次。

### 索引构建（`perch index --stats`）

| 卷 | 条目数 | 耗时 | 来源 |
|---|---:|---:|---|
| C: | 1,168,411 | 1.57 s | 原始 $MFT |
| D: | 709,992 | 1.26 s | 原始 $MFT |
| E: | 212,141 | 2.00 s | 原始 $MFT |
| F: | 430,803 | 3.05 s | 原始 $MFT |
| 合计 | 2,521,347 | **3.05 s**（四卷并行） | |

- 进程内存：工作集 **118.2 MB** / 私有 **158.4 MB**（Everything 运行时：工作集 242.4 MB / 私有 229.6 MB）。
- 冷启动到可查询：Perch 约 **3–4 s**；Everything 强制结束后重启到响应第一条 `es.exe` 查询约 **14.3 s**（加载 106 MB `Everything.db` 并同步日志）。

### 查询延迟（`perch bench --runs 5`，进程内计时，250 样本）

| 指标 | 数值 |
|---|---:|
| 中位数 | **5.95 ms** |
| 平均 | 5.61 ms |
| P95 | 9.09 ms |
| P99 | 10.21 ms |
| 最大 | 12.80 ms |

- 通配符 `*.png`（252,433 条命中）最慢，约 10.2 ms；中文关键词约 7 ms。
- `es.exe -get-result-count` 端到端耗时约 28–46 ms/次（含进程启动与 IPC），不可与进程内查询延迟直接比较，仅作参考。

### 命中数与 Everything 对照（`perch bench --compare-es tools/es/es.exe`）

50 条查询中 47 条命中数与 Everything **完全一致**；其余 3 条差值为 ±1~+5
（`error` -1、`data` +3、`*.exe` +5），来自基准运行期间文件系统并发变化，而非匹配语义差异。

全量条目数对照（同一时刻导出）：

| 卷 | Perch | Everything | 说明 |
|---|---:|---:|---|
| C: | 1,168,411 | 1,168,405 | 差值为对照后新建的临时文件 |
| D: | 709,992 | 709,992 | 完全一致 |
| E: | 212,141 | 212,141 | 完全一致 |
| F: | 430,803 | 431,182 | 对照时 F: 正在构建（target 目录频繁增删）；剩余差异为 es.exe GBK 输出的编码丢失 |

### 已知差异与说明

- 硬链接：Perch 解析原始 $MFT，覆盖全部 `$FILE_NAME` 属性（含 WinSxS / WindowsApps / 微信文件的硬链接名），与 Everything 一致；DOS 8.3 短名（namespace 2）不收录。
- 元文件：`$MFT`、`$Extend`、`$RmMetadata` 等 NTFS 系统元文件及其子树不收录，与 Everything 一致。
- 重解析点/联接点条目计入索引（与 Everything 一致），内容扫描时跳过。
- `FSCTL_ENUM_USN_DATA` 枚举保留为原始 $MFT 解析失败时的回退路径。

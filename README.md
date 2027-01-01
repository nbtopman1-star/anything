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
- **M4（已完成）**：egui/eframe 桌面 GUI（`anything-gui.exe`）
  - 中文界面，启动时加载系统微软雅黑（回退等线/黑体/宋体）；单窗口，关窗即退，不做托盘/开机自启/全局热键
  - 应用图标：蓝色圆角方形底 + 白色放大镜 + 镜片内文件线条（`assets/make_icon.py` 生成多尺寸 `.ico`/`.png`/`.rgba`）；两个 exe 由 `build.rs` 调用 windres 嵌入 `.ico`，GUI 另设运行时窗口图标
  - 搜索框自动聚焦、输入即搜（防抖 50ms）；两个勾选框"文件名 / 内容"独立勾选（可只勾其一或都勾，都不勾时不搜索并提示），都勾时显示"任一满足 / 同时满足"切换；另有 区分大小写 / 匹配路径 / 扫描二进制 选项
  - 文件名结果边打边出；内容部分按 Enter 或"搜索内容"按钮开始（编辑查询词或 Esc 立即中止）；结果流式追加并实时按当前排序键插入
  - 虚拟结果表：名称 / 路径 / 大小 / 修改时间 / 命中类型 五列，列头点击排序（默认名称升序；大小/修改时间排序在结果超过 2 万条时忽略，路径排序超过 30 万条时忽略并提示）；同一文件只占一行，命中类型为 文件名 / 内容 / 两者；名称列高亮关键词；名称列文件名左侧与预览面板显示文件图标（按类型取 Windows 系统图标，32×32 取、16×16 显示，仅可见行懒加载并缓存）；大小/修改时间仅对可见行惰性 stat
  - ↑/↓ 选择（自动滚动）、Enter 打开（勾选内容且未扫描时先触发内容搜索）、Ctrl+C 复制路径（焦点不在搜索框时）、Esc 停止扫描/清空、双击打开、右键"打开 / 打开所在文件夹 / 复制路径"、拖入文件夹或点击「选择目录…」（原生文件夹对话框，可多选）生成可移除的路径过滤标签
  - 底部命中片段预览（选中内容命中时显示命中行）；状态栏显示结果数、文件名/内容/两者计数、索引条目数与卷数、内容扫描进度与统计
  - 后台 USN 实时更新索引；内容扫描持有卷索引快照（`Arc<VolumeIndex>`），扫描期间该卷 USN 应用暂缓、扫描结束后一次性补齐，互不干扰
  - 配置持久化：`%APPDATA%\anything\config.toml`（窗口尺寸、勾选与交集、排序、大小上限、扫描二进制等），关窗时保存
- **M5（已完成）**：与 Everything 完整基准对比与调优（结果见 `docs/benchmarks.md`）
  - 文件名：50 条查询命中数与 Everything 49/50 完全一致，中位数 6.30 ms（P95 9.68 ms）
  - 内容：5 条固定查询（中文文档目录 + `D:\Program Files`）比 Everything 1.4 内容搜索快 **11–21 倍**（996–2,901 ms vs 21,041–37,797 ms），且能抽取 docx/xlsx/pptx/pdf 正文
  - 冷启动 2.96 s（Everything 10.7 s）；常驻内存 128 MB / 169 MB（Everything 240 MB / 227 MB）
  - 增量更新延迟 155–375 ms（默认 USN 轮询调为 500 ms）；内容扫描缓冲预分配上限 4 MB
  - `anything bench --content --compare-es tools/es/es.exe` 一条命令复现全部对照（需 Everything 运行中）

## 构建

需要 Rust 工具链（本机在 `~/.cargo/bin`）与管理员权限的终端（读取卷的 $MFT / USN 日志需要提权）。

```bash
cargo build --release
# 产物：target/release/anything.exe（CLI）、target/release/anything-gui.exe（GUI）
cargo test        # 单元测试 + 真实卷上的 USN 实时更新 / 内容扫描端到端测试 + GUI 逻辑测试
```

## GUI 用法

以管理员身份运行 `target/release/anything-gui.exe`（release 版无控制台窗口）：

- 输入关键词即按文件名搜索；勾选"内容"后按 Enter（或点"搜索内容"）开始内容搜索，结果流式出现
- 两个都勾选时：默认"任一满足"（并集）；选"同时满足"则只扫描文件名命中的文件，显示两者都命中的结果
- 拖一个文件夹到窗口上可限定搜索范围，点过滤标签上的 ✕ 移除
- 快捷键：↑/↓ 选择 · Enter 打开（勾选内容且尚未扫描时先开始内容搜索）· Esc 停止扫描，空闲时清空 · Ctrl+C 复制路径（表格有焦点时）· 双击打开 · 右键更多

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

# 基准测试（可选与 Everything es.exe 对照命中数；Everything 需在运行中）
anything bench --queries bench/queries.toml --runs 5
anything bench --compare-es tools/es/es.exe
anything bench --content --compare-es tools/es/es.exe   # 含 [[content]] 内容查询对照
anything bench --content --scan-binary --max-size-mb 0  # 内容查询时扫描二进制、不限大小
```

内容搜索的流式输出与进度显示在 stderr，结果在 stdout；`--json` 时输出单个 JSON 对象。

## 目录结构

- `crates/anything-core`：MFT 原始解析（`mft_raw.rs`）、USN 枚举回退（`mft.rs`）、内存索引与增量修改（`index.rs`）、USN 日志读取（`usn.rs`）、实时监控（`live.rs`）、查询匹配（`query.rs`）、文件名搜索（`search.rs`）、内容扫描与正文抽取（`content.rs`）
- `crates/anything-cli`：`anything` 命令行（`search` / `index` / `bench` / `watch`）
- `crates/anything-gui`：`anything-gui` 桌面界面（egui/eframe，虚拟结果表、实时内容流、配置持久化）
- `bench/queries.toml`：基准查询集
- `assets/`：应用图标（`make_icon.py` 生成脚本、`anything.ico`、`anything.png`、`anything_64.rgba`）与 exe 图标嵌入脚本 `embed_icon.rs`
- `GLOSSARY.md`、`docs/adr/`：领域词汇表与架构决策记录
- `docs/benchmarks.md`：基准测试记录

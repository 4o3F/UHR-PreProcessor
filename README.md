# UHR-PreProcessor

面向超大遥感语义分割数据集的离线预处理工具，计划使用 Rust 与 GDAL 实现。

工具将多光谱 GeoTIFF 与对应的 RGB PNG 标签转换为可追溯的训练数据集：先分析标签、规划空间划分和隔离带，再按窗口提取影像，保留原始波段、数据类型、像素值和地理参考，最后独立验证空间泄露与输出完整性。

## 当前状态

已完成 P1.1～P1.7 的合成数据闭环，以及 P2.1～P2.3 的连续空间块调度、worker 独立句柄、按字节权重准入和受控 Manifest 汇总。P2.4 已接入真实 GF-2 标签、混合 3/4/5 波段回归与独立压力工具；两个真实大场景已完成全量标签标准化、扫描和规划。恢复 G: 测试后，一组真实 tiled 场景的 64/256/1024 tasks × 1/2/4 workers 九组提取、独立校验和压力对照全部通过；striped、全量与正式业务参数仍待验收。P3.1～P3.5 已加入 SQLite 状态、有限重试与恢复、dry-run/计划统计、可选严格源 checksum 及受控故障恢复矩阵，增强仍待实施。最多 65,536 条流式计划已验证汇总顺序和受控缓冲上界。

- [产品需求：PRD Draft v1.1](docs/PRD%20v1.md)
- [实施计划与阶段验收](docs/implementation-plan.md)

按 PRD 第 52 节推进：正确性闭环、并行引擎、运行可靠性、训练集增强与高级规划。**P3.1～P3.5：状态、重试/恢复、dry-run/计划统计与严格源 checksum** 已通过受控回归；新增连续三次实际 SIGKILL、更换 worker 数及八种模拟持久化状态，核对有效文件不重写、损坏项重做与来源变化拒绝，见 [P3.5 验证记录](docs/p3.5-validation.md)。单组 G: tiled 的历史压力验证见 [实际记录](docs/p2.4-g-direct-validation.md)；当前 G:/F: 原始路径不可见，真实恢复规模验收仍为 TODO。Phase 3 出口尚未全部通过，后续功能步骤为 P4.1 增强规划，每个子步骤均按 [AGENTS.md](AGENTS.md) 说明计划与目标。

构建需要 Rust 工具链、`pkg-config`、GDAL 和 SQLite 开发库；Ubuntu 可安装 `libgdal-dev gdal-bin libsqlite3-dev`。CI 使用相同系统依赖，SQLite 与 GDAL 共用系统库。

CI 提供依赖目标机器系统 GDAL/SQLite 的 x86_64 release binary，最低支持 Ubuntu 22.04。22.04 与 24.04 分别使用原生系统库构建并打包，包含 SHA-256 和构建信息；随后在新的仅装运行库的环境中执行实际 TIFF/PNG 流水线。不同 GDAL SONAME 不能混用同一个 binary，运行无需 Rust 或开发包。下载与安装见 [binary 分发说明](docs/binary-distribution.md)。

## 配置检查

CLI 使用 Clap 解析。通过以下命令查看全部子命令、单个子命令的参数或版本；这些操作不读取配置文件：

```sh
cargo run --locked -- --help
cargo run --locked -- extract --help
cargo run --locked -- --version
```

`--config <FILE>` 是所有子命令共用的必填全局参数，可放在子命令之前或之后，也支持 `--config=<FILE>`。参数解析错误返回退出码 2，配置或执行错误返回退出码 1。

`examples/fixture.toml` 仅展示合成测试参数，不代表真实数据集的类别或业务阈值。配置中的相对路径以配置文件所在目录为基准。

```sh
cargo run --locked -- check-config --config examples/fixture.toml
```

该命令校验配置，并通过 tracing INFO 事件报告内容策略的 SHA-256 哈希和类别数。源文件快速指纹使用规范路径、大小和修改时间，并覆盖 TIFF 的 `.msk`/`.aux.xml` sidecar；它不能代替严格内容校验。

在 `[input]` 中设置 `fingerprint_mode = "checksum"` 可启用严格模式，默认值为 `"metadata"`。严格模式用固定 64 KiB 缓冲计算 Image/Label/sidecar 的内容 SHA-256，并在缓存、规划、恢复和校验中使用；同尺寸/同 mtime 的内容替换也会改变源身份。模式不改变 config_hash，但不能混用旧模式的缓存、计划或登记输出。严格模式在各阶段边界可能重复顺序读取整份 TIFF 字节，增加 I/O，不通过 GDAL 解码 Image 像素。

将真实 TIFF 与包含 RGB 三通道的 PNG 标签放入配置指定的目录后，运行（允许指向普通文件的符号链接，断链报错；标签若另含 alpha，直接忽略）：

```sh
cargo run --locked -- discover --config path/to/config.toml
```

命令逐组按同名配对 Image/Label，从每张 TIFF 读取 GeoTransform、CRS、尺寸、波段 dtype、nodata、块大小和压缩方式，核对对应 PNG 的尺寸，并将排序后的场景目录及重叠分组写入工作目录的 `scenes.json`。源影像的空间信息不由配置指定。当前 PNG 标签按与对应 TIFF 逐像素对齐的输入约定处理，标准化缓存继承该 TIFF 的地理参考；尺寸核对本身不证明标注内容已配准。

`[spatial]` 配置空间划分策略及空间单元大小，`planning_crs` 指定跨场景比较 footprint、距离和 guard 的统一目标坐标系，不覆盖任一源 TIFF 的 CRS 或 GeoTransform。默认可直接使用所有影像共有的米制投影 CRS；若输入包含经纬度或多个 CRS，目前需要指定例如 `planning_crs = "EPSG:32633"` 的适用米制投影。工具只转换用于规划的 footprint，不重采样源影像；超出所选投影适用范围的数据会失败。

标签标准化命令：

```sh
cargo run --locked -- prepare-labels --config path/to/config.toml
```

它将 PNG 的 RGB8 三通道精确映射为 `.work/labels/*.class.tif`，按 class ID 上限选择 UInt8/UInt16，继承 TIFF 的地理参考。文件若含 alpha，忽略该通道，原始 RGB 值照常参与映射，不依据透明度丢弃像素或合成背景。普通和 Adam7 交错 PNG 都按行处理；未知 RGB（包括透明像素中的 RGB）或损坏文件会失败，不发布可复用的新缓存。Image 可混合 3/4/5 波段场景，每个场景独立保留原始波段顺序和 dtype，不做 RGB 通道转换。

候选扫描命令：

```sh
cargo run --locked -- scan --config path/to/config.toml
```

它只从标准化 Label 读取完整 patch 窗口，生成 `.work/candidates.jsonl`、`.work/spatial_units.jsonl` 和带哈希的 `.work/scan.json`。目前仅支持非重叠网格，partial edge 会舍弃；低于 `min_valid_ratio` 的候选仍保留完整类别 histogram 和拒绝状态。

扫描完成后运行规划：

```sh
cargo run --locked -- plan --config path/to/config.toml
```

规划结果位于 `.work/extraction_plan.jsonl`、`.work/plan_rejections.jsonl` 和 `.work/plan.json`。重叠 Scene Group 整体分配，其他 Spatial Unit 按连续空间顺序分配；完整 patch footprint 与其他 split 区域相交或进入 guard 时拒绝。比例是目标，若某个 split 在 guard 后没有可用 patch，命令会失败。像素 guard 仅适用于所有场景共享原生米制 CRS；跨 CRS 数据须使用米制 guard。

也可一步执行至计划，不提取 Image patches：

```sh
cargo run --locked -- dry-run --config path/to/config.toml
```

该命令保留工作目录中的 Label cache、候选和冻结计划，在 `work.root/metadata/stats.json` 输出候选数、预计接受数、split/类别分布、拒绝与 guard 统计、未压缩像素磁盘估算和增强估计。Image nodata 未检查，实际交付数可能更少；磁盘估算不含编码压缩、TIFF 头、Manifest 和文件系统开销。histogram 按 patch 窗口计数，不是去重后的全场景像素数。

guard 后为空的 split 在 dry-run 的 `empty_required_splits` 中报告，普通 plan/extract 仍拒绝交付。无足够正权重空间组时仍报错，不伪造分配。dry-run 不创建输出数据集或 task attempts；完整证据见 [P3.4 验证](docs/p3.4-validation.md)。

规划完成后执行窗口提取，默认使用 1 个 worker：

```sh
cargo run --locked -- extract --config path/to/config.toml
```

命令先核对计划哈希与源指纹，再按窗口生成 `output.root` 下的 train/val/test GeoTIFF 和 `metadata/manifest.parquet`、`dataset.json`、`classes.json`、`split.json`、`stats.json`、`run.json`。Image nodata 比例超阈值的任务在 Manifest 中保留 split、状态与原因，输出路径为空。Manifest 的 `class_histogram` 为 JSON 数组字符串；增强字段为空。首次输出目录必须不存在，CLI 可自动恢复登记过的 checkpoint 或复核登记过的正式输出；正常失败不发布部分数据。单独执行 `extract` 后应运行 `validate-base`。

在配置中设置提取性能参数，下面使用 4 个 worker，其余参数为默认值；worker 数允许 1～256、默认 1，队列容量允许 1～64：

```toml
[performance]
workers = 4
memory_budget = 1024       # MiB，整个提取准入预算
gdal_cache_mb = 64         # MiB，GDAL 全局 block cache 预留
manifest_buffer_mb = 16   # MiB，Manifest 活跃批次/编码缓冲预留
queue_capacity = 2        # 每个 worker、每个方向的空间块队列容量
```

这些执行参数不参与 `config_hash`，无需因性能参数改变而重建计划。调度器按同场景、同行且水平相邻的位置分块，每块最多 32 个 accepted tasks，再根据预算和 worker 份额缩小块大小。单个大 patch 可超出均分份额，但必须能放进全局可用额度。有限任务队列与有限输出汇总队列产生背压；额度覆盖已排队、正在执行和已完成但未汇总的任务，直到主线程消费结果才释放。总 outstanding 空间块数还受 `workers × (queue_capacity + 1)` 限制。worker 在自己的线程内打开并复用 Image/Label Dataset，逐 patch 读写窗口，GDAL 内层线程固定为 1。

预算先预留 GDAL cache、Manifest 活跃缓冲及预期 Parquet footer、输入/计划元数据、32 MiB 基础开销、每 worker 2 MiB 线程开销及有限计划预取/解析空间；剩余额度按 patch 尺寸、波段/dtype、原生 block、标签 tile、nodata/mask、编码/校验和任务元数据计算保守权重。GDAL cache 通过实际 API 设置，并在成功/失败退出时恢复原上限。Manifest 行批次和 row group 有限，估计或实际缓冲超过预留时明确失败。预算不足不会发布正式数据集。

本步采用 PRD §21.3 允许的简化模型：栅格读取、编码和写入仍在 worker 内完成，输出队列传递有限的 Manifest/统计写入结果，不传递像素 buffer。主线程按计划顺序汇总，所有线程退出后才发布或清理临时数据集。`run.json` 记录执行配置来源，不记录运行测量值。改变 Manifest 缓冲可能改变 Parquet row group 布局，记录内容和顺序保持一致。

每个块携带稳定序号，汇总前核对序号及实际返回记录数；缺失或多余结果直接失败。基础 Manifest 按 `(scene_id, pixel_y, pixel_x)` 严格递增，跨批次拒绝重复或逆序记录，只保留上一条排序键和有限写入批次，不收集全部结果进行排序。慢块会阻塞后续汇总并产生背压。`chunk`/`collector` span 提供块上下文，Manifest 活跃行数和 Row/Arrow/编码缓冲的字节采样通过 tracing-opentelemetry 导出；SDK histogram 保存采样分布，退出时 gauge 归零。这些采样不包括 Parquet footer、分配器等进程内存，不代表 RSS。

预算是准入估算，覆盖受控缓冲和预留，尚不等于实际进程 RSS 的硬上限。GDAL/编解码器、分配器、SDK 与操作系统的实际开销需独立测量，大图提取压力验收仍属 P2.4 TODO。GDAL cache 上限同时用于标签标准化、候选扫描、提取和独立校验；它是进程全局资源，库模式会互斥自身的这些阶段并恢复上限，嵌入方需要协调进程中其他 GDAL 使用方。

基础数据集的独立校验与一键执行：

```sh
cargo run --locked -- validate-base --config path/to/config.toml
cargo run --locked -- stats --config path/to/config.toml
cargo run --locked -- run --config path/to/config.toml
```

`validate-base` 从正式输出重新读取 Manifest 与 Image/Label，逐窗口核对源像素、class histogram、GeoTransform/CRS、nodata/mask 和输出文件集合，再对不同 split 的实际 footprint 执行相交与 guard 检查。`validate` 在当前仅支持 `augmentation.mode=none` 的基础模式中执行同一校验；`stats` 先校验再通过 tracing 报告统计，机器读取使用 `metadata/stats.json`。`run` 串起全流水线，运行指标通过 OpenTelemetry 与 tracing 记录；`run.json` 保留软件版本、配置哈希和计划来源，tracing INFO 事件报告验证计数和数据集路径。当前空间校验最多支持 250,000 个交付 patch，超出时明确失败。

## Patch 重试

```toml
[execution]
max_retries = 2       # 默认最多重试两次，加上首次共三次尝试；允许 0～8
retry_delay_ms = 25   # 每次重试间隔；允许 0～60000
```

只重试 patch 的 GDAL 打开/读取、写入及文件发布 I/O 错误；每次失败清理未完成文件对并关闭 worker 句柄，再重新打开源数据。未知类别、配置/来源/计划冲突、不安全任务、不可保真的 dtype/mask 或输出像素/地理信息不一致属于 fatal error，不重试。超过次数或出现 fatal error 返回非零且不发布正式数据集，当前不提供 partial success 模式。执行参数不参与 config_hash，run.json 只记录重试参数来源；尝试计数通过 tracing/OpenTelemetry SDK 的 `uhr.patch.attempts` 导出，终端仅在重试或失败时追加诊断。

## 阶段状态

除 `check-config` 外，流水线 CLI 在配置的工作目录建立 `state.sqlite`。数据库保存 scene、标签缓存、候选、空间单元、split assignment、计划任务、命令结果、阶段汇总、错误以及阶段产物的路径、大小和 SHA-256，不保存像素。运行 ID 与 tracing span 一致；耗时、吞吐和资源指标继续由 OpenTelemetry SDK 导出。

数据库按内容配置哈希和排序后的源指纹区分上下文；改变 workers 等执行参数可复用同一上下文，改变内容策略或输入会保留旧记录并建立新上下文。候选、空间单元、任务记录和 split 不允许在同一上下文中被悄悄改写。阶段导入使用事务、外键检查和有界逐行读取；失败回滚整个阶段快照。schema v1 可事务升级至 v2，保留已有记录；未知版本或其他应用标识拒绝打开，不覆盖已有数据库。

`scan`/`plan` 导入冻结候选和任务；每次 `extract` 在 `task_runs` 中登记本次计划，`task_attempts` 保留尝试序号、结果及错误。状态经历 PLANNED → RUNNING → COMPLETED/FAILED/SKIPPED，重试从 FAILED 再进入 RUNNING；nodata 过滤记为 SKIPPED，Manifest 保留 REJECTED_IMAGE_NODATA 拒绝原因。新工作目录仅有冻结计划时也记录完整任务执行历史，不补造扫描记录；已有全量 extraction_tasks 同步当前执行状态，冻结任务内容与 split 不改写。线程共享串行状态写入连接，事务锁不覆盖像素读写；提取预算另预留两份 SQLite page cache，共 4 MiB。

阶段文件发布与数据库提交尚非一个原子操作。正常提取失败先等待 workers 退出并清理临时数据集，再将已删除输出对应的完成或活跃任务标为 FAILED；跳过项与尚未开始项保留状态。CLI 获取工作目录和输出锁后修复崩溃遗留 RUNNING，并通过文件读回复核处理文件/数据库提交错位。配置解析或数据库打开失败只通过 tracing 报告，因为运行记录尚未建立。

库调用不自动持久化；嵌入方可显式使用 `state_store::StateStore`。验收证据和限制见 [P3.1 记录](docs/p3.1-validation.md)、[P3.2 记录](docs/p3.2-validation.md) 与 [P3.3 记录](docs/p3.3-validation.md)。

压力工具新增 SDK 工作量/阶段时长推导的 scan/extract 速率、解码后 RasterIO 读写 MiB/s、拒绝及 GDAL 读取错误计数，进程 CPU/RSS 仍使用 GNU time。解码后字节包括重复校验读取和 dtype 转换，不能当作设备带宽；受控准入利用率包含 queued/executing/completed-but-uncollected 工作，不是独立 FIFO 长度。增强速率目前为 null。合成实测见 [P3.4 证据](docs/evidence/p3.4-synthetic-benchmark.json)。

## 断点恢复

进程被杀或意外退出后，重新执行同一配置的 `extract`，或重新执行 `run`。CLI 使用输出旁的 `.NAME.extract-context.json` 登记恢复来源，产物写入固定 `.NAME.extract-checkpoint`；工作目录 `.uhr.lock` 和输出旁 `.NAME.uhr.lock` 防止并发改写，锁文件保留且进程退出后由 OS 释放锁。

恢复先核对配置、源指纹和冻结计划，逐对读取已写 patch 的像素、波段/dtype、地理参考与 mask；有效文件不重写，半写、缺失和损坏项重做，Manifest 和统计按计划重建。既有正式输出也必须有匹配登记才可复核，复核期间会暂时移入 checkpoint。来源变化、无登记输出、冲突目录或 symlink 会被拒绝，不自动接管旧版数据集。正常失败仍清理本次 checkpoint，进程中断才保留；`run.json` 不保存复用计数，该计数由 SDK 的 `uhr.patch.reused` 导出。

源指纹默认采用 metadata，可选 checksum 模式完整校验源字节；没有电源故障或文件系统损坏验收。库 `extract(config)` 保持无状态执行；显式使用 `extract_with_state` 的嵌入方须在状态修复、任务登记与提取全过程持有 `recovery::ProcessLock` 的工作及输出锁。

## 日志

Rust 日志和全部命令结果统一使用 `tracing`，CLI 初始化 `tracing-subscriber` 内置文本格式化器，默认 INFO 并输出到 stderr。配置哈希、计数、输出路径和 `stats` 的紧凑 JSON 都作为事件字段记录，流水线命令不直接向 stdout 打印。帮助、版本及参数错误由 Clap 处理，不启动流水线日志。

使用 `RUST_LOG` 调整过滤，支持 INFO/WARN/ERROR/DEBUG，也可关闭日志或按模块过滤；高于 INFO 的过滤级别会隐藏成功命令的结果摘要：

```sh
RUST_LOG=debug cargo run --locked -- run --config path/to/config.toml
RUST_LOG=uhr_preprocessor=error cargo run --locked -- validate-base --config path/to/config.toml
RUST_LOG=off cargo run --locked -- stats --config path/to/config.toml
```

无效过滤表达式产生 `LOG_FILTER_INVALID` WARN 并回退到 INFO。非终端输出关闭 ANSI 颜色。每次 CLI 执行具有独立的 `run_id`，主线程标识为 `worker_id="main"`；提取线程继承运行和阶段 span，附加从 0 开始的数值 `worker_id`。嵌套 span 携带 `stage` 及适用的 `scene_id`、`patch_id`，失败事件携带 `error_code` 和错误信息。WARN/ERROR 过滤下仍保留这些上下文。

阶段记录开始、完成、耗时和汇总；扫描、规划、提取和验证按每 1024 条记录报告进度，扫描另有场景结束进度。成功 patch 的细节只在 DEBUG 输出。日志级别不参与配置哈希，不改变数据结果。库本身不安装全局 subscriber，嵌入使用时由调用方提供 subscriber 和运行 span。

## 运行遥测

配置 OTLP endpoint 后，`tracing-opentelemetry` 将 span 和指标事件交给 OpenTelemetry SDK，通过 OTLP/HTTP protobuf 导出。未配置 endpoint 时保留本地日志，不连接默认 Collector。示例：

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
  cargo run --locked -- run --config path/to/config.toml
```

也支持分别设置 `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` 和 `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`；信号专用 endpoint 应使用完整的 `/v1/traces` 或 `/v1/metrics` 地址。服务标识为 `uhr-preprocessor`，资源属性包含软件版本。`OTEL_SDK_DISABLED=true` 关闭遥测，`OTEL_TRACES_EXPORTER=none` 或 `OTEL_METRICS_EXPORTER=none` 可关闭单个信号。

SDK 自动聚合 `uhr.commands`、`uhr.stages` counter 和 `uhr.command.duration_seconds`、`uhr.stage.duration_seconds` histogram，指标属性使用命令/阶段及成功或失败状态。span 保留开始/结束时间和父子关系。`RUST_LOG` 只过滤终端日志，独立的 metrics 事件不混入 stdout/stderr，也不把逐 patch ID 作为指标标签。

提取另外导出 `uhr.pipeline.inflight_bytes`、`uhr.pipeline.outstanding_chunks` gauge，以及 `uhr.pipeline.admitted_bytes`、`uhr.pipeline.admitted_chunks`、`uhr.pipeline.wait_seconds` histogram。等待指标用 `queue=task/write/collect` 区分派发、结果发送与顺序收集；字节值表示准入估算，不能用作 RSS。SDK 负责聚合，退出前的占用 gauge 归零，histogram 保留运行期间采样的最大值。

命令成功或失败后都会关闭运行 span 并 flush/shutdown SDK；导出失败记录诊断信息，保持原有业务退出码。运行指标不再回写 `run.json`。OpenTelemetry SDK 不会自动采集峰值 RSS；独立压力工具通过 GNU time 采集进程资源，同时接收 SDK 指标，真实大图提取验收仍待完成。

## 压力验证

Linux 环境需 GNU time。工具只在新报告目录中创建计划子集和测试输出，校验与跨 worker 摘要比对通过后删除自己的测试输出；配置的原始输入和完整基础计划保留。`--prepare` 测量包含标签标准化的全量扫描以及规划；省略时使用已冻结的基础计划。

```sh
cargo build --release --locked --bins --examples
target/release/examples/profile_labels --labels-dir path/to/labels --report colors.json
target/release/examples/pressure --config path/to/config.toml \
  --report-dir path/to/new-report --prepare \
  --workers 1,2,4 --task-counts 64,256,1024 \
  --rss-tolerance-mb 64 --rss-growth-tolerance-mb 64
```

颜色清单逐行读取 PNG 的 RGB 三通道并忽略 alpha，颜色记录使用三元素 `rgb` 数组及像素数；默认全量扫描，`--max-rows` 非零生成明确标记为 partial 的清单，目前此清单工具仅支持非交错 PNG。`examples/gfice-pressure.toml` 是单组 striped 场景的工程配置模板（颜色表来自已完整盘点的两个场景），使用中性色名、全部类别有效、min_valid_ratio=0、max_nodata_ratio=1；它不提供业务类别语义或生产阈值。模板指向的临时输入目录已按用户要求清理，后续测试需提供已校验的完整 Image/Label 配对并调整路径；目前没有后台复制或自动压力任务。

压力工具在每个已占用 split 内均匀选取确定性任务，排除行记录为 `BENCHMARK_NOT_SELECTED`，保留空间分配、源指纹和新的内容哈希；`--task-counts 0` 执行完整计划。报告 `pressure.json` 和原始 OTLP protobuf 包含 SDK 阶段时长、吞吐、准入/队列/Manifest 采样峰值和退出 gauge，以及 GNU time 的 RSS、CPU、I/O block 计数。字节容量与行数上限由 SDK gauge 导出，不手工聚合进 `run.json`。报告还记录原始 TIFF 的 block/压缩/波段、符号链接解析后的存储挂载、硬件、全量/实际任务数、业务统计及逐文件内容摘要（排除执行来源 `run.json`）。输出 MB/s 是逻辑交付量，不是物理设备吞吐；I/O block 计数不能证明设备带宽。

验收要求：各 workers 输出相同并通过独立校验；SDK 受控峰值不超容量且退出归零；提取与校验 RSS 不超过配置预算加预声明容差；固定 workers 的提取 RSS 从最小到最大任务规模的增长不超预声明容差。子集测试不能替代 37 场景全量、生产类别/阈值、配准和存储压力验收。当前证据与剩余 TODO 见 [P2.4 记录](docs/p2.4-validation.md)。

## 许可证

本项目采用 **GNU General Public License v3.0 or later**，SPDX 标识为 `GPL-3.0-or-later`。

您可以依照自由软件基金会发布的 GNU GPL 第 3 版，或您选择的任何后续版本的条款，重新分发和修改本项目。本项目不提供任何担保。完整条款见 [LICENSE](LICENSE)。

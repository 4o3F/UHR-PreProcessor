# UHR-PreProcessor

面向超大遥感语义分割数据集的离线预处理工具，计划使用 Rust 与 GDAL 实现。

工具将多光谱 GeoTIFF 与对应的 RGB PNG 标签转换为可追溯的训练数据集：先分析标签、规划空间划分和隔离带，再按窗口提取影像，保留原始波段、数据类型、像素值和地理参考，最后独立验证空间泄露与输出完整性。

## 当前状态

已完成 P1.1～P1.7 的合成数据闭环：配置、元数据发现、流式标签转换、候选扫描、确定性空间 split/guard、串行窗口提取、Parquet Manifest 与独立验证。真实大图、业务阈值和并行/恢复/增强验收仍未完成。

- [产品需求：PRD Draft v1.1](docs/PRD%20v1.md)
- [实施计划与阶段验收](docs/implementation-plan.md)

按 PRD 第 52 节依次推进：正确性闭环、并行引擎、运行可靠性、训练集增强与高级规划。下一步是 **Phase 2：并行引擎**；进入前须按 [AGENTS.md](AGENTS.md) 说明每个子步骤的计划与目标。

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

将真实 TIFF 与 RGB8 PNG 放入配置指定的目录后，运行：

```sh
cargo run --locked -- discover --config path/to/config.toml
```

命令只读栅格元数据，并将排序后的场景目录写入工作目录的 `scenes.json`。它核对影像和标签尺寸、地理变换及 CRS，并报告波段 dtype、nodata、块大小、压缩方式和重叠分组。默认要求所有影像使用同一米制投影 CRS；若输入包含经纬度或多个 CRS，在 `[spatial]` 中指定例如 `planning_crs = "EPSG:32633"` 的适用米制投影。工具只转换用于规划的 footprint，不重采样源影像；超出所选投影适用范围的数据会失败。

标签标准化命令：

```sh
cargo run --locked -- prepare-labels --config path/to/config.toml
```

它将 RGB8 PNG 精确映射为 `.work/labels/*.class.tif`，按 class ID 上限选择 UInt8/UInt16，继承 TIFF 的地理参考。普通和 Adam7 交错 PNG 都按行处理；未知颜色或损坏文件会失败，不发布可复用的新缓存。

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

规划完成后执行串行提取：

```sh
cargo run --locked -- extract --config path/to/config.toml
```

命令先核对计划哈希与源指纹，再按窗口生成 `output.root` 下的 train/val/test GeoTIFF 和 `metadata/manifest.parquet`、`dataset.json`、`classes.json`、`split.json`、`stats.json`、`run.json`。Image nodata 比例超阈值的任务在 Manifest 中保留 split、状态与原因，输出路径为空。Manifest 的 `class_histogram` 为 JSON 数组字符串；增强字段为空。正式输出目录必须尚不存在，提取失败不会发布整套数据。当前无恢复功能；单独执行 `extract` 后应运行 `validate-base`。

串行数据集的独立校验与一键执行：

```sh
cargo run --locked -- validate-base --config path/to/config.toml
cargo run --locked -- stats --config path/to/config.toml
cargo run --locked -- run --config path/to/config.toml
```

`validate-base` 从正式输出重新读取 Manifest 与 Image/Label，逐窗口核对源像素、class histogram、GeoTransform/CRS、nodata/mask 和输出文件集合，再对不同 split 的实际 footprint 执行相交与 guard 检查。`validate` 在当前仅支持 `augmentation.mode=none` 的基础模式中执行同一校验；`stats` 先校验再通过 tracing 报告统计，机器读取使用 `metadata/stats.json`。`run` 串起全流水线，运行指标通过 OpenTelemetry 与 tracing 记录；`run.json` 保留软件版本、配置哈希和计划来源，tracing INFO 事件报告验证计数和数据集路径。当前空间校验最多支持 250,000 个交付 patch，超出时明确失败。

## 日志

Rust 日志和全部命令结果统一使用 `tracing`，CLI 初始化 `tracing-subscriber` 内置文本格式化器，默认 INFO 并输出到 stderr。配置哈希、计数、输出路径和 `stats` 的紧凑 JSON 都作为事件字段记录，流水线命令不直接向 stdout 打印。帮助、版本及参数错误由 Clap 处理，不启动流水线日志。

使用 `RUST_LOG` 调整过滤，支持 INFO/WARN/ERROR/DEBUG，也可关闭日志或按模块过滤；高于 INFO 的过滤级别会隐藏成功命令的结果摘要：

```sh
RUST_LOG=debug cargo run --locked -- run --config path/to/config.toml
RUST_LOG=uhr_preprocessor=error cargo run --locked -- validate-base --config path/to/config.toml
RUST_LOG=off cargo run --locked -- stats --config path/to/config.toml
```

无效过滤表达式产生 `LOG_FILTER_INVALID` WARN 并回退到 INFO。非终端输出关闭 ANSI 颜色。每次 CLI 执行具有独立的 `run_id`，当前串行执行标识为 `worker_id="main"`；嵌套 span 携带 `stage` 及适用的 `scene_id`、`patch_id`，失败事件携带 `error_code` 和错误信息。WARN/ERROR 过滤下仍保留这些上下文。

阶段记录开始、完成、耗时和汇总；扫描、规划、提取和验证按每 1024 条记录报告进度，扫描另有场景结束进度。成功 patch 的细节只在 DEBUG 输出。日志级别不参与配置哈希，不改变数据结果。库本身不安装全局 subscriber，嵌入使用时由调用方提供 subscriber 和运行 span。

## 运行遥测

配置 OTLP endpoint 后，`tracing-opentelemetry` 将 span 和指标事件交给 OpenTelemetry SDK，通过 OTLP/HTTP protobuf 导出。未配置 endpoint 时保留本地日志，不连接默认 Collector。示例：

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
  cargo run --locked -- run --config path/to/config.toml
```

也支持分别设置 `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` 和 `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`；信号专用 endpoint 应使用完整的 `/v1/traces` 或 `/v1/metrics` 地址。服务标识为 `uhr-preprocessor`，资源属性包含软件版本。`OTEL_SDK_DISABLED=true` 关闭遥测，`OTEL_TRACES_EXPORTER=none` 或 `OTEL_METRICS_EXPORTER=none` 可关闭单个信号。

SDK 自动聚合 `uhr.commands`、`uhr.stages` counter 和 `uhr.command.duration_seconds`、`uhr.stage.duration_seconds` histogram，指标属性使用命令/阶段及成功或失败状态。span 保留开始/结束时间和父子关系。`RUST_LOG` 只过滤终端日志，独立的 metrics 事件不混入 stdout/stderr，也不把逐 patch ID 作为指标标签。

命令成功或失败后都会关闭运行 span 并 flush/shutdown SDK；导出失败记录诊断信息，保持原有业务退出码。运行指标不再回写 `run.json`。OpenTelemetry SDK 不会自动采集峰值 RSS；进程资源接收器/基准工具的接入及真实大图内存验收仍为 TODO。

## 许可证

本项目采用 **GNU General Public License v3.0 or later**，SPDX 标识为 `GPL-3.0-or-later`。

您可以依照自由软件基金会发布的 GNU GPL 第 3 版，或您选择的任何后续版本的条款，重新分发和修改本项目。本项目不提供任何担保。完整条款见 [LICENSE](LICENSE)。

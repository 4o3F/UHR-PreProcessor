# UHR-PreProcessor 分阶段实施计划

日期：2026-09-29  
依据：[PRD Draft v1.1](PRD%20v1.md)，重点对应第 48、49、52、54 节。  
状态：P1.1～P1.7 的合成数据正确性闭环及 P2.1～P2.3 并行执行/预算/受控汇总已实现；P2.4 工具、真实标签和完整扫描/规划已实施，恢复 G: 测试后单组 tiled 的九组真实提取/Validator/压力对照通过，striped、全量和正式业务参数仍待验收。P3.1～P3.5 的状态/恢复、dry-run/计划统计与严格源指纹已通过受控回归、本地压力及扩大的进程终止矩阵；当前 G:/F: 原始路径不可见，真实恢复与 checksum/统计压力仍 TODO，Phase 3 出口未全部通过。后续功能步骤为 P4.1 增强规划；Phase 1 完整真实业务验收仍待进行。

## 1. 已确认范围与仓库现状

- 项目起点仅有实施准备和分阶段计划；功能实现从 P1.1 开始。
- 项目许可证为 `GPL-3.0-or-later`；根目录保存完整 GPL v3 许可证，README 明确后续版本选项。
- 保留原始 PRD，本文记录实施顺序、建议细化和验收要求，不替代需求正文。
- 仓库初始仅有 `docs/PRD v1.md`，尚无源码、Cargo 配置、测试或 CI，Git 尚无提交。
- 本机已核验：Ubuntu 24.04.4、Rust/Cargo 1.98.1、`pkg-config` 可用；未发现 `gdal-config`，`pkg-config` 无法发现 GDAL、PROJ、GEOS 开发配置。
- 尚未提供真实数据样例、类别映射或业务阈值。这不阻碍合成 fixture 开发，但真实数据验收需要这些输入。

训练统计补充：已实现仅基于成功交付 Train 基础切片的逐波段 mean/std/min/max、有效像素类别频数、显式共享波段布局、固定顺序汇总与恢复重建，以及独立输出复算。默认只提供每场景统计，不猜测跨场景波段语义；真实规模和部署验收仍为 TODO。详见 [训练统计与验证记录](training-statistics.md)。

后文技术细化是实施建议；若实现探针或真实数据表明需要调整，应记录原因和验收影响。不得通过默认放宽空间安全或像素保真要求来绕过问题。

## 2. 全阶段约束

1. Planner 只决定候选、split 和接受范围，不读取 Image 像素；Extractor 只执行已冻结的计划，不重算 split。发现阶段可以读取 Image 元数据。
2. RGB 必须精确映射，未知颜色报错；非 valid class 仍保留在 Label 和完整 histogram 中。
3. 基础 Image 不归一化、不重采样、不改变 bands、dtype、像素值；Label cache 和基础 patch 继承正确的 GeoTransform/CRS。
4. split 按空间单元或场景组分配，不允许 patch 随机划分或棋盘式 hash split。
5. 用完整 footprint 判断 safe-region 包含关系；跨文件场景同样参与空间泄露检查。
6. 从 Phase 1 起按行、window、block 或固定批次处理；禁止先收集整图像素或全部 patch buffers。Phase 2 增加的是并行预算控制。
7. ID、配置哈希、计划顺序和 Manifest 不依赖扫描顺序、线程完成顺序或时间。运行指标由 OpenTelemetry + tracing 记录和导出；`run.json` 保存软件版本、配置哈希和计划来源，不手工回写耗时/RSS。
8. Validator 重新打开实际输出，独立检查配对、空间元数据和跨 split 距离；违规必须返回非零退出码。
9. 增强默认关闭，只能在基础数据验证通过后作用于 Train，保留真实来源范围和 lineage。

## 3. 阶段划分

| 阶段 | 可交付结果 | 主要验收 | 状态 |
|---|---|---|---|
| Phase 1 — Correctness First | 串行完整流水线、不可变提取计划、GeoTIFF 输出、Parquet Manifest、独立校验 | AC-01～10、13～16；AC-11 的串行基线 | 合成数据闭环通过；真实数据待验收 |
| Phase 2 — Parallel Engine | 有限队列、worker 独立句柄、局部性调度、内存预算 | AC-10、11；并行与串行结果一致 | P2.1～P2.3 合成验证通过；P2.4 单组 G: tiled 九组对照通过，其余阶段出口 TODO |
| Phase 3 — Operational Reliability | SQLite 状态、恢复、重试、完整统计、dry-run、benchmark | AC-12；故障注入和输入变更检查 | P3.1～P3.5 受控验证通过；真实规模恢复、资源与 checksum/统计压力 TODO |
| Phase 4 — Augmentation & Advanced Dataset Planning | Train-only 增强、来源校验、增强限额、改进空间规划 | AC-17～21；回归 AC-01～16 | 未开始 |

每个子步骤应交付可验证的行为和必要测试。完成一个阶段后，记录测试证据、限制和下一阶段入口；尚未通过的要求保留 TODO，不能记为完成。

**Phase 1 完成仅代表串行正确性闭环。** PRD 第 54 节的第一版完成定义还包含并行、恢复、增强和大图压力测试，必须全部落实后才能宣布第一版可用于真实数据集。

## 4. Phase 1 — Correctness First

### P1.1 工程基础与配置契约

- 建立单个 Cargo package，采用 `lib.rs` + CLI binary；按实际职责增加模块，不预建多 crate workspace 或空接口层。
- 配置采用 TOML，建立有类型的配置解析与校验、错误分类；CLI 统一使用 Clap，日志与命令结果统一使用 `tracing`，CLI 初始化 `tracing-subscriber` 内置格式化器并输出到 stderr。流水线命令不直接打印到 stdout，完整统计由 `metadata/stats.json` 提供。支持 `RUST_LOG` 过滤，日志配置不参与数据配置哈希。Cargo 声明 `license = "GPL-3.0-or-later"`，锁定依赖并纳入 `Cargo.lock`。
- 从 P1.1 建立运行/阶段 span，随流水线实现增加 scene/patch span、稳定错误码、阶段耗时和汇总。WARN/ERROR 过滤下仍保留失败上下文；成功 patch 细节仅用 DEBUG，INFO 进度按固定批次汇报，避免日志量随成功 patch 数量逐条增长。
- 运行指标通过 `tracing-opentelemetry` 的 MetricsLayer 与 OpenTelemetry SDK 聚合；配置 endpoint 后导出 OTLP/HTTP traces 和 metrics。成功/失败退出前关闭运行 span 并 flush，终端日志过滤与遥测独立。遥测故障不改变业务结果，进程资源采集和压力基准另外验收。
- 默认 patch/stride 为 `512 × 512`，Spatial Unit 为 `4096 × 4096`，split 为 `80/10/10`，edge policy 统一为 `discard_partial`，增强为 `none`。
- `valid_classes`、`min_valid_ratio`、带单位的 guard distance、`max_nodata_ratio` 必须显式填写；示例只能使用清楚标注的 fixture 参数。
- 验证 class ID 连续且从 0 开始、RGB 不冲突、valid classes 可解析、比例有限且合法、尺寸非零、乘积不溢出、split 比例和为 1。未知配置项与尚不支持的模式直接报错。
- 定义配置相对路径的基准为配置文件目录；检查输入、输出、工作目录不发生危险重叠。
- 定义稳定序列化、`config_hash` 和快速 source fingerprint（path/size/mtime，同时覆盖 Image/Label）；类别映射、空间策略和 nodata 策略都参与内容哈希。
- 规划命令名为 `uhr-preprocessor`；随实现增加子命令，不暴露只返回成功的占位命令。
- 建立 CI 基础检查：格式、Clippy、单元测试；首次依赖安装时核验实际 Rust/GDAL 版本兼容性和依赖许可证。

验收：有效 fixture 配置可解析；缺少业务阈值、重复颜色、非法比例、未知键均失败；等价配置的哈希稳定，影响内容的配置变化会改变哈希。

### P1.2 Discovery 与空间模型

- 实现 `discover`：按稳定排序的 basename 配对 `.tif/.tiff` 与 `.png`；缺配对、重复 stem、空数据集明确失败。
- 只读取元数据，保存尺寸、波段、各波段 dtype/nodata、block organization、压缩、GeoTransform、CRS、源指纹。
- 检查 TIFF/PNG shape、有效且可逆的仿射变换；报告 striped TIFF，不能静默推断缺失地理参考。
- 用窗口四角计算仿射 footprint，支持旋转/倾斜项；bbox 用于索引筛选，最终几何判断使用 polygon。
- 建立场景间 overlap 检测；统一距离计算坐标和单位，记录原始 CRS 与规划坐标系。无法可靠比较空间关系时明确失败。
- 增加可重复生成的小型多波段、带地理参考 fixture，不提交真实大图。

验收：AC-01；相同输入打乱文件发现顺序后，Scene ID、元数据记录和空间关系一致；包含尺寸错配、缺失变换、重复 stem、旋转变换和跨文件重叠的负例。

### P1.3 流式 Label Canonicalization

- 实现 `prepare-labels`：顺序解码 RGB PNG，精确查表，分块写单通道 tiled GeoTIFF；按最大 class ID 选择 UInt8 或 UInt16。
- GeoTransform/CRS 从 Image 继承；使用无损压缩，不删除非 valid class。
- 未知颜色报告 scene、RGB 和计数，转换失败不发布可复用缓存；错误计数也须控制内存。
- 缓存复用至少检查源指纹、class mapping、shape 和地理参考，不能仅检查路径存在。
- 验证 PNG 行解码、interlace 和色彩处理方式，禁止颜色管理或隐式类型转换改变 RGB 查表值。

验收：AC-02、03；逐像素核对 class-index，覆盖 UInt8/UInt16、未知颜色、损坏 PNG 和缓存失效。观察内存不出现完整 RGB 图像 buffer。

### P1.4 Candidate Scan 与 Spatial Unit

- 实现 `scan`：按固定网格生成完整窗口，舍弃 partial edge，只读取 canonical Label。
- 计算 `valid_pixel_count`、完整 histogram 和 `valid_ratio`，以 `>= min_valid_ratio` 接受候选；保存稳定 ID 与拒绝原因。
- 建立唯一 Spatial Unit 归属、polygon 和聚合统计；初始网格约束见第 8 节。
- Candidate 和扫描结果按固定批次落盘，Planner 流式读取并聚合；不把全部 candidate 装入 `Vec` 后才继续。

验收：AC-04～06、10；人工可计算 fixture 覆盖阈值等号、全 valid、全非 valid、非整除边缘；监测 scan 没有 Image RasterIO。

### P1.5 Deterministic Split、Guard 与 Extraction Plan

- 实现 `plan`；优先交付默认 `spatial_unit` 模式，其他模式在实际实现前必须明确拒绝。
- 初始规划采用连续条带/连续网格区域的确定性分配，按 accepted candidate count 接近比例；seed 仅影响明确的方向/顺序选择和同分决策。禁止逐单元 hash 分配。
- 对重叠 Scene 连通分量采取保守的同 split 约束；附近但不相交的场景仍参加全局 guard 检查。Phase 4 再改进 grouping 与规划质量。
- 先冻结分配，再根据其他 split 的空间区域构造 safe regions；按完整 patch footprint 接受或拒绝，记录 guard/boundary 原因。
- 比例是目标而非保证；空间不足或 guard 导致目标 split 无可用 patch 时给出诊断，不能随机挪动 patch 来补足。
- 产出按 `scene_id/pixel_y/pixel_x` 排序的不可变 Extraction Plan，保存 schema/算法版本、配置哈希、源指纹与 split；后续阶段不得重新决定 split。

验收：AC-07～09；同一 fixture 连续运行 3 次，ID、split、拒绝原因及计划一致；验证跨场景重叠、近邻、旋转 footprint、guard 边界和空间不足的场景。

### P1.6 串行 Window Extraction 与 Manifest

- 实现 `extract`：逐 scene 复用 GDAL handle，依次读取计划内 Image/Label 的同一窗口；先检查计划对应的输入和配置。
- 按原 dtype 读写，不经统一浮点 buffer 转换；保留 bands、band order、像素、CRS、nodata 和带 offset 的 GeoTransform。
- 计算 Image nodata ratio，超阈值拒绝；不改变任务原有 split。
- 使用临时文件写入并重新打开验证，配对都通过才标记完整；失败不发布成功标志。Phase 1 不提供 resume，不覆盖已有正式数据集。
- 固定批次写出 `manifest.parquet`，同时提供 `dataset.json`、`classes.json`、`split.json`、基础 `stats.json` 与运行信息。
- Manifest 包含 PRD 第 26 节字段和稳定状态/拒绝原因；基础样本 `synthetic=false`，增强字段为空；拒绝样本没有输出路径，不计入交付 patch 数。

验收：AC-13～15；至少覆盖 UInt8、UInt16、Int16、UInt32、Float32、多波段、不同 block 布局和 nodata。逐像素对照源窗口，重新读取 Parquet 检查 schema、行数、引用和顺序。

### P1.7 独立 Validator 与串行闭环

- 实现 `validate-base`：重新打开实际输出，检查存在性、shape、bands、dtype、合法 class ID、Image/Label 对齐及空间元数据。
- 从实际输出恢复基础 footprint，核对 Manifest/Plan，检测漏项、重复 ID、错误 split 和未登记文件；不能只验证计划副本。
- 在全数据集范围检查 Train/Val/Test 的 polygon intersection 和最小距离，不能按 scene 分开验证；大规模检查采用空间索引/分区策略。
- 增加基础模式的 `validate`、`stats`、`run`，串起 `discover → prepare-labels → scan → plan → extract → validate-base → validate`。Phase 1 仅允许 `augmentation.mode=none`。
- 制作至少 `2048 × 2048` 的可重复 fixture，并使用较小 Spatial Unit 测到三个 split；另有 fixture 验证默认 `4096 × 4096` 网格。不能用只有一个单元的 fixture 声称验证了三路 split。

阶段出口：AC-01～10、13～16 全部通过；包括输出被篡改、漏写、近邻和跨文件重叠的违规 fixture，CLI 必须非零退出。记录串行耗时和峰值 RSS，作为下一阶段对照，不宣称已完成并行预算或恢复验收。

## 5. Phase 2 — Parallel Engine

- P2.1：按 scene 和连续空间块形成任务，worker 各自打开 Dataset，GDAL 内层线程设为 1；Extractor 继续消费相同计划。
- P2.2：引入 bounded task/write queue 和背压；按 patch 大小、bands、dtype、解码/编码 buffer 权重控制 in-flight 工作量；计算 GDAL cache 与 writer 的占用。
- P2.3：Manifest 由受控汇总端按稳定顺序写出，避免完成顺序改变记录内容，避免为了排序无限保留结果。
- P2.4：在固定输入上比较 1/2/N workers 的记录、split、像素与元数据；对扩大的候选规模记录 RSS、吞吐和队列占用，分别测试 tiled/striped 输入。

阶段出口：AC-10、11；已声明预算及容差范围内的压力测试通过，内存不随 patch 数量持续增长；并行结果通过 Phase 1 全量正确性回归。性能记录注明硬件、存储、压缩和波段条件，不设脱离环境的绝对吞吐承诺。

## 6. Phase 3 — Operational Reliability

- P3.1：增加 SQLite schema/version 和阶段产物引用，持久化 scene、cache、candidate、assignment、task、run、error；数据库不存像素。
- P3.2：实现 `PLANNED/RUNNING/COMPLETED/FAILED/SKIPPED` 状态转换、有限重试和默认非零失败退出码；区分 dataset fatal error 与 patch I/O error。
- P3.3：恢复前验证 config hash/source fingerprint，复核已完成输出。处理文件对只写完一半、文件已提交但数据库未提交、崩溃遗留 RUNNING 等窗口；保持原 split。
- P3.4：实现 `dry-run`，止于 Dataset Plan，不写 Image patches；补齐类别分布、拒绝统计、预计磁盘占用及 benchmark 指标。严格文件 checksum 作为可选指纹模式。
- P3.5：强制中断再恢复，确认有效完成项不重写、损坏项重做、未完成项继续；配置或源变化不得复用不匹配状态。

阶段出口：AC-12；在不同故障位置的恢复结果与不中断运行一致；完整统计、dry-run、错误诊断可核对；回归前两阶段的确定性和内存约束。增强尚未完成时，仍不宣称满足完整第一版 DoD。

## 7. Phase 4 — Augmentation & Advanced Dataset Planning

- P4.1：先建立 deterministic augmentation plan、稳定参数生成、parent/source lineage、单 parent 数量和总膨胀上限；`none/offline/hybrid` 语义落地。
- P4.2：依次实现 flip/直角旋转、任意角旋转/affine、source-window/FOV scale；Image/Label 共用几何参数，Label 只做 nearest-neighbor。
- P4.3：扩大源窗口必须全部位于 Train safe region；spectral gain/offset、noise 等只作用于 Image，参数显式配置，整数输出明确 clip/cast。
- P4.4：synthetic patch 不写误导性地理参考；最终 Validator 依据全部 source footprints 与 parent lineage 校验空间安全；恢复、状态和统计覆盖增强任务。
- P4.5：在已有安全约束上增加 class-balanced split、改进 scene grouping 和 region growing，再实现 scene/region 模式。每次优化都回归 leakage 和 determinism。
- k-fold、rare-class strategy 单独评估；CutMix/ClassMix 依 PRD 属于后续可选扩展，不阻塞第 54 节列出的第一版交付。

阶段出口：AC-17～21；启用增强前后 Val/Test 的集合与像素不变，固定 seed 下参数一致，越界来源被拒绝，损坏 lineage 必须校验失败。全流水线通过 integration/stress test 后逐项核验 PRD 第 54 节。

## 8. 实现前需明确的语义

这些是 PRD 尚未完全定义的实现契约。下列建议将在对应子步骤通过设计和 fixture 固定；涉及真实数据的值由数据集负责人提供。

| 事项 | 建议处理 | 最迟落实 |
|---|---|---|
| 距离单位与 CRS | `guard_distance` 显式带单位；相同投影 CRS 也核对轴单位。经纬度或不同 CRS 使用适合数据范围的公共距离坐标系，仅转换几何，不重采样栅格；无法确定时要求指定规划 CRS。无 CRS 仅考虑显式单 scene 像素模式，多 scene 不猜测关系 | P1.2 |
| 非线性 CRS 变换 | 仿射 footprint 用四角；跨 CRS 变换可能使边弯曲，应细分边界并验证误差。选定空间容差，不能仅转换 bbox 两角 | P1.2 |
| PNG 输入变体 | 默认契约为精确 RGB8；interlaced RGB 需验证按 pass/行写入受限缓存。RGBA、palette、16-bit 等要么明确定义无损转换，要么在预检中拒绝，不能静默扔掉 alpha 或截位 | P1.3 |
| 单元与窗口归属 | 初始版本建议只开放非重叠网格，Spatial Unit 尺寸为 patch 尺寸整数倍且共享原点；不支持的 stride 明确报错。以后开放 overlap 前增加跨单元完整 footprint 测试 | P1.4 |
| 基础 scene grouping | Phase 1 检测真实 overlap 并施加保守同 split 约束；复杂距离聚类延后。不能以 grouping 尚未实现为由跳过跨文件校验 | P1.5 |
| Guard 的几何定义 | 建议从本 split 区域中减去其他 split 区域按完整 guard distance 的 buffer，再验证完整 footprint。该保守方案可能多丢样本，应报告丢弃量；最终仍独立检查距离 | P1.5 |
| 边界接触和容差 | 明确 `guard=0` 时接触是否算 intersection；保守方案按 PRD“不得相交”拒绝接触。浮点容差采用固定单位，不允许容差吞掉一个像素的越界 | P1.5 |
| 样本不足 | 比例是软目标，正比例 split 没有可用 patch 时建议失败并报告原因；不静默放宽 guard | P1.5 |
| Nodata 多波段语义 | 建议任一所需波段 nodata 即视该像素无效；明确各 band nodata、NaN 与 GDAL mask 的合并规则，保留合法的零值；策略进入配置哈希 | P1.6 |
| Manifest 中拒绝记录 | 建议增加 `status/rejection_reason`，未接受任务的输出路径可空；训练消费者只读取 COMPLETED。这样符合 PRD 第 18 节的 nodata 原因记录要求；schema 在 P1.6 固定 | P1.6 |
| 确定性的比较范围 | 计划和 Manifest 记录、顺序、ID、像素、元数据完全一致；编码格式/库版本纳入运行信息。若要求跨版本 Parquet/TIFF 字节相同，另行固定编码器，不用逻辑一致冒充字节一致 | P1.7 |
| 业务输入 | 提供 class mapping、valid classes、min valid ratio、guard 值及单位、max nodata ratio、典型 TIFF/PNG 与存储条件 | 真实数据验收前 |

## 9. 存储与模块边界

初始采用单 package 内模块，按 P1.1～P1.7 逐步形成：

| 职责 | 模块方向 | 不应承担的工作 |
|---|---|---|
| 配置与命令入口 | `config`, `cli` | 隐式填充业务阈值 |
| 数据发现与标签准备 | `discovery`, `geospatial`, `label_codec`, `label_cache` | 自动 resize/warp 修补输入 |
| 数据集规划 | `candidate_scan`, `spatial_unit`, `split_planner`, `guard`, `extraction_plan` | Image 像素提取 |
| 栅格执行 | `raster_reader`, `raster_writer`, `executor` | 再决定 split |
| 交付与独立验证 | `manifest`, `statistics`, `validator` | 仅信任 Planner 结果 |
| 后续阶段能力 | `state_store`, `augmenter` | 提前引入未用的通用扩展框架 |

工作产物放在 `.work/`，正式交付按 PRD 第 24 节放在 `metadata/` 与 `train/val/test/{images,labels}/`。

Phase 1 的 candidate/plan/manifest 采用有 schema 版本的磁盘记录与固定批次写入；可以使用 Parquet 的分批读写，不以大内存 DataFrame 作为流水线前提。Spatial Unit 和几何索引的内存需计量，规模超过上限时分区/落盘或明确失败。Phase 3 再引入事务状态和恢复，不让早期临时存储变成第二套恢复数据库。

## 10. 环境准备与实现探针

进入 P1.1/P1.2 时先完成以下最小探针，再扩展完整实现：

1. 安装/确认 GDAL 开发库、头文件、工具和必要编译工具，确认 GTiff/PNG 驱动可用。当前环境尚未安装这些依赖，本轮未执行系统修改。
2. 建立锁定版本的 Rust `gdal` 最小程序，创建、写入、按 window 读取并重新打开多波段 GeoTIFF，验证 bands/dtype/GeoTransform/CRS。
3. 验证大 PNG 的行解码与 interlace 行为、有限内存转换，确认不会触发整图 buffer。
4. 验证 polygon intersection/distance、CRS 单位和坐标轴顺序；选定几何库前先用旋转/相邻/重叠 fixture 核验。GEOS 是否作为直接系统依赖待探针决定。
5. 验证分批 Parquet 写入/读回和稳定记录顺序；随后锁定 schema、工具链和 CI 环境。

官方资料核验：Rust [`gdal` 项目](https://github.com/georust/gdal#version-support)说明构建需要兼容的 GDAL 头文件与共享库，因此仅有 Cargo 不足以开始栅格集成测试。安装后再核对具体 crate/GDAL 版本组合。

GDAL 的 [PNG 驱动文档](https://gdal.org/en/stable/drivers/raster/png.html)说明 PNG 随机读取可能反复从头解压；Rust [`png::Reader`](https://docs.rs/png/latest/png/struct.Reader.html)提供行读取接口，而 `next_frame` 需要完整帧 buffer。因此 Label 准备优先验证顺序行解码，再转为 tiled cache。

## 11. 验收记录要求

每次阶段交付记录：实现范围、执行命令、fixture/真实输入、结果、峰值 RSS（涉及内存时）、未完成项。

- 静态检查：格式、Clippy、配置/schema 检查。
- 运行验收：真实 CLI 执行、输出重开、像素与空间关系比较、非零失败路径。
- 压力与真实数据验收：大于 `10000 × 20000` 的栅格、多个 scene、典型存储介质上的内存/吞吐/恢复测试；合成测试通过不能替代真实输入兼容性验证。

## 12. 阶段实施记录

### 2026-09-29：P1.1 工程基础与配置契约

- 已实现单个 Rust package、`lib.rs` 与 `uhr-preprocessor check-config` CLI；没有暴露未实现的流水线命令。
- TOML 配置对未知字段和未支持模式失败；业务阈值必填。路径以配置文件目录为基准，检查输入、工作和输出目录的重叠。类别映射、网格、split、guard、nodata 策略参与稳定内容哈希；Image 与 Label 的路径/大小/mtime 参与快速源指纹。
- 已提供仅供合成 fixture 使用的 `examples/fixture.toml`，以及格式、Clippy、测试 CI。`Cargo.lock` 已生成；本机通过 `cargo metadata --locked --offline` 查看直接和传递 Rust 依赖的许可证字段。
- 验证：`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings`、`cargo test --locked --offline` 均通过，4 个配置/指纹测试通过；`cargo run --locked --offline -- check-config --config examples/fixture.toml` 成功输出稳定哈希。
- 限制：`check-config` 只验证配置，不表示输入配对、栅格或空间关系已通过。当前主机缺少 `gdal-config`、GDAL/PROJ 开发库；P1.2 需先安装并核对 Rust GDAL crate 与系统版本、驱动和许可证。当前用户没有免密码 sudo；APT 模拟显示安装 GDAL 相关开发包需要新增约 105 个包，因此尚未修改系统环境。真实数据输入和业务阈值仍待提供，不阻碍合成 fixture 开发。
- TODO：P1.2～P1.7 以及 AC-01～16 的运行验收均未完成。Phase 1 不得标记完成。

### 2026-09-29：P1.2 依赖无关部分

- 已实现稳定的 TIFF/PNG basename 配对：忽略扩展名大小写，按 scene ID 排序；空输入、缺配对、重复 `.tif/.tiff` stem 会报错。暂未接入 CLI，因为 metadata 和空间检查尚未完成。
- 已实现从六参数 GeoTransform 与像素窗口计算四角 polygon/bbox，拒绝非有限或不可逆变换；在相同坐标系内用凸多边形分离轴检查重叠，边界接触计入相交。
- 验证：格式、Clippy、测试通过，共 9 个单元测试；覆盖稳定顺序、配对失败、旋转四角、bbox 相交但 polygon 不交、边界接触和无效变换。
- TODO：读取真实 TIFF/PNG 元数据、核对 shape 与 block/CRS、跨 CRS 转换和误差控制、完整 scene overlap/grouping、可重复栅格 fixture；这些是 P1.2 的验收条件，当前未完成 AC-01。

### 2026-09-29：P1.2 元数据发现与空间模型完成

- 本机 GDAL/PROJ 开发环境现已安装，`gdal-config --version` 与 `pkg-config --modversion gdal` 均返回 `3.8.4`；Rust `gdal 0.19.0` 已锁定并实际编译。CI 增加 GDAL 开发包安装。
- `discover --config` 只读取 TIFF 元数据和 PNG header，核对尺寸、RGB8、GeoTransform、CRS，记录各波段 dtype/nodata/block、压缩、源路径/大小/mtime/指纹与原始 footprint；工作目录原子发布 `scenes.json`。
- 默认要求同一米制投影 CRS；经纬度或不同 CRS 需显式指定米制 `spatial.planning_crs`。变换后边界先按边分 16 段，再按 1 cm 中点偏差阈值递归细分，超出误差或顶点上限时失败；规划 polygon 用于跨文件相交判断，连通重叠场景取得稳定 group ID。不将经纬度度数当作米。
- 验证：`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings`、`cargo test --locked --offline` 通过；14 个单元测试与 1 个 CLI 集成测试覆盖多波段、压缩瓦片、缺 CRS/变换、尺寸不符、不同 CRS、显式规划 CRS、重叠关系和失败时不发布新目录。相同输入的序列化目录可重复。
- 限制：真实业务数据尚未提供，AC-01 的运行证据来自合成 GeoTIFF/PNG。坐标变换采用 1 cm 边界近似，数据若跨越投影奇异区或超出所选规划 CRS 的适用范围将失败。后续 Guard/Validator 仍须对容差和安全距离独立验收；大规模场景几何索引尚未实现。

### 2026-09-29：P1.3 流式标签标准化完成

- `prepare-labels` 对 RGB8 PNG 精确查表，按 128 行的固定批次写入压缩 tiled 单波段 GeoTIFF；Adam7 交错 PNG 按 pass 行更新对应窗口，均不构造完整 RGB 帧。按最大 class ID 选择 UInt8/UInt16，所有类别原值保留。
- 缓存继承对应 Image 的 GeoTransform/CRS；复用检查配置哈希、Image/Label 快速源指纹、shape、dtype 和实际缓存地理参考。失败时不发布新的缓存 stamp，未知颜色报告 scene/RGB/计数，未知颜色表有 256 项上限。
- 验证：格式、Clippy、测试通过；14 个单元测试、5 个 CLI 集成测试覆盖像素精确值、UInt16、Adam7、损坏 PNG、未知颜色、缓存复用和源变更后重建。重新打开缓存核对像素、dtype、GeoTransform、CRS。
- 限制：严格内容 checksum 仍未实现，快速指纹无法检测路径、大小和 mtime 都不变的篡改。真实超大 PNG 的峰值 RSS 与吞吐尚未测量；P1.7 的压力验收仍需完成。

### 2026-09-29：P1.4 Candidate Scan 与 Spatial Unit 完成

- `scan` 复核标签缓存后，只按窗口读取 class-index Label；按非重叠网格生成完整 patch，舍弃 partial edge，计算完整 histogram、valid 像素数和 `>= min_valid_ratio` 状态。候选 ID 与单元 ID 基于 scene 和像素坐标稳定生成。
- 候选逐条写入 JSONL；单元按固定网格归属聚合 accepted 统计，最多允许 10 万个单元驻留，超过则明确失败。单元 footprint 保存原始与规划 CRS 几何。`scan.json` 保存 schema、配置/源指纹、计数和记录文件哈希；扫描前后核对源指纹。
- 验证：格式、Clippy、测试通过；CLI fixture 覆盖阈值等号、阈值上方全拒绝、全 valid、全非 valid、非整除边缘、完整 histogram、稳定输出和单元聚合。代码中 Image 仅在 discovery 读取元数据，candidate scan 的像素读取只针对 Label 缓存。
- 限制：大规模 scene/unit 空间索引和 RSS/吞吐压力测试仍在 P1.7；候选文件是带 schema/哈希的 JSONL 中间产物，最终 Manifest 的 Parquet 格式由 P1.6 实现。

### 2026-09-29：P1.5 Deterministic Split、Guard 与 Extraction Plan 完成

- `plan` 先验证扫描 schema、配置/源指纹和记录哈希，再将多 Scene 的重叠连通组作为不可拆分分配原子，其他 Spatial Unit 按 seed 决定的连续空间方向排序。按 accepted candidate 数量选取 train/val/test 连续分界，比例为软目标，不逐 patch 随机分配。
- 分配冻结后用 R-tree 查询其他 split 的 Unit，按完整 patch polygon 检查相交和米制 guard 距离；像素 guard 在共同原生米制 CRS 下保守换算，否则明确拒绝。相交、guard、低 valid 比例分别记录拒绝原因。正比例 split 在过滤后无 patch 时失败并说明原因。
- 只将最终接受的候选写入排序的 `extraction_plan.jsonl`；`plan.json` 保存算法/schema 版本、输入哈希、稳定分配和输出哈希。Extractor 后续只能消费该计划，不重新决定 split。
- 验证：128×128 合成场景三路 split、0/4.5/100 米 guard、连续 3 次输出相同、跨文件邻近距离、重叠场景整体分配、输入记录篡改检测均通过；格式、Clippy 和测试通过。
- 限制：当前规划策略优先满足连续空间与安全约束，类别分布优化留待 Phase 4；真实数据的比例、guard 损失、规划内存和吞吐尚未验收。边界比较额外使用 2 cm 保守余量，需在 P1.7 与真实 GSD 一起审查。

### 2026-09-29：P1.6 串行 Window Extraction 与 Manifest 完成

- `extract` 先核对 plan schema、配置哈希、计划与拒绝文件 SHA-256，以及当前 scene 的源指纹；按 scene 复用 Image/Label GDAL handle，只读取计划内窗口，不重算 split。输出目录存在时拒绝覆盖；整套数据在同一父目录的临时目录中生成，全部成功后发布。
- 多波段 Image 按原 dtype 读写，保留波段顺序、像素、nodata、color interpretation、scale/offset、CRS 与窗口偏移 GeoTransform；Label 使用已验证的 class-index 缓存。重新打开每个切片核对数据类型、元数据、每 band 像素和显式数据集 mask。UInt64/Int64 nodata 使用 GDAL 整数接口，避免 `f64` 精度损失。
- 无效像素采用任一 Image band 的 nodata、NaN 或 GDAL mask 的并集；仅当 ratio `> max_nodata_ratio` 时拒绝，保留原 split 与 `REJECTED_IMAGE_NODATA` 原因。接受样本为 `COMPLETED`，基础样本 `synthetic=false`；增强字段为空。显式数据集 mask 写入内部 TIFF mask；无法无损保存的 per-band 显式 mask 会失败，不静默丢失。
- 固定 1024 行批次写入 `metadata/manifest.parquet`，涵盖 PRD 第 26 节字段与状态；`class_histogram` 使用 JSON 数组字符串。提供 `dataset.json`、`classes.json`、`split.json`、`stats.json`、`run.json`；统计包括整体与分 split 计数、像素/类别比例、valid/nodata ratio 10 桶分布和拒绝原因。快速源指纹增加 TIFF `.msk`/`.aux.xml` 的存在性、路径、大小与 mtime。
- 验证：64×64 三路 split fixture 覆盖 nodata 阈值拒绝、Parquet 重新读取、输出引用与逐像素比对、计划篡改时不发布、已有目录不覆盖；另覆盖 UInt8、UInt16、Int16、UInt32、Float32、UInt64、大整数 nodata、多波段、striped/tiled 源布局和内部显式 mask。格式、Clippy、15 个单元测试及 11 个 CLI 集成测试通过。
- 限制：尚未在真实大图上测 RSS/吞吐，也未处理可变单 band 显式 mask；源快速指纹无法识别 path/size/mtime 均不变的篡改。P1.7 仍须从正式输出独立验证 Manifest、切片完整性和跨 split 几何安全；Phase 1 尚未完成。

### 2026-09-29：P1.7 独立 Validator 与串行闭环（合成数据）

- `validate-base` 独立重开正式输出的 Parquet、Image/Label TIFF，按计划顺序逐条核对 ID、scene、空间单元、split、源指纹、输出路径和状态；从实际切片复核 shape、bands、dtype、nodata、color interpretation、scale/offset、像素、Label class ID/histogram、GeoTransform/CRS 和真实 footprint。Image nodata/mask 比例由源窗口独立重算，不能只信 Manifest 数值。
- R-tree 在公共米制 CRS 中对实际交付 patch 做 Train/Val/Test 全局相交和最小距离检查，违规返回非零；同时检查 Manifest/计划行数、重复 ID、漏写/多写文件及 `stats.json` 的整体与分 split 计数和类别 histogram。超过 250,000 个交付 patch 时明确失败，不把未验收的大规模索引伪装为已通过。
- `validate` 目前等价于基础模式校验；`stats` 校验后打印统计；`run` 串行执行 discover → prepare-labels → scan → plan → extract → validate-base，并在 `run.json` 记录耗时和 Linux 峰值 RSS。所有命令使用同一个配置哈希与源快速指纹；正式目录存在时不覆盖。
- 验证：2048×2048 合成场景完成 `run → validate → stats`，三路 split 均有交付；本机一次 CLI `run` 记录 1082 ms、峰值 RSS 95,704 KiB（仅用于同机串行基线）。默认 4096×4096 Spatial Unit 的 4096×512 场景生成 8 个候选、1 个单元。CLI fixture 对计划篡改、交付像素篡改、文件漏写、统计篡改、以及将一个相邻空间单元改派到其他 split 后的真实输出重叠均返回非零；单元测试覆盖相交、guard 违规与等号边界。
- 限制/TODO：真实业务输入、多个 scene 的生产规模与 >10000×20000 压力验收尚缺；R-tree 当前设 250,000 patch 上限，超大交付物需分区或外部排序校验。当前序列化模式不提供并行预算、断点恢复或增强，不能宣称满足 PRD 第 54 节的第一版完成定义。Phase 2 实施前须先说明子步骤计划。

### 2026-09-30：CLI 统一迁移至 Clap

- 用 Clap `Parser` / `Subcommand` / `Args` 派生定义替代手工参数解析，锁定 `clap 4.6.7` 并启用 `derive`。保留全部 10 个子命令及 `<command> --config <FILE>` 调用方式，也支持 `--config=<FILE>`；解析完成后才加载配置和进入流水线。
- 顶层 `--help`、`--version` 和子命令 `--help` 返回 0，且不读取配置。缺少命令、未知命令、缺少配置参数/值、未知参数、重复配置和多余位置参数由 Clap 报错并返回 2；已有配置/执行失败路径仍返回 1。README 补充帮助用法，AGENTS.md 记录后续 CLI 参数统一使用 Clap 的约束。
- 验证：`cargo test --locked --offline` 通过，共 16 个单元测试和 17 个 CLI 集成测试；新增 2 个 CLI 测试覆盖帮助/版本无配置读取及上述参数失败路径，原有 15 个栅格流水线集成测试仍通过。`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings` 均通过。
- 限制与下一步：本次仅变更命令入口，P1.7 的真实大图与生产规模验收 TODO 仍保留；Phase 2 尚未开始，进入其子步骤前仍须说明详细实施计划。

### 2026-09-30：P1.1 tracing 日志补齐

- 补齐此前缺失的日志基础：锁定 `tracing 0.1.44` 与 `tracing-subscriber 0.3.23`（`env-filter`），新增 `logging` 模块。CLI 在 Clap 解析完成后安装 subscriber；默认 INFO，使用内置文本格式化器、stderr 和终端颜色检测。支持 `RUST_LOG` 的级别/模块过滤，无效表达式记录 `LOG_FILTER_INVALID` WARN 后回退 INFO。库不自行安装 subscriber。
- 每次 CLI 运行建立独立的 `run_id` 和 `worker_id="main"` 上下文；配置、发现、标签准备、扫描、规划、提取、验证、目录发布和运行指标写入都有阶段 span。场景/patch 操作用嵌套 span 保留适用的 `scene_id`/`patch_id`，失败事件记录静态操作错误码和原有错误信息。上下文 span 在 ERROR 级别启用，保证 WARN/ERROR 过滤不会丢失失败上下文；创建 span 本身不输出 ERROR 事件。
- 阶段开始/完成、耗时、计数汇总使用 INFO；扫描、规划、提取和验证每 1024 条记录报告一次阶段进度，扫描另有场景结束进度。成功 patch 的细节使用 DEBUG。stdout 保留原有命令结果和 `stats` JSON；诊断过滤不改变配置哈希、计划、像素和元数据。
- 验证：`cargo test --locked --offline` 通过，共 16 个单元测试、19 个 CLI 集成测试；`cargo fmt --all -- --check` 和 `cargo clippy --all-targets --locked --offline -- -D warnings` 通过。CLI 实测覆盖默认 INFO、INFO/DEBUG/WARN/ERROR/OFF 过滤、无效表达式回退、非终端无 ANSI、stdout 与配置哈希一致、DEBUG 与 INFO 下候选/空间单元记录字节一致、ERROR 过滤下未知 RGB 的场景上下文和交付像素篡改的 patch 上下文；2048×2048 合成流水线覆盖各阶段、单一运行 ID、耗时和无逐成功 patch INFO，`stats` stdout 仍可解析为 JSON。
- 限制/TODO：本次补齐当前串行流水线的 Rust 诊断日志，不代表真实大图压力验收。Phase 2 仍须实现 worker span 传播及并行队列/吞吐指标；Phase 3 仍须实现持久运行身份与恢复、重试、状态转换事件。P1.7 的真实数据和生产规模 TODO 继续保留，未开始后续阶段。

### 2026-09-30：CLI 公共配置参数归并

- `--config` 集中定义在顶层 `Cli`，使用全局参数；`Command` 的 10 个变体均为无字段变体，仅表达操作类型。删除 `ConfigArgs` 和逐变体提取路径的 `config_path()`，统一入口加载配置后再分派操作。
- 保留 `<command> --config <FILE>` 与等号写法，同时支持 `--config <FILE> <command>`。Clap 不允许全局参数直接标记 required，因此参数定义使用 `required=false`，由非可选 `PathBuf` 字段在 Clap 转换匹配结果为 `Cli` 时检查存在性；缺参仍返回 Clap 错误与退出码 2，且不初始化日志或加载配置。帮助文字明确配置为所有命令必填。
- 验证：`cargo test --locked --offline` 通过，共 16 个单元测试、20 个 CLI 集成测试；新增参数位置测试确认子命令前后及两种赋值写法均进入同一个配置加载入口，已有缺参/帮助/版本和栅格流水线测试通过。`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings` 通过。
- 限制与下一步：仅整理 CLI 公共参数；P1.7 真实数据与生产规模验收 TODO、Phase 2/3 日志扩展及后续阶段实施门槛保持有效。

### 2026-09-30：P1.1 OpenTelemetry 运行指标替换

- 删除 CLI 的 `record_run_metrics` / `record_run_metrics_inner`、`/proc/self/status` 读取和运行指标文件回写。`run.json` 仅保留软件版本、配置哈希及计划来源；`run` stdout 保留验证计数和数据集路径。本条替代此前 P1.7 的手工耗时/RSS 文件记录机制，历史合成基线数值仍只代表当时测量结果。
- 接入 `tracing-opentelemetry 0.33.0`、OpenTelemetry API/SDK `0.32.x` 和 OTLP exporter `0.32.0`。运行/阶段计时通过 tracing 指标事件交给 MetricsLayer；SDK 聚合 `uhr.commands`、`uhr.stages` counter 和以秒计的运行/阶段 histogram，属性限于命令/阶段与结果状态。span 由 SDK 保存时间、父子关系与错误状态，指标事件不混入控制台输出。
- 设置通用或信号专用 OTLP endpoint 后启用 HTTP/protobuf 导出；未设置 endpoint 时不连接默认 Collector。支持 SDK 总开关和单信号 `none` 开关。终端 `RUST_LOG` 过滤与遥测 layer 独立；成功或失败路径先关闭运行 span，再 shutdown/flush providers。遥测初始化/导出失败保持原有业务退出码，资源属性含服务名和版本。
- 验证：`cargo test --locked --offline` 全部通过，共 16 个单元测试和 22 个 CLI 集成测试；格式检查、Clippy `-D warnings` 通过。新增本地 OTLP/HTTP 接收测试用官方 protobuf 类型解析真实 SDK 请求，核对短命令成功/失败均收到 traces 和 metrics、root/stage 的 trace ID 与 parent ID、span 时间/失败状态、counter 的单次计数与 outcome、histogram 的 count/sum；`RUST_LOG=off` 下仍导出且 stdout/stderr 不混入指标。接收端返回 HTTP 400 时配置检查仍返回业务成功。原有 2048×2048 数据流水线及空间/像素回归通过，确认 `run.json` 不再含耗时/RSS 字段。
- 限制/TODO：仅验证本地 OTLP 协议接收与 SDK 生命周期，未进行远端 Collector/后端部署验收。进程资源指标不会由该 tracing/SDK 接入自动采集；进程接收器或外部基准工具、真实大图峰值 RSS/吞吐和后续并行/恢复指标仍待验收。本次不表示 Phase 2/3 或 PRD 第 54 节完成。

### 2026-09-30：P1.1 统一命令结果输出至 tracing

- 全仓扫描确认剩余 21 处直接终端打印均位于 CLI 分派入口，全部替换为每个命令的结构化 INFO 事件；配置哈希、计数、路径及 split 计数作为字段记录，沿用运行上下文。`stats` 校验后读取统计 JSON，通过 `stats` 字段报告紧凑 JSON；机器读取仍使用正式交付的 `metadata/stats.json`。
- 本条替代此前保留命令结果/stdout JSON 的约定。所有流水线命令的正常 stdout 为空；成功结果摘要受 `RUST_LOG` 过滤，OpenTelemetry 导出仍独立。Clap 管理帮助、版本和参数报错。错误 Display 格式化及测试 HTTP 响应的 `write!` 属于字符串/协议写入，保留其功能。
- 验证：`cargo test --locked --offline` 共 38 个测试通过（16 个单元测试、22 个 CLI 集成测试）；格式检查和 Clippy `-D warnings` 通过。代码扫描在 `src/` 和 `tests/` 中未发现 `println!`/`eprintln!`/`print!`/`eprint!`/`dbg!` 或直接 stdout 写入。测试覆盖结果进入 stderr 的 tracing 字段、INFO/DEBUG 配置哈希一致、WARN/ERROR/OFF 下成功结果被过滤、标签转换/复用字段、`run → validate → stats` stdout 为空且统计事件与文件内容一致；本地 OTLP 测试确认 `RUST_LOG=off` 时配置结果仍作为 trace event 导出。
- 限制与下一步：本次仅统一输出；P1.7 真实大图验收、进程资源采集和后续阶段 TODO 保留。

### 2026-10-01：P2.1 连续空间块与 worker 独立句柄

- 交付：新增 `[performance].workers`，默认 1、范围 1～256，不进入内容配置哈希。同一已验证的 Extraction Plan 可由不同 worker 数执行；`run.json` 只新增执行来源 `workers`，`mode` 区分 serial/parallel，不写入运行指标。
- 执行：`scheduler.rs` 流式读取并检查 `(scene_id, pixel_y, pixel_x)` 严格顺序；同场景、同行、水平相邻的任务形成最多 32 条的连续块。每个 worker 同时最多承接一个块，逐 patch 完成窗口读写；不在通道中传递像素 buffer。Dataset 在各 worker 线程内创建、复用和关闭，GDAL 内层线程设为 1。Manifest 和业务统计按计划顺序汇总，结果批次受 worker 数和块大小限制。
- 错误与遥测：正常和错误路径均关闭任务/结果通道并 join 全部线程，再执行目录发布或失败清理；初始化、处理、汇总、计划解析/顺序错误和 worker panic 均有回收覆盖。worker 继承 tracing dispatch 与运行/提取阶段 span，保留 worker、scene、patch 上下文；实际 OTLP 接收确认 worker/scene/patch 的父子关系及 worker span 在 extraction span 结束前关闭。
- 实际验证：`cargo test --locked --offline` 45 项通过（20 单元、3 Clap、19 CLI/GDAL、3 OTLP）；`cargo fmt --all -- --check` 和 `cargo clippy --all-targets --locked --offline -- -D warnings` 通过。普通沙箱禁止本机 TCP bind，OTLP 测试因此在沙箱外重跑通过，属于环境限制。源码/测试没有 `println!`、`eprintln!`、`print!`、`eprint!`、`dbg!`。
- 对照证据：同一不可变计划、两个场景、条带/分块 TIFF、3 个 UInt16 波段、旋转 GeoTransform 和 nodata 拒绝，由 1/2/4 workers 提取；除执行来源 `run.json` 外，所有 GeoTIFF、Manifest、业务元数据和统计逐字节一致，每次输出均通过独立 Validator。每个 worker 每场景仅打开一次 source/cache 句柄。4-worker 非法输出路径注入在 ERROR 过滤下保留上下文、退出 1、不发布数据集且清理临时目录。
- 限制/TODO 与下一步：固定条数限制不等于按字节预算；reader/writer 队列分离、缓冲权重、GDAL cache/Parquet Writer 预算仍属 P2.2，P2.3 还需结合预算验收汇总端缓冲，P2.4 需真实大图 RSS/吞吐/队列压力记录。当前批次屏障会等待慢块，不宣称吞吐提升或 Phase 2 完成。真实业务阈值、>10000×20000 数据、Phase 3/4 和 PRD 第 54 节的剩余验收仍为 TODO。下一步进入 P2.2 前先说明详细实施计划。

### 2026-10-01：P2.2 字节权重准入、有限队列与背压

- 配置与来源：`[performance]` 增加 `memory_budget`、`gdal_cache_mb`、`manifest_buffer_mb`，单位均为 MiB，默认 1024/64/16；`queue_capacity` 默认 2、范围 1～64。正值、溢出和预留关系在加载配置时检查，所有性能参数不进入内容哈希。`run.json` 记录执行配置来源，不包含预算占用、等待或 RSS 测量值。
- 预算：`budget.rs` 基于 Image 元数据计算 band/dtype、patch 窗口及原生 TIFF block 的权重，计入 Label 256×256 tile、Float64 nodata、mask、编码/验证缓冲与任务元数据。预留 GDAL cache、Manifest 活跃缓冲、预期 Parquet footer、目录/计划元数据、基础/线程开销及有限预取/解析空间后，剩余才可用于任务准入。完整 patch 权重逐个计入，估算保守；单任务不适配或元数据预留不足明确失败。
- 调度与背压：worker-local 有限任务/输出汇总通道替代 P2.1 的批次屏障，主线程控制字节额度；已排队、正在执行、已完成但未消费的任务都持续占用额度，慢汇总端不能释放未消费结果的额度。每块最多 32 条，按 worker 份额和预算继续切分，避免一个块独占额度；单个重任务可超出均分份额但不得超出全局容量。总 outstanding 块数最多 `workers × (queue_capacity + 1)`。计划 JSON 行按预算限制读取，超大记录在 worker 初始化前拒绝。
- cache/Manifest：显式调用已锁定的 `gdal-sys 0.12.0` cache API，作用于已初始化的全局 cache，成功/失败均恢复原上限；自身提取 guard 互斥。Manifest 根据预留选定有限行批次/row group，关闭 dictionary/statistics 编码以限制附加缓冲，检查 Row/Arrow/Parquet 占用并显式 flush，预先计入 Parquet 保留的 row-group footer。改变 Manifest 预留可能改变物理 row-group 布局，逻辑记录和顺序一致。
- 第一版简化边界：采用 PRD §21.3 允许的 worker 内栅格读写融合；bounded write queue 承载 Manifest/统计写入结果，不转交像素 buffer，也不声称已拆分独立 Raster reader/encoder/writer 池。所有出错路径仍关闭两端通道、join 全部 worker 后清理临时目录。
- 遥测：占用 gauge、准入采样 histogram 和 `queue=task/write/collect` 等待 histogram 经 tracing-opentelemetry/OpenTelemetry SDK 导出；不手工聚合运行指标、不回写 run.json，RUST_LOG=off 仍可导出。退出时占用 gauge 归零，SDK histogram 保存采样最大值；字节采样为额度估算而非 RSS。
- 实际验证：`cargo test --locked --offline` 56 项通过（29 单元、3 Clap、21 CLI/GDAL、3 OTLP），OTLP 本机 TCP 接收器在允许 loopback 的沙箱外执行；`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings` 通过，src/tests 禁止的直接输出宏为 0。覆盖 bands/dtype/patch/block 权重、footer/cache/线程预留、算术溢出、GDAL cache 错误退出恢复、份额分块、慢汇总持有额度、超大记录/任务拒绝及通道积压后的失败回收。
- 合成对照：同一 128×128 输入及不可变计划，64/128/256 MiB、4/8/16 MiB cache、4/16 MiB Manifest 缓冲、8/1/4 队列容量、4 workers；均生成 212 条同序 Manifest 记录和相同业务元数据/统计，并通过独立 Validator。DEBUG 采样始终不超可用字节和 outstanding 上限，低预算降低准入；4 MiB Manifest 确认跨 row group flush。48 MiB 预留不足时退出 1，无正式/临时输出，改成 64 MiB 后可重试成功。原 1/2/4 workers 的多场景、旋转 GeoTransform、条带/分块、dtype、mask/nodata 回归保持通过；OTLP 解析确认额度采样最大值、3 类等待及退出零占用。
- 限制/TODO 与下一步：上述是受控缓冲的估算准入与合成正确性验证，不是进程 RSS 硬上限或吞吐改善证明；GDAL/codec/allocator/SDK 实际开销仍需压力测量。真实业务输入、>10000×20000 大图及 declared budget 容差验收保留 P2.4 TODO；Phase 2 和 PRD 第 54 节仍未完成。下一步 P2.3 验证受控汇总端的稳定顺序及规模行为，进入前先说明详细计划。

### 2026-10-01：P2.3 受控 Manifest 汇总与规模验证

- 交付：每个派发块携带单调序号，主线程按派发顺序接收并核对序号和预期行数；缺失/多余结果在业务统计与 Manifest 汇总前失败。结果消费完才释放完整准入额度，沿用有限队列和慢汇总背压，不新增全量结果排序或无界 reorder map。
- Manifest：基础记录按 `(scene_id, pixel_y, pixel_x)` 严格递增，保留一个上一条键，跨 row group 拒绝重复、逆序记录并记录 `MANIFEST_ORDER_INVALID`。超大行在保留到行缓冲前拒绝；Row/Arrow/Parquet 仍按 P2.2 的预算检查和有限批次写入。出错继续由提取事务清理临时数据集，不发布正式目录。
- 遥测：增加 worker 内 `chunk` span 和提取阶段内 `collector` span，错误携带块 ID/worker ID；Manifest 活跃行数和 Row/Arrow/encoder 字节经 tracing 指标事件交给 OpenTelemetry SDK gauge/histogram，flush/退出时 gauge 归零。不在 run.json 保存或手工汇总运行指标；采样不包含 footer、allocator 和整个进程 RSS。
- 实际验证：`cargo test --locked --offline` 共 61 项通过（34 单元、3 Clap、21 CLI/GDAL、3 OTLP）；`cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings` 通过。OTLP 在允许本机 loopback TCP 的沙箱外运行，解析实际 SDK 输出；`RUST_LOG=off` 下 chunk/collector 与 worker/scene/patch 保持原运行 trace、退出前关闭，Manifest histogram 最大采样不超过预留、退出 gauge 为零。src/tests 的禁止直接输出宏仍为 0。
- 规模证据：逐行生成 1,024/16,384/65,536 条 JSON 计划，1/2/4 workers 与 1/8/2 队列容量对照；每次逐条核对位置并比较增量 SHA-256，不全量保存输入或结果。128 条任务额度下，活跃结果最多 128 条，预读未汇总任务最多 128 + 32 条预取块 + 1 条 lookahead，均不随总任务数增长。已有确定性乱序完成/慢汇总测试保持通过；缺失/多余结果拒绝汇总并 join worker，初始化/处理/汇总/解析/顺序/panic 错误回收回归通过。
- Parquet 证据：逐行写入 8,193 条完整 Manifest 记录，以 17/128/1,024 条行上限产生 482/65/9 个 row group；31 条读取批次逐行核对 ID/位置并对全部字段做增量摘要，记录内容和顺序一致，行缓冲始终低于批次上限。已有 1/2/4 workers 多场景 GeoTIFF/Manifest 字节一致及不同预算逻辑记录一致测试继续通过，正式数据集均由独立 Validator 验证。
- 限制/TODO 与下一步：本步验证的是受控计划/结果/Manifest 活跃缓冲和稳定顺序，不是实际 RSS 压力或吞吐测量。Parquet footer 仍由 P2.2 按计划规模预留，未消除该元数据随 row group 数增加的成本；慢块等待也不意味着吞吐提升。P2.4 需固定 tiled/striped 输入、扩大规模、使用进程资源采集记录实际 RSS/吞吐/队列占用，并声明硬件、存储、压缩、波段和预算容差。真实业务输入、>10000×20000 大图、Phase 3/4 及 PRD 第 54 节验收继续保留 TODO，Phase 2 尚未完成；进入 P2.4 前先说明详细实施计划。

### 2026-10-01：P2.4 真实数据整理准备（压力验收未完成）

- 用户提供真实数据根目录 `/mnt/f/新建NWPU_YRCC_GFICE原有数据`；`selected` 有 37 个 TIFF、约 371 GiB。按用户明确要求委派 agent 盘点标签后，收集 21 个唯一同名 PNG 到 `selected/label`，共 107,259,653 bytes，原文件保留、不重采样或改色。目标盘不允许设置文件时间戳，复制保留内容而不继承源 mtime；来源信息与 SHA-256 保存在 `selected/label/_collection_manifest.json`。
- 实际验证：全数据目录大小写无关盘点和同名/影像编号/标注 JSON imagePath 检索；复制端及独立 agent 逐对复核文件名、大小、PNG IHDR、SHA-256，21 对均一致，源标签均保留，无临时文件。21 个标签均为 RGB8 PNG，已匹配 TIFF 为 4 波段 UInt16；其中 20 对尺寸一致，尚不代表像素配准或业务类别验收。
- 异常/TODO：16 个 TIFF 未找到对应 PNG/JSON，清单保留 missing_label；`GF2_PMS2_E111.4_N39.5_20200311_L1A0004667194-MSS2_fuse` 的 selected TIFF 为 40060×30008，交付 PNG/JSON/同目录 TIFF 为 39392×30008，影像原点及 CRS 也不同。原样收集该唯一标签但标 geometry_mismatch，未对其补边或重采样，需核实正确影像来源后才可用于流水线。
- 下一步与限制：类别 RGB 映射未找到，JSON 类别还包含不统一的命名和字面 `1`，不能据此推断颜色语义；valid_classes、业务阈值和完整配置仍待确认。真实大图已提供，本条替代此前“未提供真实输入”的现状；RSS/吞吐/预算容差、tiled/striped 与 1/2/N worker 对照仍未执行，不宣布 P2.4 或 Phase 2 完成。用户要求先完成数据整理，因此本次先交付配对清单，后续压力实施需使用已核实的配对与显式配置。

### 2026-10-01：GFICE_ORIGINAL 完整数据源只读核查

- 按用户要求检查 `/mnt/g/GFICE_ORIGINAL`，合并 `images/train`、`images/val` 与 `labels/train`、`labels/val` 按 basename 配对，不继承旧 split。37 TIFF 均有唯一同名、尺寸一致的 PNG；另有 1 个不配对 PNG：`GF2_PMS1_E109.0_N40.6_20240130_L1A13642216001.png`。本轮不复制、覆盖或转换数据。
- 元数据：37 TIFF 的 basename 和尺寸与此前 selected 审计快照一致，全部 4 波段 UInt16，宽 39728～46320、高 29765～33169；30 striped、7 tiled（256×256），均有 GeoTransform/地理 CRS，每波段 nodata=0。CRS 文本有 2 种，后续仍须显式选择米制规划 CRS。`4667194` 新标签为 40060×30008，与新源 TIFF 尺寸一致；仅证明尺寸匹配，不证明内容配准或类别语义。
- 标签与旧版本：37 个配对 PNG 中 36 RGBA8、1 RGB8；新源可提供此前缺失的全部 16 标签（合计 111,710,365 bytes）。38 个 PNG 共 250,014,231 bytes，逐文件流式 SHA-256 读取全部完成；与旧 21 对的已存摘要比较，20 个不同、唯一同为 RGB8 的 `13540447001` 相同。该比较验证文件内容版本，不证明不同编码下的 RGB 像素或标注语义是否一致。
- 限制/TODO：本轮 F: 读取返回 ENODEV，selected 对比使用之前保存的审计快照，而非重新验证 F: 内容。完整元数据清单保存 `/tmp/uhr-gfice-original-audit.json`，影像元数据保存 `/tmp/uhr-gfice-image-metadata.json`。当前解析器仅接受 RGB8；接入此源前需明确 RGBA alpha 和 RGB 类别映射契约，不能自动丢弃透明度或覆盖不同版本。既有 train/val 只作路径来源，不作后续空间划分依据。P2.4 的 RSS/吞吐与完整业务验收继续为 TODO。

### 2026-10-01：P2.4 兼容性、压力工具和真实扫描/规划（真实提取仍为 TODO）

- 已按阶段门槛说明详细交付、修改模块、SDK/外部进程资源边界、预算/容差和临时业务参数；新增透明度、符号链接和存储条件处理时先更新说明。用户允许暂定配置，并确认 G: 满载时继续后台复制。
- 实施：RGB8/完全不透明 RGBA8 的精确映射及 Adam7 回归、指向普通文件的只读视图、混合 3/4/5 波段确定性回归；GDAL cache cap 覆盖标准化/扫描/提取/Validator；nodata 检查保留显式 mask/tuple 语义并去掉重复生成 mask 读取。
- 运行指标仍由 tracing/OpenTelemetry SDK 聚合导出；独立 `examples/pressure.rs` 接收 SDK，并用 GNU time 记录 RSS/CPU/I/O。配置和颜色清单工具使用 Clap，Rust 禁用直接输出宏检索无匹配。
- 实际验证：65 项全目标测试、fmt、Clippy 通过；基准工具在混合 3/4/5 波段小场景、6/24 tasks、1/2/4 workers 下输出一致、独立校验通过、受控峰值有界且退出归零，RSS 62.99～66.60 MiB。已有报告不覆盖、无效规模报告失败的检查通过。
- 真实两大场景已完整检查 2,661,943,114 个 Label 像素，全部 alpha=255，7 种 RGB 使用中性色名临时配置；标准化/扫描得到 10,075 candidates/168 units，规划 9,335 tasks/740 rejected（split 7,895/606/834），扫描/规划峰值 RSS 98,968/62,328 KiB。原有 train/val 未作空间划分依据。
- 当时的后续安排：G: 原图直接提取因并发满载中断，拟等待本地副本 SHA-256 验证后运行压力矩阵；预声明 256 MiB 预算、64 MiB RSS 和增长容差。当时没有接受真实提取性能结果。该等待安排已由下文的用户延期与清理要求替代，当前无后台自动任务。实际矩阵、G: 正常负载对照、37 场景全量和正式业务配置仍为 TODO，P2.4/Phase 2 不标完成；详细证据见 [P2.4 验证记录](p2.4-validation.md)。

- 用户随后要求只测一组：已停止原双图复制/混合与 tiled 自动测试，保留正在复制的 striped TIFF 前缀并逐块核对后续拷，仅该同名 Image/Label 执行 9 个压力矩阵运行；tiled 实测留作后续 TODO，当前不追加第二张文件。


### 2026-10-01：P2.4 用户延期与临时数据清理

- 单图复制在源读取时以 ENOMEM 失败，未完成副本校验或真实提取矩阵；错误不能作为引擎内存预算或性能结论。
- 用户明确要求不再坚持该图、清理临时数据并向后推进。已停止复制/等待任务，清理 `.work/pressure` 下约 592 MiB 的部分影像、标签缓存、扫描/规划与压力产物以及一次性脚本；未修改原始 F:/G: 数据。失败证据归档 `docs/evidence/p2.4-deferred.json`，此前通过的证据保留。
- 当前没有后台自动测试；本条替代上一条的后台复制与阶段等待安排。P2.4 真实压力、完整业务参数和全量验收仍为 TODO；按用户明确要求先进入 Phase 3，不标记 Phase 2 出口通过。

### 2026-10-01：P3.1 SQLite 阶段持久化

- 开始前已说明交付行为、模块、事务/流式设计、来源隔离、验收方法和 P2.4 延期风险。新增 `state_store.rs`、版本化 SQL schema，CLI 使用与 tracing 一致的 run ID 保存阶段状态，CI 增加 SQLite 开发库。
- 工作目录 `state.sqlite` 保存 scene/cache/candidate/unit/assignment/task/run/error 及带 SHA-256 的产物引用，数据库不保存像素或运行指标；SDK 继续负责运行测量。配置与源指纹隔离上下文，重复阶段幂等，冻结任务和 split 不允许同上下文改写。阶段导入使用事务、外键和逐条 JSONL；未知数据库应用/版本拒绝覆盖。
- 验证：`cargo test --all-targets --locked --offline` 通过 68 项（36 library、3 Clap、25 GDAL CLI、3 OTLP、1 压力计划）；新增跨命令持久化/重复导入/策略隔离、末尾外键故障事务回滚、未知 schema 保留原库测试。完整流水线、混合波段、空间与遥测回归均通过；格式、Clippy、diff 检查通过，禁用输出宏无匹配。详细行为和证据见 [P3.1 验证记录](p3.1-validation.md)。
- 限制与下一步：本步只保存阶段快照，任务仍 PLANNED、attempts=0；P3.2 实施任务状态和有限重试。文件发布与数据库提交、崩溃遗留 RUNNING、恢复输出复核和工作目录并发保护归 P3.3；dry-run/严格源 checksum/故障恢复对照归 P3.4/P3.5。P2.4 真实压力继续延期，不宣布 Phase 3 或第一版完成。

### 2026-10-01：按用户约定只使用 PNG 的 RGB 三通道

- 开始前已说明调整模块、逐行/Adam7 的 RGB 映射边界和验收方法。用户明确无需考虑 PNG alpha，因此删除普通和 Adam7 解码路径的 alpha=255 限制；仅提取原始 RGB 映射类别，不依据透明度过滤像素或合成背景。保留对现有带 alpha PNG 文件的解码，TIFF 多光谱波段和 nodata/mask 处理不变。
- `profile_labels` 改为只统计 RGB 及像素数，报告颜色字段由 `rgba` 四元素变为 `rgb` 三元素；不同 alpha 的相同 RGB 合并计数。README 和 P2.4 当前契约同步更新；历史真实盘点证据保持原样。此约定替代先前要求 alpha=255 的处理策略。
- 验证：完整 `cargo test --all-targets --locked --offline` 通过 68 项，随后新增的 `cargo test --example profile_labels --locked --offline` 通过 1 项颜色合并验证。RGB 与 alpha=0/1/254/255 输入生成相同 class TIFF，透明 Adam7 映射正确；透明像素中的未知 RGB 仍失败并保留原缓存。格式、Clippy 与 diff 检查通过，标签解码和颜色盘点已无 alpha 像素读取或直接输出宏。
- 限制与下一步：未读取真实大图，真实压力验收仍延期；下一步继续 P3.2，开始前另行说明详细计划。

### 2026-10-01：恢复单组 G: 真实 tiled 提取与压力验证

- 用户明确恢复 G: 数据测试；开始前说明单组直接读取、窗口探针、64/256/1024 tasks × 1/2/4 workers、256 MiB 预算、64 MiB RSS/增长容差及独立验证方法。不再复制完整 TIFF；选择已盘点颜色的 E108.5/N40.8 tiled 场景，原 train/val 仅作为源路径，PNG 只使用 RGB。
- 最新 release 二进制构建成功，完整扫描得到 4720 candidates/80 units，冻结 4130 tasks/590 rejected（split=3601/208/321）。扫描 CLI 总耗时 10.05 秒、峰值 RSS 96.47 MiB；规划 1.30 秒、60.54 MiB，均包含 P3.1 状态快照。
- 九组真实提取与独立 Validator 全部通过，同规模各 workers 的文件内容摘要完全一致；SDK 受控占用符合容量且退出归零。提取峰值 RSS 104.38～142.87 MiB，Validator 101.66～106.91 MiB；固定 workers 的规模增长为 3.55/15.27/14.87 MiB，符合预声明容差。没有重置 OS 缓存，不把观测吞吐解释为隔离加速比或设备带宽。
- SQLite 四份状态库完整性和外键检查通过，20 次 CLI run 全部 COMPLETED，无 error；基础库保存全量计划与候选，压力子集只记录冻结计划和产物引用。20 份原始 OTLP 包和日志保留，通过校验的临时 dataset 已自动清理；当前没有后台测试任务。
- 证据归档 [p2.4-g-direct-tiled.json](evidence/p2.4-g-direct-tiled.json)，实际记录见 [单组 G: 验证](p2.4-g-direct-validation.md)。本条替代单组真实 tiled 子集的延期状态；striped、完整计划、37 场景和生产业务验收仍为 TODO，不宣布 P2.4/Phase 2 或第一版完成。下一步 P3.2，开始前另行说明计划。

### 2026-10-01：P3.2 任务生命周期与有限重试

- 审核过的前一批改动已提交并推送 `e0055a1`。开始本步前已说明模块、任务/尝试事务、错误分类、验收与 P3.3 恢复边界。SQLite schema v2 新增逐 run 的任务/尝试审计，事务升级保留 v1 数据，状态为 PLANNED/RUNNING/COMPLETED/FAILED/SKIPPED；冻结任务和 split 不改写，nodata SKIPPED 保留原 Manifest 拒绝语义。
- `[execution]` 默认 max_retries=2、retry_delay_ms=25，范围 0～8/0～60000，不进入内容哈希。只对 patch 打开/读取/写入/发布 I/O 有限重试，失败清理文件对并重新打开句柄；数据安全、来源/计划、保真及状态事务错误直接失败。整体失败清理临时数据集并回退已写任务状态，保留各次尝试审计，不发布部分数据。
- 状态连接共享串行写入，数据库事务锁不覆盖像素处理；预算额外预留 4 MiB SQLite page cache。attempt span 和 `uhr.patch.attempts` 使用 tracing/OpenTelemetry SDK，不手工聚合运行指标。run.json 仅新增执行参数来源。
- 实际验证：75 项全目标测试、fmt、Clippy `-D warnings` 和禁止输出宏检查通过。覆盖暂时/永久 I/O、fatal 不重试、非法转换、SKIPPED、失败回退、v1 保留升级、文件对半发布清理及 CLI 损坏 DEFLATE 块两次耗尽；原有空间、保真、混合波段与 SDK 生命周期回归通过。
- 真实 G: 同一 tiled 冻结计划的 64-task 子集 × 1/2/4 workers 全部通过独立 Validator、受控上界、退出归零；文件摘要与 P3.1 基线一致，提取 RSS 为 109.05/114.32/130.58 MiB。SQLite 完整性/外键通过，6 次 run、192 tasks/attempts COMPLETED，无临时数据集遗留。详见 [P3.2 验证](p3.2-validation.md) 和 [证据](evidence/p3.2-g-tiled-smoke.json)。
- 限制与下一步：64-task 回归不替代新增状态写入后的 256/1024 规模验收；striped、全量与生产参数仍 TODO。本步没有跨进程恢复；文件/数据库提交错位、遗留 RUNNING、输出复核和工作目录并发保护归 P3.3，进入前另行说明计划。Phase 3 与第一版不标完成。

### 2026-10-02：P3.3 恢复复核与崩溃窗口修复

- 审核过的 P3.2 已提交推送 `8ab0836`，远端 main 引用核对一致。开始本步前说明自动恢复、固定 checkpoint/来源登记、两种进程锁、模块、故障验收及旧版输出/严格 checksum 边界。
- CLI 对登记过的 checkpoint/正式输出核对配置、源指纹和计划，再窗口读回 Image/Label 保真信息；有效对不重写，半写/损坏/缺失项重做，Manifest/统计重建，保持冻结 split。文件对 sync 后记录尝试结果，逐 run 审计保留；复用 counter 使用 tracing/OpenTelemetry SDK。无登记输出及不安全恢复树拒绝接管。
- 工作目录和输出进程锁在数据库打开前获取，竞争非零退出，OS 在 SIGKILL 后释放锁；旧 RUNNING run/task/attempt 修复为 FAILED/PROCESS_INTERRUPTED。普通失败仍清理本次 checkpoint，进程中断保留。库无状态 extract 行为不变，显式有状态调用须持有锁。
- 实际验证：81 项全目标测试、Clippy `-D warnings`、fmt、diff 和直接输出宏检查通过，release CLI 构建通过。真实文件故障窗口及配置/源变化拒绝验证通过；实际杀死 1024-task 合成提取进程后恢复，确认有效文件 mtime/内容不变、Manifest/业务元数据与正常基线一致、独立 Validator 通过。SDK 实际接收复用 counter 与过滤/flush 检查通过。
- G: 64-task 恢复尝试在 Discovery 因源路径 ENOENT 退出；沙箱外检查相同，未获得本步真实恢复证据，无后台任务。标为 TODO，不沿用 P3.2 实测冒充本步通过。详见 [P3.3 验证](p3.3-validation.md) 和 [延期证据](evidence/p3.3-g-deferred.json)。
- 限制与下一步：真实恢复、扩大规模/striped/全量、生产参数和电源故障未验收；元数据指纹不能检测元数据完全不变的内容替换。下一步 P3.4 dry-run/完整计划统计/可选严格 checksum；P3.5 扩大中断矩阵。本步受控验证不代表 Phase 3 或第一版完成。

### 2026-10-02：P3.4 Dry Run、计划统计与可选严格指纹

- 审核过的 P3.3 提交推送 `088696a`，远端 main 引用已核对。实施前说明 dry-run、报告位置、模式身份/全文件 I/O、SDK/外部指标、模块与验收；补充 guard 后空 split 的报告边界后再修改功能代码。
- 新增 Clap dry-run，止于标签标准化/扫描/冻结计划，在 work.root/metadata/stats.json 原子写入候选/计划接受、split/类别/拒绝/guard 分布、未压缩 Image/Label/mask 像素估算及 Label cache 实测体积，记录 SQLite 产物引用，不创建 Image patches/checkpoint/task attempts。nodata 不检查，增强 none 估计为 0/1。guard 后空 split 可报告，普通 plan/extract 继续拒绝；原有可分配空间组要求保留，不改变 split 算法。
- input.fingerprint_mode 默认 metadata，兼容旧快速指纹；checksum 使用固定 64 KiB 缓冲顺序哈希 Image/Label/sidecar，并贯穿所有来源检查。模式不改变 config_hash，但源身份不同，拒绝混用缓存/计划/输出；run.json 只新增模式来源。没有按 stat 缓存 checksum，真实源可能在各阶段边界被重复完整读取。
- tracing/OpenTelemetry SDK 新增工作量、阶段拒绝、解码后 RasterIO 读写字节及读取错误 counters；独立 pressure 工具结合 SDK 时长推导速率，保留 GNU time CPU/RSS。受控利用率包含全部 admitted 工作；不将解码字节或额度比例冒充设备 I/O/FIFO 长度，不填未实现的增强速率，不手工回写运行指标。
- 实际验证：87 项全目标测试、Clippy -D warnings、fmt、diff、禁止输出宏检查和 release CLI/examples 构建通过。覆盖 no-patch dry-run、RGB/UInt16 标签和混合波段估算、guard 空 split、日志过滤稳定、损坏 Image 像素块不解码、同 stat 的 Image/Label/sidecar 替换、严格 pipeline/模式变化拒绝与 cache 来源更新。实际 OTLP 核对精确字节/工作量、真实 GDAL 故障 counter 及失败 flush；前阶段恢复/空间/预算回归通过。
- 最终 release 在本地 3/4/5 波段、UInt16/Byte/Float32/checksum 场景运行 16/64 tasks × 1/2 workers 四组 pressure，对照/Validator/SDK 上界与退出归零全部通过；RSS 65.43～67.08 MiB，增长 672/972 KiB。详见 [P3.4 验证](p3.4-validation.md) 和 [归档](evidence/p3.4-synthetic-benchmark.json)。
- 限制/TODO：沙箱外 G: 目录仍 ENOENT，没有本步真实 checksum 成本或统计/压力验收；压缩后磁盘体积、设备带宽、单 FIFO 细分占用和增强速率未测量。受控验收不代表 Phase 3/第一版完成。下一步 P3.5 扩大故障恢复矩阵，开始前另行说明计划。

### 2026-10-02：P3.5 扩大的故障恢复矩阵

- 审核过的 P3.4 提交推送 `f956e29`，本地、tracking 和远端 main 引用已核对。实施前说明真实多次中断、精确持久化状态模拟、来源/配置拒绝、模块和验收；本步新增恢复集成测试及文档，没有修改生产恢复策略或引入故障注入参数。
- 256×256、3-band UInt16/checksum fixture 的 882 tasks 在 1/294/588 个完成项时连续 SIGKILL，workers=1/4/2，最终以 4 workers 恢复。1,176 个有效文件保持字节和 mtime，全部 1,769 个稳定产物与参考输出一致，计划/split 不变、Validator 通过、SQLite integrity/foreign keys 与中断状态对账通过。debug/release 均实测。
- 八种精确磁盘/数据库状态覆盖首次 attempt 前、半对/临时 TIFF、完整文件对但未提交数据库、FAILED/PLANNED、可读像素/类别/地理参考损坏、残缺 Manifest/stats、已发布 dataset 未登记 run 成功和 nodata SKIPPED 遗留。明确与实际 syscall 间 SIGKILL 区分；损坏项重做、有效项不重写、元数据重新汇总均核对通过。
- 实际 SIGKILL 后改变 seed 并重新规划，或保持大小/mtime 原位改变源样本，旧 checkpoint 均拒绝复用；上下文 marker 和所有 checkpoint 文件摘要不变。恢复原始配置/来源后继续运行，完整产物对照和 Validator 通过。
- 实际验证：97 项全目标回归、Clippy -D warnings、fmt/diff/禁止输出宏、release CLI/examples 构建通过；新增十项 release 恢复测试通过。OTLP 沙箱回环端口拒绝后在沙箱外完整重跑退出 0。详情见 [P3.5 验证](p3.5-validation.md) 和 [两种构建的矩阵证据](evidence/p3.5-recovery-matrix.json)。
- 限制/TODO：G:/F: 原始路径在沙箱外均 ENOENT，没有本步真实规模恢复/RSS/checksum 成本验收；进程 SIGKILL 和精确持久化状态模拟不等于断电或介质故障，Windows 矩阵未验证。Phase 3 及第一版 DoD 不宣称完成；保留各阶段真实数据出口，后续功能步骤为 P4.1，开始前另行说明。

### 2026-10-03：系统库动态链接 binary 与 Ubuntu 22.04 CI

- 按用户新增要求完成分发/兼容性工作；开始前说明动态链接、发行版 ABI、构建与运行容器、模块、验收及限制，本轮不启动 P4.1。CI 分别在 Ubuntu 22.04/24.04 原生库环境构建 x86_64 release，检查 ELF GDAL/SQLite 和 glibc 要求，打包许可证/说明/构建信息/SHA-256 并上传 artifact；新运行容器下载校验，实际执行混合 3/4/5 波段流水线。
- `build.rs` 根据 gdal-sys 报告的系统版本启用 Int8/Int64/UInt64 API，修复 GDAL 3.4 编译；提取和 Validator 保留旧库支持的原始 dtype/值与严格元数据检查。重试测试改用实际 TIFF 来源，避免旧 MEM 默认 scale/offset 表示差异干扰半对文件清理测试。
- 实际验证：22.04 与本地 24.04 各 97 项全目标回归、Clippy、release 与混合波段流水线通过；22.04 产物最高要求 GLIBC_2.35，24.04 为 GLIBC_2.38。22.04 tar.gz 在另一套无 Rust/开发库环境中 SHA-256/帮助/版本及 170 patch 的 dry-run/提取/Validator/恢复通过。fmt/diff/Python/YAML/Bash/actionlint 通过，Rust 禁止输出宏无匹配。详见 [binary 分发与验收记录](binary-distribution.md)。
- 限制/TODO：GitHub 远端 workflow 及 24.04 干净运行容器的实际验收待 CI。只覆盖 x86_64 和对应原生 GDAL ABI，真实数据压力及此前阶段出口仍保留 TODO，不宣称 Phase 3/第一版完成。

### 2026-10-03：P1.1/P1.3 精确 RGB 多对一映射扩展

- 按已说明的单 seam 计划实施，不启动 Phase 4。保留每类 `rgb` 作为 metadata/display 与输入主色，新增可选 `rgb_aliases`，默认为空且为空时不序列化。每类 alias 排序后参与内容哈希，顺序等价配置保持同一身份；新增/删除/编辑/跨类重分配 alias 均改变身份。ID/name 原契约不变，主色及所有 alias 全局唯一，重复/冲突直接失败。
- 仅扩展 Label cache 的 RGB 查表构造；普通 RGB/RGBA 和 Adam7 按行/pass-window 解码不变，alpha 继续忽略，未知 RGB 精确报错，无整图 buffer。既有配置哈希校验贯穿 cache/scan/plan/Manifest/Validator/恢复，`classes.json` 保存规范排序后的 alias，histogram/valid ratio 只计 canonical class。Image 像素、split、日志/SDK 和依赖没有改变。
- 新增 `examples/gfice-three-class.toml`：land 黑=0，water 绿=1，ice 青主色与蓝/白/品红/黄/红 alias=2；valid classes water+ice、0.25/0.1 阈值、512 patch、4096 unit、512 m guard、80/10/10 seed7、augmentation none。路径是待替换的通用目录，不声称已验证真实输入、配准或业务 split 可行性。
- 实际验证：3 个新增配置测试与 3 个新增集成测试通过；覆盖旧序列化/哈希、所有重复冲突、alias 顺序与修改身份、8 色在普通及 Adam7 RGB/RGBA 下的相同 0/1/2 像素、透明未知色失败、cache/plan 安全复用与失效、canonical `[48,2,14]` histogram 和 0.25 阈值等号、dry-run/run/独立 Validator、classes metadata/Parquet/交付逐像素对照。原 UInt16 测试增加主色和 alias 均映射 ID256。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --locked --offline -- -D warnings`、`cargo test --all-targets --locked --offline` 均通过；全目标 103 项（43 library、3 Clap、52 CLI/GDAL、3 OTLP、2 examples），本轮 OTLP 未受 loopback 限制。release CLI/examples 构建、两个示例 check-config、diff 检查通过，旧示例 hash 保持 `0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37`。详细命令、临时日志与验收证据见 [RGB alias 验证记录](p1-rgb-aliases-validation.md)。没有暂存、提交、推送、SSH 或远端部署操作。
- 主 agent 后续复核：代码和下游消费者检查、6 个新测试、fmt/diff 通过；在既有 Ubuntu 22.04 bubblewrap 环境（GDAL 3.4.1）重跑 103 项、Clippy、release/ELF 与 170-patch 混合波段 runtime smoke 全部通过，产物最高要求 glibc 2.35。只读服务器检查确认 x86_64/glibc 2.35/GDAL 3.4.1、测试目标目录不存在，未写服务器或部署；未额外启动 reviewer。用户随后授权提交/推送并使用 GitHub Actions 构建，远端 CI 结果须单独核对。
- 限制/TODO 与下一步：本次仅完成合成正确性与本地 ABI 验证；真实 8 色数据兼容性/配准/CRS、512 m guard 下空间 split 和生产规模 RSS/吞吐仍 TODO。此前 Phase 2/3 真实数据出口与 Phase 4/第一版 DoD 保留 TODO，不宣称阶段完成。下一步推送后检查 GitHub Actions 的 22.04 artifact 和 runtime gate；服务器上传及正式提取仍待审核，真实业务执行须使用已核实的输入路径及适用米制规划 CRS。

### 2026-10-04：P1 精度修复 — JSON f64 roundtrip 与严格 Validator

- 用户批准的单 seam 跟进，实施计划已说明，不启动 Phase 4。主 agent 报告旧提交 `15d92bf` 的 Actions `37121041321` 通过后，获批服务器提取 852 tasks：818 交付（713/39/66）、34 nodata 拒绝；随后独立 Validator 在真实 patch 上失败，完整数据集验收 **FAILED/TODO**。只读诊断确认 Label/cache 像素与 `[19683,1177,241284]` histogram 一致，但候选正确 ratio `242461/262144 = 0.9249153137207031` 经默认 serde_json 解析后在 frozen plan 变为 `0.9249153137207032`，差 1 ULP。服务器失败产物保持冻结，本 worker 仅读本地证据，无 SSH/部署或真实重跑。
- 主 agent 随后提供全量只读审计：852 frozen-plan rows 中 **86 个 ratio 不匹配**（train61/test15/val10）；SQLite 为 818 COMPLETED + 34 SKIPPED，Validator run FAILED。实体数据集为 818 对 patch 文件，约 1,515,435,117 bytes；此为主 agent 的真实证据，不是本 worker 新测量或验收。问题不止首个失败 patch，不能只换 parser 重验旧数据或修补一行；继续冻结失败证据，单独批准部署后必须 fresh planning/output。
- 仅在 `Cargo.toml` 为锁定的 serde_json 1.0.151 启用 `float_roundtrip`；Cargo.lock/软件版本/JSON schema 不变，不改任何生产 Rust 模块。Validator 整数统计与 ratio 严格相等、源/计划/恢复身份校验不放宽；不编辑历史 plan/stats/Manifest/output，不新增自动迁移。RGB/alpha/未知色、windowed IO、Image 像素、split、Clap/tracing/SDK 不变。
- 新增 3 个数值测试：真实分数 bit-level typed/Value roundtrip、逐个 sweep 全部 262145 个 `k/262144`（不积累记录）、正负/地理量级/次正规/极值及确定性位型。新增 512² 实际流水线测试，以三幅隔离小场景满足既有三路正比例契约，检查全部 8 色 alias 的真实 histogram、原始 candidate/frozen plan、typed/Value、Parquet 与实际 Label 整数推导 ratio 位完全一致；dry-run/extract/run/独立 Validator/已登记输出恢复通过，真实 1 ULP ratio、histogram 与 Label 像素的合成篡改仍失败。未新增 val/test=0 支持。
- 修改前新增 3 个数值测试与流水线测试均按预期失败（exit101），保留日志；修复后 targeted/debug/release 回归通过。`cargo fmt --all -- --check`、Clippy all-targets locked/offline `-D warnings`、全目标 107 项测试（含既有多 split/alias/恢复/OTLP）、release CLI/examples build 均通过；两个示例配置哈希保持旧值，Cargo.lock 无变动。精确命令与 `/tmp/uhr-float-roundtrip-*.log` 见 [JSON 精度修复验证与兼容性记录](json-float-roundtrip-validation.md)。
- 兼容性/TODO：config/source hash 格式不变；新的 JSON 解析也修正几何数值，fresh plan bytes/边界判断可能与旧错误解析不同，plan SHA 和 checkpoint 身份仍严格绑定。旧 plan 已写入 `.7032` 不会被新 parser 自动修正，匹配 config_hash 不等同于数值正确。受影响任务必须保留旧 work/output/checkpoint 与证据，用 **独立新 work/output 路径** 重扫、重规划、提取、校验，禁止历史数值/哈希修补或将新 plan 与旧登记输出混用。下一步仅主 agent 审核、获批提交/推送与新 Actions；22/24 ABI/runtime、单独批准的服务器部署与真实 fresh rerun/完整 Validator 仍 TODO。既有阶段出口和第一版 DoD 不宣称通过。

### 2026-10-20：P1/P3 训练统计补充

- 实施前已说明统计口径、提取/恢复/Validator 接入、共享波段声明、内存预算、兼容性与验收计划；不启动 Phase 4。新增 `training_stats.rs`，基于成功交付的 Train 基础切片计算逐波段 count/mean/总体 std/min/max，以及共同有效影像像素上的全部 canonical 类别频数。Val/Test、拒绝切片和增强样本不参与；原始数值不缩放，排除任一波段 nodata/mask/NaN/Inf，保持原有 patch 接受策略。
- 使用已有切片重读校验的原 dtype 缓冲，Welford 累计、按固定 patch 顺序 Chan 合并；任务摘要进入原有有限队列，掩码不进入队列。重试仅合并成功摘要，恢复重新复核并汇总有效文件对，损坏对的部分摘要重置。预算纳入掩码、摘要、按场景累计和报告空间；不宣称实际 RSS 硬上限。
- 始终输出 `metadata/training_stats.json`，`stats.json` 引用、SQLite 登记 SHA-256；默认仅每场景统计，可用 `[training_statistics].band_names` 显式声明统一顺序和语义后输出全局 Train 参数。声明非空唯一、发现时检查波段数，参与内容哈希；未声明保持旧哈希。常量波段 std=0、不可直接标准化；空总体输出 null 而非伪造默认值。统计使用 f64，明确大整数精度限制。
- Validator 从实际交付 Train 文件独立重建掩码与统计，固定顺序下逐字段严格比较；未放宽已有像素、ratio、空间或恢复身份校验。dry-run 明确标记未计算。已登记旧输出缺失统计时须经恢复复核补建；受 JSON 精度问题影响的旧计划仍必须保留，并在独立新 work/output 路径重跑。
- 实际验证：全目标 117 项、Clippy `-D warnings`、fmt/diff、release CLI/examples 构建通过；6 项新增集成测试 debug/release 均通过。覆盖掩码/非有限值/零值/常量/空总体、Train 拒绝项排除、背景类别、原始 scale/offset 口径、跨场景加权、1/2/4 workers 字节一致、恢复不重写有效对且不重复计数、mean 相差 1 ULP 及 std/count 篡改拒绝；只改 Val/Test 像素后 fresh-path 重跑，Train 参数完全不变。原有 SIGKILL 矩阵纳入新文件对照；新增数据集级 `NODATA_VALUES` tuple-mask 测试先复现输出丢失元数据造成的统计不一致，再补齐元数据保留及严格核验，生成和恢复通过。本地 GDAL 3.8.4 release 170-patch 混合 3/4/5 波段 smoke 与恢复通过。两个示例配置哈希不变。详见 [训练统计与验证记录](training-statistics.md)。
- 限制/TODO 与下一步：未进行真实数据、生产规模 RSS/吞吐、Ubuntu 22.04/GDAL 3.4 或远端 CI/部署验收，未提交或推送；此前阶段出口继续保留 TODO。下一步是用户审核本次原子变更；业务执行前确认真实波段名称、顺序与数值单位，再选用合适的配置和独立工作/输出路径。

### 2026-10-30：P1/P3 Manifest 双方向 GSD 补充

- 用户确认保持原始栅格、不重采样，只在最终 Manifest 提供 GSD；实施前说明逐 patch 中心测距、双方向米制字段、提取/恢复/Validator 接入、CRS/轴顺序与 schema 兼容风险及验收方法。不启动 Phase 4。
- 新增 `src/gsd.rs`，从完整 GeoTransform 得到 patch 中心两侧各半像元的列、行端点，转换到源 CRS 自身的地理坐标系并按其椭球计算测地线距离。显式处理轴顺序和角度单位；每个 worker 的当前场景复用变换。直接声明依赖树已有的 `geographiclib-rs 0.2.7`，无新系统依赖。
- `metadata/manifest.parquet` 新增非空 Float64 `gsd_x_m`、`gsd_y_m`，完成行和 Image nodata 拒绝行均填入数值；schema 元数据记录版本 2、方法、算法版本、单位和中心/端点定义。原始 Image/Label 像素、CRS、候选/计划/split、配置哈希不变。恢复重建相同字段，复核后复用有效 TIFF。
- Validator 在原有地理参考核验后，从交付 TIFF 的实际变换和尺寸复算完成行 GSD；拒绝行从源窗口复算。比较容差为 `max(1e-6 m, 预期值 × 1e-8)`；非有限、非正或超差值失败，原有像素、ratio 和空间约束不变。旧 Manifest 缺列或方法元数据时明确拒绝；保留原配置、源、计划、工作及登记上下文后重新 extract 可补建元数据，不采纳未登记目录。
- 实际验证：本地 GDAL 3.8.4 下 fmt、all-targets/all-features Clippy `-D warnings`、全目标 124 项测试、5 项 release GSD 单元测试、2 项 release GSD CLI 测试、rustdoc 和 diff 检查通过。覆盖两种 CGCS2000 WKT、纬度变化、旋转/倾斜、投影尺度、非米/非度单位、非 WGS84 椭球、非法输入、完成/拒绝行 GSD 和方法元数据篡改拒绝。1/4 workers 恢复 Manifest 字节一致，源与输出像素、有效 TIFF 的内容/mtime、冻结计划及训练统计不变；旧 schema 补建不重写有效 TIFF。详见 [GSD 字段与验证记录](manifest-gsd.md)。
- TODO 与下一步：真实 37 场景新 Manifest、Ubuntu 22.04/GDAL 3.4.1 和生产规模测距成本待验证。本轮未提交、推送或操作服务器；下一步是用户审核本次原子变更，既有阶段出口及第一版完整验收状态保持不变。

### 2026-10-31：123 景无标签预训练扩展

- 用户要求把 123 景及其附带 mask 按无标签数据处理，并确认单个 `pretrain` 集、保留全部地域和原始波段/dtype。实施前说明独立命令与配置、512×512 无重叠窗口、边缘舍弃、0.1 nodata 阈值、GSD、串行有界缓冲、恢复及验收方案；现有监督程序和旧数据入口保留。
- 新增 `src/pretrain/`、三个 Clap 子命令及独立 `pretrain-1` Manifest。计划只读取 Image 元数据，冻结窗口和哈希；提取读取 Image 自身 nodata/mask，不读取外部 `_mask.tif`，保留全部原始像素、波段属性和地理参考。工作与输出进程锁、来源/策略/路径身份、逐文件源像素复核和元数据重建支持恢复。共享栅格窗口函数保持监督路径的原有语义。
- 本机 GDAL 3.8.4 和隔离 Ubuntu 22.04 / GDAL 3.4.1 均通过全部 131 项测试，新增 7 项无标签专项测试；fmt、Clippy `-D warnings`、rustdoc 和 diff 检查通过。Byte 三波段均为 Undefined 的颜色元数据经回归 fixture 验证，采用 GDAL 原生窗口 CreateCopy 保留显式 Undefined，并执行同一严格校验。
- 服务器 123 景冻结 23,418 个完整窗口，交付 18,231 个 TIFF，拒绝 5,187 个 nodata 超限窗口；122 景有交付，另 1 景不足完整窗口。3/4/5/8 波段切片分别为 784/4,705/7,332/5,410，总量约 36.21 GiB。提取、两次完整 Validator 和完整输出恢复均通过，18,231 个 TIFF 的内容和修改时间、18,235 个文件内容摘要及冻结计划不变；首次因颜色元数据检查停止前的 3,229 个有效 TIFF 也全部复用。
- 外部 PyArrow 检查全部 Manifest 和计划，GDAL C API 检查全部交付文件地理参考并完整抽查 219 个窗口的像素/mask/波段属性，PROJ geod 复算 46,836 个 GSD 距离，最大绝对差异约 2.476e-9 米。输入目录全部 248 个文件的完整 SHA-256、大小和修改时间保持一致，原安装程序及旧链接不变。独立测量记录在 [无标签服务器验收](remote-unlabelled-pretrain-validation.md) 和 [机器记录](evidence/remote-unlabelled-pretrain-validation.json)。
- 本次数据交付和串行扩展验收完成，代码与文档保留在工作树，未提交或推送。TODO：无标签 worker/任务规模资源矩阵、生产 CLI checksum 模式成本与物理波段语义确认；既有 Phase 2/3 出口、Phase 4 和第一版剩余门槛继续待完成。

### 2026-11-01：P1/P3 预训练统计与公共元数据对齐

- 用户要求补齐 mean/std 和必要元数据，并同步修正服务器数据集。修改前说明有标注契约逐项对照、共享累计器/有效性口径、公共 Manifest、恢复补建、服务器备份、全部 TIFF 保留和独立验收方案。默认保持配置哈希、冻结计划和 patch ID，不启动 Phase 4。
- `training_stats.json` 统计成功交付的 `pretrain` 基础切片，复用原始值、共同有效 mask、Welford/Chan、总体 std 和常量/空总体标记；默认逐景，显式共享通道声明才汇总全局。标签类别和未执行的空间划分字段为空。`pretrain-2` 对齐全部公共列、原始 CRS 下窗口包围框和基础/增强来源；统计文件补齐单一 split 像素/基础/增强计数、NoData 分档和训练统计引用，数据集与运行文件补齐 schema 和来源配置。
- 本机 GDAL 3.8.4 与隔离 Ubuntu 22.04/GDAL 3.4.1 均通过全部 139 项测试；fmt、all-targets/all-features Clippy `-D warnings`、rustdoc 和 diff 检查通过。新增 8 项覆盖可手算统计、有效性/非有限值、加权/空/常量总体、逐字段公共契约、1 ULP 篡改拒绝和旧元数据补建不重写 TIFF；同源像素经过两个入口后逐波段统计严格一致。详见 [对齐与验证记录](pretrain-statistics-alignment.md)。
- 服务器从已登记输出恢复补建并通过完整 Validator，交付仍为 18,231 个 TIFF / 5,187 个拒绝。122 景、586 个波段总体含 4,775,951,978 个共同有效像素、排除 3,195,286 个像素。独立精确整数统计审核全部交付像素，mean/std 最大绝对差异为 3.593e-11 / 1.615e-11；全部 23,418 行原有 21 列不变，34 个公共列对齐，93,672 个包围框数值差异为零。全部 TIFF 的 SHA-256/大小/mtime、原配置/上下文/计划/ID、248 个输入文件的完整摘要和原安装/链接保持不变；访问说明已更新。元数据补建 3,510.42 秒、峰值 RSS 935,416 KiB，完整 Validator 1,185.08 秒、925,792 KiB，详见上述记录与 [机器证据](evidence/pretrain-statistics-alignment.json)。
- 本次统计和服务器修正验收通过。TODO：worker/任务规模/存储布局、checksum 成本及物理通道语义等验收门槛。

### 2026-11-23：地理分块 split 模式

- 背景：123 景同一河段多时相数据在 `plan` 失败，原因是所有场景足迹相交后被并查集合并为一个场景组，`spatial_unit` 模式把多场景组视为一个不可拆分原子，原子数 1 < 3。实施前已说明交付行为、修改文件、原子粒度、哈希兼容、validator 适配判断及风险。
- 新增可选 `spatial.mode = "geographic_block"`，必须同时给出有限正数 `block_width_m`/`block_height_m`；`spatial_unit` 模式下出现这两个字段会被拒绝。规划 CRS 平面按原点对齐的半开网格 `[k·w, (k+1)·w)` 分块，以除法后按精确乘积校正的方式求块号，因此边界中心稳定归入右/上侧块。空间单元按规划足迹包围框中心归块；同一块内所有场景的单元构成一个原子，块内按单元 ID 排序计算中心，结果与扫描顺序无关。原子排序、比例前缀分配、完整 patch footprint guard 与空 split 报错全部复用。
- 粒度选用空间单元而非候选：split_assignment、extraction 和 validator 都依赖“单元 → split”一一对应。跨块边界的单元整体归入中心所在块，与其他 split 单元的相交或 guard 冲突由既有 guard 拒绝。单元尺寸超过块尺寸时输出 WARN。
- 兼容：新字段为 `Option` 并 `skip_serializing_if`，旧配置的策略 JSON 和哈希逐字节不变，固定哈希测试覆盖显式与隐式 `spatial_unit`。`UnitAssignment` 仅在本模式下多一个 `block_id` 字段，出现在 plan.json 和 split.json 中；`scene_group_id` 仍为重叠组 ID，Manifest 列不变。Validator 的跨 split 检查本来就是两两比较已交付 patch 的完整足迹，不依赖场景组，因此无需改动。
- 验证：单元测试覆盖配置解析/拒绝/哈希、半开边界与 0.7 m 网格边界、单元乱序与种子确定性、多时相重叠场景形成 ≥3 原子、跨块 guard 拒绝和同地多日期不互斥；CLI 测试用两景完全重叠的 64×64 场景跑通 scan → plan → extract → validate-base，确认两日期同块同 split。
- 限制/TODO：切换模式需要重新 scan；块尺寸应明显大于单元足迹加 guard，否则 guard 损失较大；真实 123 景的比例和 guard 损失尚未验证。

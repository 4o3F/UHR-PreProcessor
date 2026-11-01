# 预训练统计与公共元数据对齐

## 交付内容

无标签模式保留单个 `pretrain` 集，统计成功交付的基础切片。原始波段、dtype、像素、mask、CRS、GeoTransform、冻结窗口和 patch ID 保持不变。输出契约与命令见 [无标签预训练](unlabelled-pretraining.md)。

| 文件 | 公共契约与预训练取值 |
| --- | --- |
| `metadata/training_stats.json` | schema 1、Welford/Chan、总体标准差、原始数值、共同有效 mask、逐波段 count/mean/std/min/max、常量/空总体标记、来源指纹和 dtype；scope 为 `completed_pretrain_base_patches` |
| `metadata/manifest.parquet` | `pretrain-2`，包含有标注 Manifest 的全部公共列，名称、类型和顺序一致，另附波段布局元数据；新增原始 CRS 下完整窗口包围框和 `synthetic=false` |
| `metadata/stats.json` | 候选、计划、完成、拒绝、逐景和单一 split 计数；split 像素数、基础/增强切片数、NoData 十档分布、训练统计引用 |
| `metadata/dataset.json` | schema、来源场景与指纹映射、窗口策略、配置哈希、计划摘要和 `retain_all` 空间政策 |
| `metadata/run.json` | schema、软件版本、配置/计划来源、来源指纹模式、资源参数、固定 128 行批次和串行执行设置 |

统计排除任一波段的 nodata、无效 mask、NaN 或无穷值。合法零值保留，不应用 scale/offset，不按 dtype 最大值缩放。拒绝窗口不进入统计，所有有效像素按数量加权。没有共享通道声明时只生成逐场景统计，`global_train=null`；显式声明须确认所有输入的物理通道顺序和原始值单位兼容。

标签路径、标签覆盖率/类别、未执行的场景组/空间单元划分、增强来源字段为空；训练统计中的 `class_policy=not_applicable_unlabelled`，类别直方图和比例为空。常量波段 std 为零，空总体的统计量为空，二者均标记不能直接标准化。

## 恢复与校验

对已登记的旧输出，保留原配置、来源、工作目录和相邻登记文件，执行 `pretrain` 重建元数据。有效 TIFF 逐个复核后复用，默认配置哈希、计划和 patch ID 保持不变。新版 `validate-pretrain` 要求完整统计文件和 `pretrain-2`，从交付像素独立重建统计，严格比较报告，并检查包围框、GSD、来源、文件集和运行配置。

## 本地验证

本机 GDAL 3.8.4 和隔离 Ubuntu 22.04 / GDAL 3.4.1 均执行 `cargo test --all-targets --locked --offline`，各 139 项通过。本机另执行 `cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features --locked --offline -- -D warnings`、`cargo doc --no-deps --locked --offline` 和 `git diff --check`，均通过。服务器兼容 release 动态依赖 `libgdal.so.30`，最高要求 GLIBC_2.35。

新增 8 项集成测试覆盖：手算共同有效总体；显式 mask、nodata、NaN、无穷值与合法零值；原始 scale/offset 口径；拒绝项排除；常量/空总体；跨场景像素加权；共享布局校验；mean 一 ULP、std/count 和引用篡改拒绝；公共 Manifest 字段及 GSD 方法元数据；旧 21 列 Manifest 补建；恢复保持 TIFF 字节/mtime 和计划不变。同一批像素分别经过监督和预训练流程，逐场景数量与全部逐波段统计严格一致，split 报告字段及比例分档定义一致。

## 服务器验证

2026-11-01，服务器以原配置和已登记工作目录执行完整输出恢复补建，再执行 `validate-pretrain`，均退出 0。原元数据和专用程序已备份，访问入口及同名 README 链接保持不变：`/data/lhx/datasets/unlabelled-pretrain-123-20261031`。现有有标注安装程序没有替换。汇总见 [机器证据](evidence/pretrain-statistics-alignment.json)。

交付仍为 18,231 个 TIFF、5,187 个 NoData 拒绝，Manifest 共 23,418 行；122 景、586 个波段总体纳入统计。共同有效像素为 4,775,951,978 个，排除像素 3,195,286 个。文件总数为 18,236，总量 38,878,292,946 bytes。通道物理语义尚未声明，`global_train=null`。

完整 Validator 从来源和交付窗口比较像素、mask、波段属性、地理参考和过滤结果，复算 GSD、包围框、计数及训练统计。独立 PyArrow 审核全部行：原有 21 列逐值不变，34 个公共列及 GSD 方法元数据对齐；全部 93,672 个包围框数值与源仿射变换计算结果完全相同。

独立 GDAL C API 与私有 NumPy 2.2.6 审核全部交付像素；源数据实际为 Byte/UInt16，使用精确整数和、平方和及有理数总体方差，独立于 Welford 累计器计算参考值。586 个波段总体的计数、min/max、常量及可标准化标记完全一致；mean 最大绝对差异为 `3.5925040720030665e-11`，std 为 `1.6143530956469476e-11`，小于 `rel_tol=1e-9, abs_tol=1e-7`。公共统计头和单一 split 字段与有标注报告对齐。服务器系统 Python 包未改动。

更新前后全部 18,231 个 TIFF 的 SHA-256、大小和修改时间一致。原配置文件、登记上下文、冻结计划和 patch ID 不变。输入目录全部 248 个文件、69,579,625,061 bytes 的完整 SHA-256、大小和修改时间一致；原安装程序和原数据链接不变。训练统计文件 SHA-256 为 `6c985a93a751ad794c0e902652c59d5c7374e2f2ca899335c191da83409ec98e`，Manifest 为 `08d4eaba255315403bc5ff260a600efc3996e67df29df53c01ac06e241f0e326`。

## 版本与进程资源

部署产物基于 `7afca9ac377d9042a48a049e9f353cd4a55beeea` 的未提交扩展工作树，Rust/Cargo 源码摘要为 `b6bbc8509ea6208603bbe274062e56599b8175a377ddda017220192f18bc5667`，二进制 SHA-256 为 `c32291ee37022d517ff71cb79624eeb7ae1d30008e2b8613df8f6aec9cb0ea48`。配置仍为 1 worker、2048 MiB 准入预算和 768 MiB GDAL cache。

使用 GNU time 外部记录，遥测 SDK 关闭，未重置 OS cache。数据位于 ntfs3 文件系统；更新后切片摘要检查使用四个有界读取线程和冻结窗口顺序，两个摘要耗时不用于比较业务处理速度。资源记录不写入 `run.json`。

| 操作 | 耗时（秒） | 峰值 RSS（KiB） | 退出码 |
| --- | ---: | ---: | ---: |
| 输入完整 SHA-256，更新前 | 1,585.61 | 31,980 | 0 |
| 既有切片摘要快照 | 3,479.07 | 46,080 | 0 |
| 小样本元数据补建 / Validator | 27.53 / 1.18 | 83,520 / 83,420 | 0 / 0 |
| 全量元数据补建 | 3,510.42 | 935,416 | 0 |
| 完整 Validator | 1,185.08 | 925,792 | 0 |
| 更新后切片摘要检查 | 12.80 | 107,480 | 0 |
| 独立全像素整数统计 | 403.82 | 75,044 | 0 |
| 输入完整 SHA-256，更新后 | 1,233.28 | 32,768 | 0 |

本次统计和服务器数据修正验收通过。TODO：物理通道语义确认、worker/任务规模/存储布局资源矩阵和生产 CLI checksum 重复读取成本；既有 Phase 2/3/4 与第一版其余门槛按实施计划继续执行。

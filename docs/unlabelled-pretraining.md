# 无标签预训练数据处理

## 输入与窗口策略

无标签模式直接读取原始影像，输出单个 `pretrain` 集。它使用独立配置和 Manifest，不需要类别映射、语义标签或监督数据的空间划分计划。

发现阶段只扫描 `input.images_dir` 顶层的 `.tif` / `.tiff`，忽略文件名 stem 以 `_mask` 结尾的文件，比较时不区分大小写。Image 自身的 GDAL 有效性 mask、逐波段 nodata 和 TIFF `.msk` / `.aux.xml` 附属文件仍参与有效像素判断或来源指纹。目录内其他文件不参与提取。

窗口从各景左上角开始，横纵步长分别等于窗口宽高，不重叠，舍弃不完整边缘。`plan-pretrain` 只读取影像元数据并冻结完整窗口，不解码影像像素；`pretrain` 按冻结顺序读取窗口，剔除 nodata 比例大于 `max_nodata_ratio` 的窗口，比例等于阈值时保留。任一波段的有效性 mask 或 nodata 判定无效，该像素即为无效。

输出保存来源的全部波段、顺序、dtype、像素、波段描述、颜色解释、scale/offset、nodata、有效性 mask、CRS 和窗口 GeoTransform，不进行重采样、归一化或波段选择。每景必须具有 CRS、可逆 GeoTransform 和统一的波段 dtype。三个颜色解释均为 Undefined 的 Byte 波段使用 GDAL 原生窗口 CreateCopy 路径，在 TIFF 内显式保存 Undefined；其他布局使用共享的类型化窗口写入。两种路径都经过相同的源像素和元数据校验。

当前空间策略固定为 `retain_all`：保留所有输入地域，输出不划分 Val/Test，也不对既有监督数据集的评估区域实施排除。此策略写入 Manifest 元数据和数据集来源记录。

## 配置与命令

以 [配置示例](../examples/unlabelled-pretrain.toml) 为起点，设置输入、输出、工作目录。相对路径以配置文件所在目录为基准，三个目录不得相互包含。配置拒绝未知键；监督模式的类别、Label、split 和 augmentation 配置不适用于此入口。

```sh
target/release/uhr-preprocessor plan-pretrain --config pretrain.toml
target/release/uhr-preprocessor pretrain --config pretrain.toml
target/release/uhr-preprocessor validate-pretrain --config pretrain.toml
```

`plan-pretrain` 写出 `work.root/pretrain-context.json`、`pretrain-plan.jsonl` 和 `pretrain-plan-summary.json`。计划摘要包含候选数量、场景数量和计划 SHA-256；小于完整窗口的场景保留在来源目录中，提取统计会列出其 ID。也可以直接执行 `pretrain`，由它建立初始计划。

当前实现只接受 `performance.workers = 1`，内存预算和 GDAL cache 参数单位为 MiB。Manifest 每 128 行写入一个批次和 row group；发现目录、来源元数据和 Parquet footer 也计入准入估计。配置上限为 10,000 景、250,000 个完整候选、256 个波段、8192 × 8192 窗口以及每景 16 KiB 元数据。预算估计覆盖当前串行实现的缓冲区，进程实际资源应通过独立测量确认。

默认 `fingerprint_mode = "metadata"` 记录规范路径、大小和修改时间，并覆盖 `.msk` / `.aux.xml`。`checksum` 模式额外读取来源内容并计算 SHA-256。输入影像目录、输出/工作路径、来源记录、指纹模式和内容策略变化都会阻止恢复。

## 输出契约

```text
output.root/
  pretrain/images/<patch_id>.tif
  metadata/manifest.parquet
  metadata/dataset.json
  metadata/stats.json
  metadata/run.json
```

Manifest schema 为 `pretrain-1`，数据类型为 `unlabelled_pretraining`。每个完整候选恰好一行，按稳定的场景 ID、窗口行列顺序排列。字段包括策略哈希、来源 ID/指纹、patch ID、像素窗口、波段数量/dtype/元数据、CRS、GSD、nodata 比例、状态、拒绝原因和图像路径。`split` 固定为 `pretrain`，`label_path` 全部为空。成功行为 `COMPLETED`；过滤行为 `REJECTED`，原因 `REJECTED_IMAGE_NODATA`，不交付图像。

`gsd_x_m` / `gsd_y_m` 使用来源椭球，在 patch 中心沿列、行方向各取相距一个像素的端点，计算椭球测地线距离，单位 `m/pixel`。完整仿射变换和源 CRS 坐标转换参与计算。方法与 [监督 Manifest 的 GSD 定义](manifest-gsd.md) 一致。

`dataset.json` 保存全部来源场景、原始 GeoTransform/CRS、波段描述、指纹、窗口策略、配置哈希和计划哈希。`stats.json` 保存总候选数、交付数、nodata 拒绝数、过小场景和逐景计数。此模式不推断物理波段语义，也不生成跨传感器归一化参数；训练读取器应按确认后的波段布局组织批次。`run.json` 保存软件版本、模式、策略/计划来源和预算参数；运行指标继续由 OpenTelemetry SDK 记录与导出。

## 恢复与独立校验

工作目录和输出目录分别持有进程锁。首次运行拒绝接管已存在、未经登记的输出或工作内容。上下文注册后，程序重新发现来源并比较冻结记录，检查完整计划哈希；提取和校验结束时再次比较来源记录。

提取先写入输出父目录中的 checkpoint，单个 TIFF 经完整写入和源像素比较后原子改名，全部处理完后发布输出目录。恢复时会把已发布输出移回 checkpoint，完成后重新发布；恢复期间输出目录暂不提供访问。已有切片必须通过尺寸、dtype、像素、mask、nodata、scale/offset、颜色解释、波段描述和地理参考检查后才复用，有效切片的内容和修改时间保持不变。缺失、损坏或不匹配的切片重新生成，Manifest 和统计从来源与冻结计划重建。

`validate-pretrain` 独立重开来源和交付 TIFF，重新计算过滤结果，逐行比较 Manifest 与预期窗口，检查来源像素、波段属性和空间参考，并按交付 GeoTransform 复算 GSD。它还检查额外/缺失文件、统计和数据集来源记录。GSD 误差阈值为 `max(1e-6 m, expected × 1e-8)`；任何失败返回非零退出码。

## 验证记录

本地执行 `cargo test --all-targets --locked --offline`，131 项测试通过；`cargo clippy --all-targets --all-features --locked --offline -- -D warnings`、`cargo fmt --all -- --check`、`cargo doc --no-deps --locked --offline` 和 `git diff --check` 通过。新增 7 项专项测试覆盖 3/4/5/8 波段与 UInt8/UInt16、旋转仿射、忽略损坏外部 mask、nodata 拒绝、完整窗口不足、GSD/统计/计划篡改、额外文件、来源变化、策略变化、无登记输出拒绝、有效切片不重写、损坏切片重建和 SIGKILL 后恢复。损坏压缩像素的 fixture 验证了计划命令不解码影像数据。三波段 Byte fixture 还验证了 Undefined 颜色解释、波段描述和有效切片不重写。

Ubuntu 22.04 / GDAL 3.4.1 同样通过全部 131 项测试。服务器 123 景生成 18,231 个切片，完整提取、两次独立 Validator、完整输出恢复、全源 SHA-256 前后核对和外部 GDAL / PROJ 审核通过；实际参数、数值和资源测量见 [服务器验收](remote-unlabelled-pretrain-validation.md)。TODO：worker/任务规模资源矩阵、生产 CLI checksum 模式重复读取成本，以及物理波段语义确认。

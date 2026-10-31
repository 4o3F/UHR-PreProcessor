# Manifest 中的逐 patch GSD

日期：2026-10-30。本次在最终 `metadata/manifest.parquet` 中增加每个基础 patch 的双方向地面采样间距，保持原始影像、Label、CRS、候选筛选、空间划分和配置哈希不变。没有增加重投影栅格或重采样步骤。

## 字段与计算定义

| 字段 | Parquet Arrow 类型 | 定义 | 单位 |
| --- | --- | --- | --- |
| `gsd_x_m` | 非空 `Float64` | patch 中心处沿列递增方向跨越一个像元的椭球面距离 | 米/像元 |
| `gsd_y_m` | 非空 `Float64` | patch 中心处沿行递增方向跨越一个像元的椭球面距离 | 米/像元 |

x、y 对应栅格列、行方向。计算使用完整 GeoTransform，包含旋转和倾斜分量；两方向距离均为正值。字段记录参考椭球上的局部采样间距，未进行地形高度修正。

像素坐标以栅格左上角外边界为原点，patch 的源栅格中心为：

```text
column = pixel_x + width / 2
row    = pixel_y + height / 2
```

对于中心 `(column, row)`，沿列方向取 `(column - 0.5, row)` 和 `(column + 0.5, row)`，沿行方向取 `(column, row - 0.5)` 和 `(column, row + 0.5)`。四个点通过 GeoTransform 转成源 CRS 坐标，再转换到源 CRS 自身的地理坐标系。坐标变换使用传统 GIS 轴顺序，显式换算目标地理坐标系的角度单位；使用该坐标系的椭球长短半轴构建 GeographicLib 测地线算法，计算每组端点之间的距离。

该定义对经纬度和投影输入一致：经纬度输入的距离随 patch 所处纬度变化，投影输入包含投影尺度变形和线性单位换算。以北纬 40.8°、经纬方向均为 `0.000008°` 的采样间距为例，`gsd_x_m` 约为 0.675112，`gsd_y_m` 约为 0.888400。实际行值使用各 patch 自身的中心位置。

Image nodata 超限而拒绝的 Manifest 行也保留 GSD，其来源为该任务的源窗口。当前实现仅交付基础 patch；未来 synthetic patch 的 GSD 需根据其实际变换定义。

## Schema 元数据

Parquet 的 Arrow schema metadata 保存下列键值，读取时可从文件 schema 获取：

| 键 | 值 |
| --- | --- |
| `uhr.manifest.schema_version` | `2` |
| `uhr.gsd.method` | `ellipsoidal_geodesic_at_patch_center` |
| `uhr.gsd.algorithm_version` | `1` |
| `uhr.gsd.unit` | `m/pixel` |
| `uhr.gsd.reference` | `source_crs_ellipsoid` |
| `uhr.gsd.axes` | `x=column,y=row` |
| `uhr.gsd.center` | `pixel_x + width/2, pixel_y + height/2; outer-corner pixel coordinates` |
| `uhr.gsd.endpoints` | `center +/- 0.5 pixel along each axis` |

使用 `parquet` Rust crate 读取时，文件 schema 可从 `ParquetRecordBatchReaderBuilder::schema()` 取得。当前依赖版本返回的数据 batch 不保留文件级 schema metadata，重写文件时应保留 builder 中的 schema。

## 提取、恢复与校验

`src/gsd.rs` 实现计算；`src/extraction.rs` 为每个 worker 的当前场景复用坐标变换和椭球。计算只使用空间元数据和 patch 位置，不增加 Image 像素读取，也不依赖规划 CRS。原有有限 Manifest 批次与固定顺序汇总继续使用，重试失败时清理对应 worker 上下文。

`validate-base` 先执行原有源指纹、计划、像素和地理参考检查，再使用实际交付 TIFF 的 GeoTransform 和尺寸重新计算 GSD。其 CRS 已与源影像核对，因此测距上下文可以按场景复用。拒绝行使用源影像的 GeoTransform 和任务窗口复算。两个方向分别比较，容差为 `max(0.000001 m, 预期值 × 0.00000001)`，用于容纳源窗口坐标与输出局部坐标计算中的浮点舍入差异。原有像素、类别统计和 ratio 校验不变。

缺少必要 CRS、缺少椭球、无效坐标、退化仿射变换，以及非有限或非正距离均报错。Manifest 的距离超出比较容差，或字段/schema 方法元数据不符，也会校验失败；错误包含阶段上下文，逐行数值错误包含 patch ID。

旧 Manifest 缺少 GSD 列或新 schema 元数据时，Validator 明确报告 schema 不符。保留原配置、源文件、冻结计划、工作目录和输出旁的登记文件，执行：

```sh
uhr-preprocessor extract --config path/to/original.toml
uhr-preprocessor validate-base --config path/to/original.toml
```

已登记输出通过原有恢复检查后重建 Manifest 和统计元数据；有效 TIFF 文件对复核后直接复用。未登记目录和源/计划不匹配的恢复上下文仍被拒绝。既有 JSON 精度兼容性要求继续适用，见 [精度验证记录](json-float-roundtrip-validation.md)。

## 实际验证结果

本地环境为 GDAL 3.8.4。`geographiclib-rs 0.2.7` 已在原依赖树中，本次将其声明为直接依赖，未新增依赖包版本或系统依赖。

| 验证命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --all-targets --all-features --locked --offline -- -D warnings` | 通过 |
| `cargo test --all-targets --locked --offline` | 124 项通过：52 library、3 CLI 参数、61 流水线、3 JSON 数值、3 遥测、2 examples |
| `cargo test --release --locked --offline --lib gsd::tests` | 5 项通过 |
| `cargo test --release --locked --offline --test discover_cli gsd::` | 2 项通过 |
| `cargo doc --no-deps --locked --offline` | 通过 |
| `git diff --check` | 通过 |

新增 5 个计算单元测试和 2 个 CLI 流水线测试，并扩展已有 Manifest 写读测试。覆盖范围如下：

- EPSG:4490 与实际数据采用的另一种 CGCS2000 WKT；北纬 38.5°、40°、40.8°、41° 的距离与独立椭球曲率公式相符。
- 旋转及倾斜 GeoTransform、同一源栅格不同位置、源窗口与输出局部坐标的一致性。
- 投影尺度因子、英尺单位，以及 grad 角度单位和非 WGS84 球面。
- 非有限中心、无效纬度、退化变换及不支持的局部 CRS 明确失败。
- 两种 CGCS2000 输入均完成真实 CLI 的小型合成栅格 run、extract 恢复和独立校验；列、行距离逐行与独立局部公式比较，确认同场景不同纬度使用不同 GSD。
- 完成行和 nodata 拒绝行的两个 GSD 列分别篡改为零、负值、NaN、无穷大和偏差 0.01 米，均被 Validator 拒绝；修改计算方法元数据同样失败。
- 1 worker 首次生成与 4 workers 恢复后的 Manifest 字节一致；已交付 Image/Label TIFF 内容和修改时间、源 TIFF 内容、冻结计划及训练统计保持不变。逐波段比较源窗口与输出像素一致。
- 在合成已登记输出中移除两个 GSD 列和 schema 元数据，Validator 拒绝；重新 extract 后恢复完整 Manifest，TIFF 内容和修改时间不变。
- 完整回归包含跨 split 空间检查、多 dtype/波段、RGB 映射、训练统计及 SIGKILL 恢复矩阵，全部通过。

## 限制与下一步

TODO：在真实 37 场景输出上生成新 Manifest 并复核 GSD 分布；验证 Ubuntu 22.04/GDAL 3.4.1 环境，以及生产规模下增加测距后的耗时和内存。上述结果来自本地合成数据和现有回归，本轮未操作服务器、提交或推送。下一步是用户审核本次 Manifest 原子变更；既有 Phase 2/3 出口、Phase 4 和第一版完整验收要求保持原状态。

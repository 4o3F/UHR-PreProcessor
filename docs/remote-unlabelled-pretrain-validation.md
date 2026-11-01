# 123 景无标签预训练服务器验收

日期：2026-10-31。输入为 `/data/lhx/datasets/标注数据_原图mask_123景_20261005`，在独立目录中按无标签数据处理。配置与输出契约见 [无标签预训练](unlabelled-pretraining.md)，汇总证据见 [机器记录](evidence/remote-unlabelled-pretrain-validation.json)。

## 范围与版本

用户选择全部输出为 `pretrain`、保留全部地域及原始波段、顺序和 dtype。使用 512×512 无重叠网格，舍弃不完整边缘，nodata 比例阈值 0.1，不重采样、不归一化、不生成标签或增强。123 个外部 `_mask.tif` 不参与规划、过滤或交付；影像自身的有效性 mask 和逐波段 nodata 参与过滤。

新增 `plan-pretrain`、`pretrain`、`validate-pretrain` 与独立配置和 Manifest。计划只读取 Image 元数据，提取按已核对哈希的冻结窗口执行，串行处理且按 128 行写入 Parquet。配置为 1 worker、2048 MiB 准入预算和 768 MiB GDAL cache，生产来源指纹使用 `metadata`，另外执行全文件 SHA-256 前后核对。

本次程序从未提交工作树构建，基础提交为 `2968d3cf18d6e8ba80079400ebba7bc000525f1c`，源码摘要 `bb327ef4a0ae63523ab147433f724578c49b262b3de49a4ccf2a7e234cdf212b`。Ubuntu 22.04 / GDAL 3.4.1 隔离环境和本机 GDAL 3.8.4 均通过全部 131 项测试；执行 `cargo fmt --all -- --check`、`cargo clippy --all-targets --all-features --locked --offline -- -D warnings`、`cargo doc --no-deps --locked --offline` 和 `git diff --check`，均通过。新程序独立保存在任务目录，原安装程序保持不变。

二进制 SHA-256 为 `215f226332978cba89a87f09fe69ed27a6730fcbe0c9807ed1ba2a8d63055626`，动态链接 `libgdal.so.30`、`libsqlite3.so.0`，最高依赖 `GLIBC_2.35` 接口。新增 7 项专项测试覆盖混合波段/dtype、过滤、篡改、来源/策略变化、元数据保留、完整输出恢复、损坏重建及 SIGKILL 后恢复。

## 完成交付

| 项目 | 结果 |
|---|---:|
| 来源影像 | 123 景，69,500,087,564 bytes |
| 完整窗口 / Manifest 行 | 23,418 |
| 成功切片 | 18,231 |
| nodata 超限拒绝 | 5,187 |
| 有切片交付的场景 | 122 |
| 因全部窗口被过滤而无交付的场景 | 0 |
| 数据量，含元数据 | 38,877,020,923 bytes，约 36.21 GiB |
| TIFF / 全部文件 | 18,231 / 18,235 |

| 存储布局 | 成功切片 |
|---|---:|
| 3 波段 Byte / UInt8 | 784 |
| 4 波段 UInt16 | 4,705 |
| 5 波段 UInt16 | 7,332 |
| 8 波段 UInt16 | 5,410 |

`T49TCE_20250306T033641_TCI_20250306_pxcrop.tif` 没有完整的 512×512 窗口，在来源和过小场景统计中保留记录。训练批次应在存储布局内继续按确认后的物理波段名称、顺序和单位组织。

访问入口为 `/data/lhx/datasets/unlabelled-pretrain-123-20261031`，指向 `/data/lhx/uhr-tests/unlabelled-123-pretrain-UA0umgG3/dataset`。同名 `.README.md` 入口提供使用说明，旧数据集入口保持不变。

Manifest schema 为 `pretrain-1`，kind 为 `unlabelled_pretraining`，全部 `split=pretrain`，`label_path` 全空。配置内容哈希为 `dc1c239f3368530ed671de934fe95e9e5b7342772007d220415c61cebec5a866`；冻结计划 SHA-256 为 `c3077c91814e9c9080c4d07334496df924029b3890b07980e6c6b8e08f606512`；Manifest SHA-256 为 `f5d4580544a20b0d77354ef93f87efc722dbc2f4eca65255d9f750051d6fe718`。

## 校验与恢复

执行顺序为 `plan-pretrain` → `pretrain` → `validate-pretrain` → 完整输出恢复 `pretrain` → `validate-pretrain`，最终各步均退出 0。两次 Validator 逐切片比较来源像素、mask、波段属性、地理参考、Manifest 和统计。恢复前后全部 18,235 个文件的大小和 SHA-256 一致，18,231 个 TIFF 的修改时间一致，冻结计划摘要保持不变。

初次提取在一景三波段 Byte 影像上因颜色元数据不匹配退出 1：来源三个颜色解释均为 Undefined，类型化 GeoTIFF 写入将首波段声明为 Gray。增加回归 fixture 复现后，无标签入口对该布局使用 GDAL 原生窗口 CreateCopy，在 TIFF 内保留显式 Undefined，继续执行原有严格像素/元数据检查。修复后复用失败 checkpoint 中的 3,229 个有效 TIFF，其 SHA-256、大小和修改时间全部保持不变。

独立 PyArrow 26.0.0 审核全部 23,418 行，与冻结计划逐行比较，并重建 ID、状态、来源、逐景计数和存储布局统计。独立 GDAL C API 检查全部 18,231 个实际交付文件的尺寸、GeoTransform 和 CRS，另对 219 个来源窗口完整比较像素、mask、nodata、颜色解释、波段描述及 scale/offset，全部通过。

PROJ `geod -I` 独立复算全部 46,836 个 GSD 距离，覆盖两组来源椭球参数，最大绝对差异为 `2.4760660188860584e-9` 米。成功切片列方向 GSD 范围为 `[2.000674675956345, 16.270462340159785]`，行方向为 `[2.0006746790809555, 16.27046233925426]`，单位 `m/pixel`。

输入目录全部 248 个文件共 69,579,625,061 bytes，前后完整 SHA-256、大小和修改时间一致，覆盖全部原始 TIFF、外部 mask 和其他顶层文件。原安装二进制摘要保持 `ce6ec390ef0439228ffaa19cfbeb234a1449ee74645fa775a004fa112a6eb4c0`，原有数据集链接目标保持一致。

## 资源记录与待验证项

使用 GNU time 单独记录，未重置 OS cache，遥测 SDK 关闭；运行指标未回写到 `run.json`。

| 命令 / 检查 | 耗时（秒） | 峰值 RSS（KiB） | 退出码 |
|---|---:|---:|---:|
| plan-pretrain | 0.29 | 56,320 | 0 |
| 初次提取，颜色元数据检查中止 | 204.63 | 887,596 | 1 |
| 修复后接续 checkpoint 提取 | 1,417.60 | 936,316 | 0 |
| 首次 validate-pretrain | 653.06 | 888,952 | 0 |
| 完整输出恢复 | 602.06 | 900,896 | 0 |
| 再次 validate-pretrain | 510.16 | 890,800 | 0 |
| 外部全源 SHA-256，处理前 | 317.26 | 31,256 | 0 |
| 外部全源 SHA-256，处理后 | 85.86 | 31,004 | 0 |
| 独立 GDAL / PROJ 审核工具 | 51.45 | 1,558,048 | 0 |

当前无标签实现固定串行。TODO：worker/任务规模资源矩阵、CLI checksum 模式重复读取的生产成本，以及用于训练分组的物理波段名称、顺序和单位确认。既有 Phase 2/3 出口与 Phase 4 的其余验收要求继续按实施计划执行。

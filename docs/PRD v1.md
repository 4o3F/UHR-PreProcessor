# 遥感语义分割数据预处理工具 PRD

**文档状态**：Draft v1.1  
**目标读者**：算法工程师、遥感工程师、Rust 工程师、数据工程师、模型训练工程师  
**产品形态**：命令行工具（CLI）+ 配置文件驱动的离线数据预处理流水线  
**核心实现语言**：Rust  
**主要栅格能力依赖**：GDAL / GeoTIFF 生态  

---

## 1. 背景

当前原始遥感语义分割数据集具有以下特点：

- `images/` 下为超大尺寸多光谱 TIFF 遥感影像；
- 单张影像通常大于 `10000 × 20000` 像素；
- TIFF 包含 GeoTransform，可用于将像素坐标映射到真实地理空间；
- `labels/` 下为与影像一一对应的 RGB PNG 标签；
- RGB 颜色与语义类别之间存在固定映射关系；
- 并非所有区域都具有足够训练价值，因此需要基于指定的 `valid classes` 过滤候选 patch；
- 模型训练要求固定尺寸 patch，第一阶段目标尺寸为 `512 × 512`；
- 数据量大、单图尺寸大，不允许依赖整图读入内存的实现；
- 数据具有明显空间自相关性，不能在 patch 级别随机划分训练集、验证集和测试集，否则容易造成空间数据泄露；
- 服务器具有多核 CPU，需要充分利用并行计算能力，同时必须限制内存占用和随机 I/O。

因此需要开发一套专用于大规模遥感语义分割数据集的预处理工具，将原始大图转换为可直接用于模型训练的小块数据集，同时保证：

1. 数据筛选规则明确、可复现；
2. Train / Validation / Test 之间存在可靠的空间隔离；
3. 不破坏多光谱影像的数据类型、波段和辐射信息；
4. 标签被标准化为 class-index 格式；
5. 流程可并行、可恢复、可审计；
6. 所有输出 patch 都可追溯回原始影像和原始空间位置；
7. 可选生成训练集预增强样本，并保持增强来源、参数和空间 lineage 可追溯。

---

# 2. 产品目标

## 2.1 核心目标

本工具需要完成以下完整流程：

1. 自动发现并校验 TIFF 图像和 PNG 标签配对关系；
2. 从 TIFF 影像读取 GeoTransform / CRS 等空间信息；
3. 将 RGB PNG Label 转换为单通道 class-index 栅格，并继承对应 TIFF 的地理参考；
4. 基于固定 patch 网格扫描候选区域；
5. 根据指定 `valid classes` 的像素比例筛选训练价值不足的 patch；
6. 在真实地理空间或其对应的像素空间中建立 Spatial Unit；
7. 以 Spatial Unit 或 Scene Group 为最小单元划分 Train / Validation / Test；
8. 在不同 split 之间建立 Guard Band，避免近邻区域空间泄露；
9. 仅针对最终被接受的 patch 读取多光谱 TIFF 数据；
10. 使用流式、有限内存、多线程方式并行执行；
11. 可选仅对 Train split 执行离线预增强，包括几何、尺度和光谱增强；
12. 输出标准化训练数据集、Manifest、统计信息和运行状态；
13. 对最终数据集执行空间泄露校验及完整性校验。

---

## 2.2 次要目标

系统设计应为后续以下功能预留扩展能力：

- 非 `512 × 512` patch；
- 非等步长 sliding window；
- 多套 valid class 策略；
- 类别均衡采样；
- rare-class oversampling；
- k-fold spatial cross validation；
- 多时相影像；
- cloud / nodata / quality mask 筛选；
- 不同空间划分策略；
- 训练数据集增量更新；
- 对象存储或远程 GeoTIFF 输入；
- 更高级的 ClassMix / CutMix 等多样本增强策略。

第一版不要求实现上述全部能力，但核心数据模型和模块边界不得阻碍未来扩展。

---

# 3. 非目标

第一版本工具不负责：

- 模型训练；
- 训练阶段在线数据增强的实际执行；
- Normalize / Standardize；
- 波段归一化；
- DN → Reflectance 转换；
- 图像色彩增强；
- 几何配准；
- Label 人工修正；
- 自动类别合并或标签语义推断；
- 模型推理；
- 将多光谱影像转换为 8-bit RGB 可视化图。

基础 patch 提取阶段应保持原始影像信息不变；任何增强样本必须作为独立 synthetic sample 输出，不得覆盖基础 patch。

---

# 4. 核心设计原则

## 4.1 先规划，后提取

系统必须将：

- “哪些 patch 应该存在”；
- “patch 属于哪个 split”；

与：

- “如何从 TIFF 高效读取并写出这些 patch”；

进行架构隔离。

即整体系统分为：

```text
Dataset Planner
      ↓
Extraction Plan
      ↓
Raster Extraction Engine
```

禁止将 split、筛选逻辑和 TIFF I/O 深度耦合。

---

## 4.2 Label 优先

Candidate 筛选阶段应尽可能只读取 Label，不读取多光谱 TIFF 像素。

只有通过：

- valid class 筛选；
- spatial split；
- guard band；

的 patch，才允许进入最终 Image Extraction。

---

## 4.3 先空间划分，再生成训练 patch

Train / Validation / Test 必须首先在原始大图空间中完成划分。

禁止：

```text
先切所有 512×512 patch
→ 随机打乱
→ 再做 train/val/test split
```

因为即使 patch 不重叠，相邻区域仍高度空间相关。

---

## 4.4 流式处理

系统任何阶段都不得要求：

```text
将完整超大 TIFF 影像加载进 RAM
```

所有大规模 Raster 读取必须使用 window / block 级方式。

---

## 4.5 可复现

相同：

- 原始数据；
- 配置；
- seed；

必须产生完全相同的：

- candidate 集合；
- split；
- patch ID；
- 输出目录结构；
- manifest。

线程调度顺序不得影响数据集结果。

---

# 5. 输入数据规范

## 5.1 推荐目录

```text
original/
├── images/
│   ├── scene_001.tif
│   ├── scene_002.tif
│   └── ...
└── labels/
    ├── scene_001.png
    ├── scene_002.png
    └── ...
```

默认通过 basename 配对：

```text
images/scene_001.tif
labels/scene_001.png
```

未来可以支持显式 mapping manifest。

---

## 5.2 Image 要求

Image 文件应满足：

- GeoTIFF 或 GDAL 可读取的 TIFF；
- 多波段；
- 支持 `UInt8 / UInt16 / Int16 / UInt32 / Float32` 等常见 Raster dtype；
- 应保留波段顺序；
- 应包含有效 GeoTransform；
- 推荐包含 CRS；
- 可以包含 nodata；
- 不要求 Image 本身必须是 tiled TIFF，但工具应检测其 block organization。

---

## 5.3 Label 要求

Label 为 RGB PNG：

```text
RGB Color → Semantic Class
```

例如：

```text
[255, 0, 0]   → building
[0, 255, 0]   → vegetation
[0, 0, 255]   → water
[0, 0, 0]     → background
```

系统中不存在专门的 `unlabeled / ignore` 区域定义。

Label 中所有颜色必须满足：

- 位于 class mapping 中；或
- 被配置明确声明为非法颜色并触发失败。

第一版本默认未知颜色属于数据错误。

---

# 6. Class 与 Valid Class 定义

## 6.1 Class Mapping

配置文件必须定义：

```text
RGB → class_id
```

class_id 应连续，例如：

```text
0 = background
1 = building
2 = road
3 = water
4 = vegetation
```

输出 Label 不继续使用 RGB，而转换为单通道 class-index。

---

## 6.2 Valid Classes

本工具不单独维护 `unlabeled` 概念。

Candidate 是否具有训练价值，直接依据用户指定的：

```text
valid_classes
```

定义。

例如：

```text
valid_classes = [building, road, water]
```

对于一个 patch：

```text
valid_pixels = Σ pixels whose class ∈ valid_classes
```

然后计算：

```text
valid_ratio = valid_pixels / total_pixels
```

候选 patch 满足：

```text
valid_ratio >= min_valid_ratio
```

才允许进入后续流程。

---

## 6.3 非 Valid Class 的语义

不在 `valid_classes` 中的类别并不意味着：

- unknown；
- unlabeled；
- 数据错误。

它们仅在当前 dataset generation policy 中被视为：

```text
非目标区域 / 非有效训练内容
```

因此工具需要同时保留：

```text
完整 class histogram
valid_ratio
```

而不能在 Label 转换阶段直接丢弃其他类别。

这样未来只需改变 `valid_classes` 配置即可重新生成 dataset plan。

---

# 7. Label 标准化与地理参考继承

## 7.1 设计目标

原始 Label 是 RGB PNG，本身通常没有 GeoTransform。

但 Image TIFF 已包含：

- width / height；
- GeoTransform；
- CRS；

因此在 Label Canonicalization 阶段，工具必须从对应 Image TIFF 中读取空间元数据，并将其写入内部 class-index Label Raster。

---

## 7.2 Label 转换流程

```text
RGB PNG Label
      +
对应 TIFF GeoTransform / CRS
      ↓
Class-index Georeferenced Raster
```

推荐内部缓存格式：

```text
UInt8 / UInt16
Single Band
Tiled GeoTIFF
Lossless Compression
```

输出例如：

```text
.cache/
└── labels/
    ├── scene_001.class.tif
    ├── scene_002.class.tif
    └── ...
```

---

## 7.3 Label 转换校验

转换前必须验证：

```text
image.width  == label.width
image.height == label.height
```

若不一致，默认直接失败。

第一版不自动执行：

- resize；
- reprojection；
- warp；
- resampling。

语义 Label 禁止使用插值缩放自动修复尺寸错误。

---

## 7.4 RGB 映射

RGB 建议编码为：

```text
0xRRGGBB
```

并进行 exact lookup。

禁止使用：

- 最近颜色；
- 色差容忍；
- 抗锯齿自动猜测。

检测到未知颜色应报告：

- scene；
- RGB 值；
- pixel count；

并终止或按照显式配置决定处理策略。

---

# 8. Dataset Discovery

运行开始时扫描所有源文件并生成 Scene Metadata。

每个 Scene 至少记录：

```text
scene_id
image_path
label_path
width
height
bands
dtype
block_width
block_height
compression
nodata
geotransform
crs
world_bbox
source_size
source_mtime
source_checksum / fingerprint
```

其中 `scene_id` 必须稳定，不依赖文件扫描顺序。

---

# 9. Candidate Patch Generation

## 9.1 默认 Patch Grid

第一版本默认：

```text
patch_width  = 512
patch_height = 512
stride_x     = 512
stride_y     = 512
```

即默认 patch 不重叠。

未来允许：

```text
stride < patch_size
```

但空间泄露策略必须仍以完整 patch footprint 为基础。

---

## 9.2 Edge Policy

默认：

```text
discard_partial
```

例如剩余：

```text
300 × 512
```

则不生成 patch。

未来可提供：

```text
pad
```

但第一版不作为默认行为。

---

## 9.3 Candidate Metadata

每个候选 patch 生成轻量记录：

```text
candidate_id
scene_id
pixel_x
pixel_y
width
height
world_bbox
valid_pixel_count
valid_ratio
class_histogram[]
```

Candidate 阶段不得写出多光谱 image patch。

---

# 10. Valid Class 筛选

## 10.1 基本规则

对每个 patch：

```text
N = width × height
V = Σ class ∈ valid_classes 的像素数
valid_ratio = V / N
```

筛选规则：

```text
valid_ratio >= min_valid_ratio
```

否则 Candidate 状态：

```text
REJECTED_LOW_VALID_RATIO
```

---

## 10.2 Class Histogram

无论 patch 是否最终被接受，Planner 阶段建议保留：

```text
class_histogram[class_id]
```

至少对通过第一阶段筛选的 patch 保留完整 histogram。

该数据后续用于：

- split class balance；
- dataset statistics；
- sample weighting；
- rare class 分析；
- 数据审计。

---

## 10.3 高性能统计扩展

第一版允许直接按 Label window 读取并统计。

后续如果 candidate 数量极大，可增加：

- per-class integral image；
- block-level histogram cache；
- raster overview；

用于快速计算 window class count。

该优化不应改变外部行为。

---

# 11. Spatial Unit

## 11.1 目的

Spatial Unit 是 Dataset Split 的最小空间分配单元。

Patch 不直接参与随机 split。

设计目标：

```text
多个空间相邻 patch
        ↓
属于同一个 Spatial Unit
        ↓
Spatial Unit 整体分配到一个 split
```

---

## 11.2 默认形式

第一版支持规则网格 Spatial Unit。

例如：

```text
patch = 512 × 512
spatial_unit = 4096 × 4096 px
```

等价于：

```text
8 × 8 patch cells
```

Spatial Unit Size 必须配置化。

---

## 11.3 地理空间表示

由于 TIFF 含 GeoTransform，Spatial Unit 除 pixel bbox 外必须保存：

```text
world bbox / polygon
```

若 CRS 为投影坐标系，可直接使用地理距离。

若 CRS 为经纬度坐标系，涉及 guard distance 时应：

- 转换到适合距离计算的投影；或
- 使用明确的地理距离计算策略。

第一版必须避免简单将经纬度度数当作米。

---

# 12. Scene Group

## 12.1 目的

不同 TIFF 文件可能：

- 相邻；
- 重叠；
- 覆盖同一地区；

因此不能默认认为：

```text
不同 TIFF == 独立空间样本
```

---

## 12.2 Grouping

Discovery 阶段应根据 Scene footprint 建立空间关系。

至少检测：

```text
overlap
```

可选检测：

```text
distance < threshold
```

高度重叠或属于同一区域的 Scene 可归入：

```text
scene_group_id
```

在启用 scene-level split 时，同一个 Scene Group 必须整体进入同一个 split。

---

# 13. Train / Validation / Test Split

## 13.1 基本要求

Split 的目标比例配置化，例如：

```text
train = 0.80
val   = 0.10
test  = 0.10
```

比例是优化目标，不要求像素级完全精确。

---

## 13.2 支持的 Split Mode

第一版建议提供三种模式。

### Mode A：Scene Split

```text
scene / scene group → split
```

适用于具有大量独立地理区域的数据集。

### Mode B：Region Split

对单张或少量超大遥感影像划分连续区域：

```text
North / South
West / East
```

适用于大型正射影像。

### Mode C：Spatial Unit Split

将 Spatial Unit 作为最小分配单位。

这是默认推荐模式。

---

# 14. Split Planner

## 14.1 Split Planner 输入

每个 Spatial Unit 至少具有：

```text
spatial_unit_id
scene_group_id
geometry
candidate_count
accepted_candidate_count
class_histogram
valid_pixel_count
```

---

## 14.2 Split Planner 优化目标

Planner 应尽量同时满足：

### Dataset Size Balance

```text
actual split ratio ≈ configured ratio
```

### Class Distribution Balance

各 split 的类别分布尽可能接近全局分布。

### Spatial Compactness

同一 split 尽量形成较连续空间，而不是棋盘式交替。

### Minimal Boundary

减少不同 split 之间的边界长度，从而减少 guard 丢弃的样本。

---

## 14.3 禁止棋盘式 Hash Split

禁止简单使用：

```text
hash(spatial_unit_id) % N
```

得到如下空间分布：

```text
train val train val
val train val train
```

这种划分虽然 deterministic，但不能有效控制空间自相关。

---

## 14.4 推荐规划策略

第一版不要求复杂整数规划。

推荐：

```text
Seed Selection
     ↓
Region Growing
     ↓
Greedy Assignment
     ↓
Local Swap / Adjustment
```

Planner 必须 deterministic，并受全局 seed 控制。

---

# 15. Guard Band

## 15.1 目的

即使 Spatial Unit 不跨 split，边界两侧仍可能存在高度相似的地物。

因此不同 split 之间必须存在：

```text
Guard Band
```

Guard Band 内不生成训练 patch。

---

## 15.2 Guard Distance

配置优先支持真实空间距离，例如：

```text
guard_distance = 500 m
```

同时可以支持 pixel-based 配置：

```text
guard_pixels = 1024
```

若同时提供，必须定义明确优先级，推荐真实空间距离优先。

---

## 15.3 Patch Acceptance

不能只根据 patch center 判断 split。

最终 patch 必须满足：

```text
完整 patch footprint
⊂
对应 split 的 safe region
```

如果 patch 与：

- 其他 split；
- guard zone；

发生相交，则拒绝。

Candidate 状态示例：

```text
REJECTED_GUARD_BAND
REJECTED_CROSS_SPLIT_BOUNDARY
```

---

# 16. Extraction Plan

Split Planner 完成后，生成不可变 Extraction Plan。

每条任务至少包含：

```text
patch_id
scene_id
split
pixel_x
pixel_y
width
height
world_bbox
class_histogram
valid_ratio
output_image_path
output_label_path
```

Extraction Engine 只消费该 Plan，不再决定样本是否属于哪个 split。

---

# 17. Raster Extraction Engine

## 17.1 Image Window Read

对于每个最终 patch，仅使用 window 读取：

```text
x_offset
y_offset
width
height
```

禁止整图解码。

---

## 17.2 波段与 dtype

Image 输出必须默认保持：

- 原始 band count；
- 原始 band order；
- 原始 dtype；
- 原始 pixel values；
- 对应 patch GeoTransform；
- 原始 CRS。

不进行训练归一化。

---

## 17.3 Patch GeoTransform

若原图 GeoTransform 为：

```text
GT
```

则 patch 输出必须根据：

```text
pixel_x
pixel_y
```

计算新的 patch GeoTransform。

因此每个输出 Image 和 Label 均可独立映射回真实地理坐标。

---

## 17.4 Label Window Read

Label 从 canonical class-index raster 中按完全相同的 pixel window 读取。

必须保证：

```text
image_patch.width  == label_patch.width
image_patch.height == label_patch.height
image_patch.geospatial footprint == label_patch footprint
```

---

# 18. Image Nodata 检查

Label valid 筛选之后，Image Extraction 阶段仍需要支持 Image nodata 过滤。

可配置：

```text
max_nodata_ratio
```

例如：

```text
max_nodata_ratio = 0.10
```

若：

```text
nodata_pixels / total_pixels > threshold
```

则拒绝 patch。

状态：

```text
REJECTED_IMAGE_NODATA
```

最终 manifest 必须记录原因。

---

# 19. 并行模型

## 19.1 总体原则

并行主要由 Rust 层控制。

默认建议：

```text
Rust worker parallelism = N
GDAL internal threads   = 1
```

避免外层和 GDAL 内层同时大规模并行导致 oversubscription。

---

## 19.2 Worker Dataset Handle

不建议大量线程共享单一 GDAL Dataset handle 进行随机 RasterIO。

推荐：

```text
worker-local Dataset handle
```

或：

```text
source-chunk task
```

由 worker 打开一次 source dataset 后处理多个连续 patch。

---

## 19.3 Task Granularity

推荐 Extraction Task 粒度：

```text
scene_id
+
spatially contiguous patch chunk
```

例如：

```text
同一 scene
同一组 tile rows
多个相邻 accepted patches
```

避免：

```text
每个 patch 独立 open/close TIFF
```

也避免完全无序的随机 window 调度。

---

# 20. I/O Locality

Extraction Plan 在执行前应优先按：

```text
scene_id
pixel_y
pixel_x
```

排序或分块。

目的：

- 降低 seek；
- 提高 OS page cache 命中；
- 提高 GDAL block cache 命中；
- 减少 TIFF block 重复解压。

---

# 21. Bounded Pipeline 与内存控制

## 21.1 禁止无限任务缓存

系统必须使用 bounded queue 或等价 backpressure 机制。

禁止生产线程无限提前读取 patch 数据。

---

## 21.2 Memory Budget

推荐配置：

```text
memory_budget_gb
```

系统根据：

```text
width
height
bands
bytes_per_sample
```

估算每个任务的内存权重。

实际 in-flight patch 数应由内存预算控制，而不是只依赖固定 queue length。

---

## 21.3 Pipeline

推荐模型：

```text
Planner
   ↓
Bounded Task Queue
   ↓
Raster Workers
   ↓
Bounded Write Queue
   ↓
Writers
   ↓
Manifest / State Writer
```

第一版可以简化，但必须存在 backpressure。

---

# 22. 输出格式

## 22.1 Image Patch

默认输出：

```text
GeoTIFF
```

保留：

- dtype；
- band count；
- GeoTransform；
- CRS；
- nodata metadata。

可使用无损压缩。

---

## 22.2 Label Patch

推荐输出：

```text
Single-band UInt8 / UInt16 GeoTIFF
```

或可选：

```text
Single-channel PNG
```

但如果需要完整空间元数据，GeoTIFF 为默认推荐格式。

---

## 22.3 类别元数据

输出：

```text
classes.json
```

至少包含：

```text
class_id
class_name
rgb
is_valid
```

## 22.4 Synthetic Patch 地理元数据

基础 patch 保留真实 GeoTransform / CRS。

旋转、缩放、仿射等 synthetic patch 不得携带可被误解为真实观测位置的 GeoTransform。其真实来源空间范围仅通过 Manifest 的 `augmentation_source_footprint` / parent lineage 表达。

---

# 23. 可选训练集预增强

## 23.1 目标与边界

预增强为可选阶段，仅作用于 `Train` split。

`Validation / Test` 必须保持基础 patch，不生成增强副本。

增强执行顺序：

```text
Spatial Split
    ↓
Guard Band
    ↓
Base Patch Extraction
    ↓
Base Spatial Validation
    ↓
Optional Train Augmentation
```

增强不得改变原始 split assignment，也不得引入来自 Val / Test safe region 的像素。

---

## 23.2 模式

支持：

```text
none
    不生成预增强样本

offline
    按配置生成固定、可复现的增强样本

hybrid
    仅预生成有限的高价值增强；训练阶段可继续使用轻量随机增强
```

工具本身不负责执行训练阶段在线增强。`hybrid` 模式仅表示离线预增强策略应控制样本膨胀，并允许输出推荐的在线增强元数据。

---

## 23.3 Augmentation Pipeline

增强采用声明式 Transform Pipeline。每个 transform 至少配置：

```text
type
probability / variants
parameters
seed policy
```

增强分为三类：

```text
Geometric
Spectral
Mixing (advanced)
```

第一版重点支持 Geometric 与 Spectral。

---

## 23.4 几何增强

基础能力包括：

```text
horizontal_flip
vertical_flip
rotate_90 / 180 / 270
arbitrary_rotation
scale
translation
shear
combined_affine
```

所有几何增强必须对 Image 与 Label 使用完全一致的空间变换参数。

插值规则固定为：

```text
Image: bilinear / bicubic，可配置
Label: nearest-neighbor
```

禁止对 class-index Label 使用线性或高阶插值。

---

## 23.5 尺度鲁棒性增强

输出训练尺寸保持固定，例如：

```text
512 × 512
```

推荐支持基于源影像窗口的 Field-of-View Scale Augmentation：

```text
source window
    ↓
scale / resample
    ↓
512 × 512 output
```

其中：

- 读取大于基础 patch 的源窗口后缩放到 `512 × 512`，使目标相对变小；
- 读取小于基础 patch 的源窗口后放大到 `512 × 512`，使目标相对变大。

该模式比单纯对已切出的 `512 × 512` patch resize + padding 更能表达真实尺度变化。

任何扩大后的 augmentation source footprint 必须完整位于当前 `Train safe region` 内，否则该增强样本必须舍弃。

---

## 23.6 任意角旋转

支持例如：

```text
rotation_range = [-30°, +30°]
```

边界处理应支持：

```text
center_crop
reflect / constant padding
```

默认推荐 `center_crop` 或读取足够大的 Train-safe source window 后旋转并裁剪，减少人工边界。

旋转产生的 Label 边界不得生成非法 class ID。

---

## 23.7 光谱增强

可选支持：

```text
per-band gain / offset
Gaussian noise
blur
band dropout
```

光谱增强只作用于 Image，不修改 Label。

对于多光谱数据，光谱增强参数必须显式配置，不默认套用 RGB 图像增强参数。

若输出保持整数 dtype，增强后数值必须按目标 dtype 范围执行明确的 clip / cast 策略。

---

## 23.8 高级 Mixing 增强

后续可支持：

```text
CutMix
ClassMix
```

此类样本可能包含多个 source patch，Manifest 必须记录全部 parent patch IDs。

所有 parent patch 必须属于 Train split。

第一版不要求实现。

---

## 23.9 Synthetic Sample 空间语义

增强样本属于 synthetic training sample。

对于旋转、缩放、仿射等改变像素空间关系的增强，不应将增强结果的 GeoTransform 解释为新的真实地理观测。

Manifest 必须保留：

```text
parent_patch_id / parent_patch_ids
source_world_bbox / source_footprints
augmentation_type
augmentation_params
synthetic = true
```

空间泄露检查使用增强样本实际引用的 source footprint，而不是增强后栅格的表观坐标。

---

## 23.10 数据量控制

禁止无约束笛卡尔积式枚举增强组合，例如：

```text
5 scales × 7 angles × 4 flips
```

配置必须支持：

```text
max_augmented_samples_per_parent
max_total_expansion_ratio
```

默认应采用有限离散预增强，将高随机性、低成本增强留给训练阶段在线执行。

---

# 24. 输出目录规范

推荐：

```text
processed/
├── metadata/
│   ├── dataset.json
│   ├── classes.json
│   ├── split.json
│   ├── stats.json
│   ├── run.json
│   └── manifest.parquet
│
├── train/
│   ├── images/
│   └── labels/
│
├── val/
│   ├── images/
│   └── labels/
│
└── test/
    ├── images/
    └── labels/
```

Train 目录可同时包含基础 patch 与 synthetic augmentation patch；二者必须通过 Manifest 字段明确区分，不依赖文件命名推断。

内部运行缓存：

```text
.work/
├── state.sqlite
├── labels/
└── temporary/
```

`.work/` 不属于训练数据集正式交付物。

---

# 25. Patch Naming

建议人类可读 filename：

```text
{scene_id}_x{pixel_x}_y{pixel_y}.tif
```

例如：

```text
scene_001_x005120_y010240.tif
```

Label 使用相同 stem。

增强样本建议追加稳定 augmentation suffix，例如：

```text
scene_001_x005120_y010240__aug_0003.tif
```

同时每个 patch 必须具有稳定 `patch_id`。

patch identity 不应只依赖输出文件名。

---

# 26. Manifest

`manifest.parquet` 是最终数据集的重要组成部分。

每个 patch 至少记录：

```text
patch_id
scene_id
scene_group_id
spatial_unit_id
split

pixel_x
pixel_y
width
height

world_min_x
world_min_y
world_max_x
world_max_y
crs

valid_pixel_count
valid_ratio
class_histogram

image_nodata_ratio

image_path
label_path

source_image_path
source_label_path

synthetic
parent_patch_id / parent_patch_ids
augmentation_type
augmentation_params
augmentation_source_footprint

config_hash
source_fingerprint
```

对于基础 patch，`world_* / crs` 表示其真实地理 footprint。对于 synthetic patch，空间 lineage 以 `augmentation_source_footprint` 为准；不得根据增强后像素布局反推新的真实地理位置。

可选：

```text
processing_timestamp
software_version
run_id
```

---

# 27. Dataset Statistics

最终输出 `stats.json`，至少包含：

## Overall

```text
scene_count
candidate_count
accepted_count
rejected_count
```

## Per Split

```text
patch_count
pixel_count
class_histogram
class_ratio
valid_ratio distribution
nodata_ratio distribution
base_patch_count
augmented_patch_count
augmentation_expansion_ratio
```

## Rejection Reasons

```text
LOW_VALID_RATIO
GUARD_BAND
CROSS_SPLIT_BOUNDARY
IMAGE_NODATA
READ_ERROR
WRITE_ERROR
AUG_SOURCE_OUTSIDE_SAFE_REGION
AUGMENTATION_ERROR
...
```

---

# 28. SQLite State Store

SQLite 用于预处理过程状态，而不是用于存放像素数据。

建议维护：

```text
scenes
label_cache
candidates
spatial_units
split_assignment
extraction_tasks
augmentation_tasks
runs
errors
```

每个 extraction / augmentation task 状态：

```text
PLANNED
RUNNING
COMPLETED
FAILED
SKIPPED
```

---

# 29. 断点恢复

当程序因为：

- 服务器重启；
- 进程退出；
- 单个文件损坏；
- I/O 异常；

中断时，重新执行同一 run 配置后应：

1. 验证 source fingerprint；
2. 验证 config hash；
3. 跳过已完成且输出有效的 patch；
4. 重试 pending / failed tasks；
5. 不重复改变 split assignment。

---

# 30. Determinism

所有决定必须基于稳定输入。

禁止使用：

- 文件系统返回顺序；
- thread completion order；
- 非固定 HashMap iteration order；
- 当前时间；

作为 split 或 patch ID 生成依据。

推荐：

```text
stable sorted scene_id
stable grid coordinates
fixed seed
config hash
```

---

# 31. Config 设计

推荐 TOML 或 YAML。

示例逻辑结构：

```text
[input]
images_dir
labels_dir

[classes]
class_mapping
valid_classes

[patch]
width
height
stride_x
stride_y
edge_policy
min_valid_ratio

[spatial]
mode
spatial_unit_size
scene_group_distance

[split]
train_ratio
val_ratio
test_ratio
seed
guard_distance

[image_filter]
max_nodata_ratio

[augmentation]
mode
max_augmented_samples_per_parent
max_total_expansion_ratio
transforms

[output]
root
image_format
label_format
compression

[performance]
workers
writer_workers
memory_budget
queue_capacity

[state]
resume
state_db
```

---

# 32. Config Hash

所有影响数据集内容的配置必须进入：

```text
config_hash
```

例如：

- class mapping；
- valid classes；
- min valid ratio；
- patch size；
- stride；
- spatial unit size；
- split ratio；
- guard distance；
- seed；
- nodata threshold；
- augmentation mode、transform 参数、增强上限。

仅日志 verbosity 等不影响 dataset 的配置可以排除。

---

# 33. 数据集指纹

需要能够判断：

```text
原始数据是否发生变化
```

至少使用：

```text
path
size
mtime
```

组合生成快速 fingerprint。

可选严格模式使用文件 checksum。

---

# 34. CLI 产品形态

推荐提供阶段化 CLI，同时保留一键执行模式。

逻辑命令：

```text
discover
prepare-labels
scan
plan
extract
validate-base
augment
validate
stats
run
```

其中：

```text
run
```

顺序执行完整 pipeline。

阶段化命令用于：

- debug；
- 大数据集增量处理；
- 单独重跑某阶段；
- 性能 benchmark。

---

# 35. Dry Run

应支持：

```text
dry-run
```

只执行到 Dataset Plan，不写 Image patches。

输出：

```text
候选总数
预计接受数量
split patch 数
class distribution
预计磁盘空间
预计 guard 丢弃量
预计增强样本数量
预计 augmentation expansion ratio
```

Dry Run 对调整：

- min_valid_ratio；
- spatial unit；
- guard；
- split ratio；

非常重要。

---

# 36. Final Spatial Leakage Validator

基础 Extraction 完成后必须重新验证实际输出数据，而不是仅相信 Planner。增强完成后执行最终 lineage 校验。

基础 patch 使用真实地理 footprint；synthetic patch 使用其全部 `augmentation_source_footprint` / parent source footprints。

检查：

```text
Train vs Val
Train vs Test
Val vs Test
```

至少验证：

### No Intersection

不同 split patch footprint 不得相交。

### Guard Distance

不同 split patch 之间距离必须：

```text
>= configured guard_distance
```

如果发现违反：

```text
validation FAILED
```

而非仅 warning。

---

# 37. Image / Label Alignment Validator

随机或全量检查：

```text
image patch pixel window
label patch pixel window
```

必须对应同一：

```text
scene_id
pixel_x
pixel_y
width
height
GeoTransform
CRS
```

GeoTransform 允许浮点误差容差，但必须达到栅格级一致。

上述 GeoTransform / CRS 一致性检查仅针对基础 patch。Synthetic patch 检查 Image / Label 变换参数、输出 shape 和 class-index 合法性，不要求其具有真实 GeoTransform。

---

# 38. 输出完整性校验

每个 `COMPLETED` patch 必须验证：

- image 文件存在；
- label 文件存在；
- image 可被重新打开；
- label 可被重新打开；
- shape 正确；
- band count 正确；
- dtype 正确；
- class ID 范围合法；
- 基础 patch geospatial metadata 正确；
- synthetic patch 不携带误导性的真实 GeoTransform，并具有完整 lineage。

---

# 39. 错误处理

错误分为：

## Fatal Dataset Error

例如：

- image / label 数量无法配对；
- shape 不一致；
- GeoTransform 缺失；
- 未知 Label RGB；
- class mapping 冲突。

默认终止整个 run。

## Recoverable Patch Error

例如：

- 单 patch read 失败；
- write 失败；
- temporary I/O error。

记录 error，并根据 retry policy 重试。

超过 retry 限制后标记 FAILED。

默认最终 pipeline 应返回非零退出码，除非显式允许 partial success。

---

# 40. 日志

日志至少包含：

```text
run_id
stage
scene_id
patch_id
worker_id
error_code
message
```

支持：

```text
INFO
WARN
ERROR
DEBUG
```

大规模运行默认避免每个成功 patch 打一条 INFO，以免日志成为性能瓶颈。

推荐输出阶段级 progress：

```text
scenes: 52 / 100
candidates: 354,221
accepted: 103,492
extracted: 88,103 / 103,492
throughput: patches/s
read MB/s
write MB/s
```

---

# 41. 性能指标

第一版不规定绝对 patches/s，因为性能高度依赖：

- TIFF 压缩；
- TIFF 是否 tiled；
- 波段数；
- dtype；
- NVMe / HDD；
- CPU；
- 输出压缩。

但必须满足：

### 内存稳定

在指定：

```text
memory_budget
```

后，长时间运行内存不能随 patch 数持续增长。

### CPU 可扩展

在 NVMe I/O 不成为瓶颈时，增加 worker 数应能明显提高吞吐，直到 CPU / I/O 饱和。

### 不整图加载

使用性能监控验证不存在单 scene 尺寸级内存峰值。

---

# 42. Source TIFF Organization 检查

Discovery 阶段应报告：

```text
tiled / striped
block size
compression
```

如果数据是低效 striped TIFF，不要求自动转换，但需要输出 warning。

未来可增加：

```text
canonicalize-images
```

将源数据转换为 tiled GeoTIFF cache。

---

# 43. 第一版推荐默认值

建议初始默认：

```text
patch_size        = 512 × 512
stride            = 512 × 512
edge_policy       = discard

label_cache       = tiled class-index GeoTIFF

spatial_unit      = 4096 × 4096 px
split_mode        = spatial_unit

split             = 80 / 10 / 10

workers           = physical CPU cores 附近
GDAL inner thread = 1

resume            = true

augmentation.mode  = none
```

以下参数不应强行给业务默认值，必须由数据集负责人配置：

```text
valid_classes
min_valid_ratio
guard_distance
max_nodata_ratio
```

因为这些参数直接依赖具体任务、GSD 和目标空间尺度。

---

# 44. 推荐内部模块

Rust 项目建议按职责划分为：

```text
config
│
├── discovery
├── geospatial
├── label_codec
├── label_cache
├── candidate_scan
├── spatial_index
├── spatial_unit
├── split_planner
├── guard
├── extraction_plan
├── raster_reader
├── raster_writer
├── augmenter
├── executor
├── state_store
├── manifest
├── validator
├── statistics
└── cli
```

核心要求：

```text
split_planner
```

不直接执行 Image RasterIO；

```text
executor
```

不重新决定 split。

---

# 45. 核心实体模型

## Scene

```text
Scene
├── scene_id
├── image_path
├── label_path
├── raster_metadata
├── geotransform
├── crs
└── footprint
```

## CandidatePatch

```text
CandidatePatch
├── candidate_id
├── scene_id
├── pixel_window
├── footprint
├── valid_ratio
└── class_histogram
```

## SpatialUnit

```text
SpatialUnit
├── spatial_unit_id
├── geometry
├── scene_group_id
├── candidates[]
└── aggregated_class_histogram
```

## SplitAssignment

```text
SplitAssignment
├── spatial_unit_id
├── split
└── safe_geometry
```

## ExtractionTask

```text
ExtractionTask
├── patch_id
├── scene_id
├── pixel_window
├── split
├── image_output
└── label_output
```

## AugmentedSample

```text
AugmentedSample
├── patch_id
├── parent_patch_id / parent_patch_ids
├── augmentation_type
├── augmentation_params
├── source_footprint
├── synthetic = true
└── split = train
```

---

# 46. 数据流

完整数据流：

```text
Original TIFF
     │
     ├──── GeoTransform / CRS ─────────────┐
     │                                     │
     │                                     ▼
Original RGB PNG ────────→ Class Mapping → Class-index Label Cache
                                               │
                                               ▼
                                        Candidate Scan
                                               │
                                               ▼
                                        Valid Filtering
                                               │
                                               ▼
                                       Spatial Unit Build
                                               │
                                               ▼
                                         Split Planner
                                               │
                                               ▼
                                           Guard Band
                                               │
                                               ▼
                                        Extraction Plan
                                               │
                         ┌─────────────────────┴─────────────────────┐
                         ▼                                           ▼
                  TIFF Window Read                           Label Window Read
                         │                                           │
                         └─────────────────────┬─────────────────────┘
                                               ▼
                                         Patch Writer
                                               │
                                               ▼
                                   Base Spatial Validation
                                               │
                             ┌─────────────────┴─────────────────┐
                             │                                   │
                             ▼                                   ▼
                    Train Augmentation                     Val / Test
                             │                                   │
                             └─────────────────┬─────────────────┘
                                               ▼
                                  Manifest + Stats + Validation
```

---

# 47. 关键业务规则总结

以下规则必须视为第一版不可违反的产品约束：

1. Label PNG 与 TIFF 必须 shape 一致；
2. Label class-index cache 必须继承对应 Image TIFF 的 GeoTransform / CRS；
3. 不存在隐式 unlabeled 类；
4. Candidate 筛选只依据明确配置的 `valid_classes`；
5. 非 valid class 不从 Label 中删除；
6. Train / Val / Test 不允许 patch 级随机 split；
7. Spatial Unit 是 split 的基本空间单位之一；
8. 不同 split 之间必须支持 Guard Band；
9. patch 必须完整落在 safe split region 内；
10. TIFF 影像只能 window/block 级读取；
11. 不允许整张超大 TIFF 进入内存；
12. 只有 Planner 接受的 patch 才读取 Image pixels；
13. 多光谱 patch 默认保持原始 dtype / bands / pixel values；
14. Image 和 Label 输出 patch 均应保留可追溯空间信息；
15. 流程必须 deterministic；
16. 流程必须支持断点恢复；
17. 最终必须执行独立 spatial leakage validation；
18. 预增强只能作用于 Train split；
19. 几何增强的 Image / Label 必须共享同一变换参数，Label 仅使用 nearest-neighbor；
20. 尺度增强或其他需要额外源像素的增强，其 source footprint 必须完整位于 Train safe region；
21. synthetic sample 必须保留 parent lineage 和 augmentation parameters。

---

# 48. 验收标准

## AC-01 数据发现

给定标准目录，工具可以正确识别所有 image-label pair。

## AC-02 Label 转换

RGB PNG 被正确转换为 class-index raster，且像素级 class mapping 完全一致。

## AC-03 空间信息

转换后的 Label cache 与对应 Image TIFF：

```text
shape 一致
GeoTransform 一致
CRS 一致
```

## AC-04 Valid Filter

给定固定 test fixture，可精确验证：

```text
valid_pixel_count
valid_ratio
```

与人工计算一致。

## AC-05 Patch Grid

默认生成严格的 `512 × 512` 非重叠 patch，边界 partial patch 被舍弃。

## AC-06 Spatial Unit

所有 patch 均可稳定映射到唯一 Spatial Unit。

## AC-07 Split Determinism

同一数据和配置重复运行至少 3 次，split assignment 完全一致。

## AC-08 Guard Band

任何最终不同 split patch 的空间距离均满足配置要求。

## AC-09 No Cross-Split Patch

不存在单个 patch 跨越两个 split safe region。

## AC-10 Window I/O

测试中不存在整图 raster buffer 分配。

## AC-11 Memory Bound

处理规模增加时，进程常驻内存保持在配置预算附近，不随 patch 总数线性增长。

## AC-12 Resume

任务执行一半强制终止后重新启动：

- 不改变 split；
- 不重新生成已完成 patch；
- 可以继续未完成任务。

## AC-13 Manifest

每个最终 patch 均可以通过 Manifest 追溯至：

```text
source image
source label
pixel window
world footprint
split
```

## AC-14 Raster Fidelity

随机抽取 patch，与原始 TIFF 相同窗口逐像素比较，Image 像素值一致。

## AC-15 Label Fidelity

随机抽取 Label patch，与原始 RGB PNG 按映射转换后的结果逐像素一致。

## AC-16 Leakage Validator

人工构造违规 split fixture 时，validator 必须失败并返回非零退出码。

## AC-17 Train-only Augmentation

启用预增强后，仅 Train split 出现 synthetic sample；Val / Test 数量与像素内容不因增强配置改变。

## AC-18 Geometric Label Fidelity

任意几何增强后：

```text
Image / Label spatial transform parameters 一致
Label class ID 集合不产生非法值
Label resampling = nearest-neighbor
```

## AC-19 Scale Augmentation Safety

当尺度增强需要读取扩大源窗口时，任何 source footprint 越过 Train safe region 的增强任务必须被拒绝。

## AC-20 Augmentation Determinism

在固定输入、配置和 seed 下，离线增强样本集合及参数完全一致。

## AC-21 Augmentation Lineage

每个 synthetic sample 均可从 Manifest 追溯到 parent patch、原始 scene、source footprint 和完整增强参数。

---

# 49. 测试策略

## Unit Test

重点覆盖：

- RGB → class ID；
- GeoTransform offset；
- pixel bbox → world bbox；
- valid ratio；
- class histogram；
- spatial unit ID；
- guard intersection；
- deterministic ID；
- config hash；
- arbitrary rotation label interpolation；
- scale source footprint；
- augmentation deterministic parameter generation。

## Integration Test

构造小型 georeferenced fixture：

```text
2048 × 2048
多波段 TIFF
RGB Label PNG
```

完整执行：

```text
discover → prepare-labels → scan → plan → extract → validate-base → augment → validate
```

## Stress Test

使用：

```text
> 10000 × 20000
```

多波段 TIFF 测试：

- 内存；
- I/O；
- 多线程扩展性；
- 断点恢复；
- augmentation expansion ratio 与磁盘增长受配置约束。

---

# 50. 观测指标

性能 benchmark 至少记录：

```text
candidate scan patches/s
image extraction patches/s
augmentation samples/s
read MB/s
write MB/s
CPU utilization
peak RSS
queue utilization
GDAL read errors
rejected counts
```

用于后续确定：

- worker 数；
- queue 大小；
- output compression；
- image canonicalization 是否值得开启。

---

# 51. 风险与应对

## 风险 1：PNG Label 解码成为瓶颈

**方案**：首次运行转为 tiled class-index GeoTIFF cache，后续复用。

## 风险 2：源 TIFF 为大 Strip，window read 效率低

**方案**：检测并报告；后续支持 image canonicalization。

## 风险 3：过多线程导致磁盘随机访问恶化

**方案**：按 scene + spatial chunk 调度，控制 reader worker 数。

## 风险 4：Rust + GDAL 双层线程 oversubscription

**方案**：默认 GDAL 单线程，外层 Rust 管理并行。

## 风险 5：Guard Band 导致大量样本损失

**方案**：Dry Run 输出 guard rejection 统计，并优化 split 的空间紧凑性。

## 风险 6：类别在 validation / test 中严重不均衡

**方案**：Split Planner 将 class histogram 纳入优化目标。

## 风险 7：不同 TIFF 在空间上重叠导致隐藏泄露

**方案**：基于 GeoTransform / CRS 建立 scene footprint 和 scene group。

---

## 风险 8：离线增强导致数据集和 I/O 线性膨胀

**方案**：限制单 parent 增强数和总 expansion ratio；默认 `augmentation.mode = none`。

## 风险 9：尺度增强重新跨越 Guard Band

**方案**：按 augmentation source footprint 重新执行 safe-region containment check。

## 风险 10：多光谱增强缺乏物理意义

**方案**：所有光谱增强显式配置，默认关闭；禁止套用隐式 RGB 参数。

---

# 52. 实施阶段建议

## Phase 1：Correctness First

实现：

- discovery；
- RGB → class-index；
- GeoTransform 继承；
- candidate scan；
- valid ratio；
- basic Spatial Unit；
- deterministic split；
- guard；
- sequential window extraction；
- manifest；
- leakage validator。

首先确保数据正确。

## Phase 2：Parallel Engine

增加：

- worker pool；
- bounded queue；
- worker-local GDAL handle；
- locality-aware scheduling；
- memory budget。

## Phase 3：Operational Reliability

增加：

- SQLite state；
- resume；
- retry；
- detailed statistics；
- dry-run；
- benchmark metrics。

## Phase 4：Augmentation & Advanced Dataset Planning

增加：

- train-only offline augmentation；
- arbitrary rotation / affine；
- field-of-view scale augmentation；
- spectral augmentation；
- augmentation lineage / limits；
- class-balanced spatial split；
- scene grouping；
- region growing；
- k-fold；
- rare-class strategy。

---

# 53. 最终架构定位

该工具不应被实现为一个简单的：

```text
TIFF crop script
```

而应定位为：

```text
Geospatial Dataset Compiler
```

其核心职责是：

```text
Original Geospatial Dataset
        ↓
Spatially Validated Dataset Plan
        ↓
Deterministic Extraction
        ↓
Leakage-safe Training Dataset
```

其中：

**Dataset Planner** 负责：

- Label 内容分析；
- valid class 筛选；
- Spatial Unit；
- Scene Group；
- Train / Validation / Test；
- Guard Band；
- 类别分布；
- Dataset Plan。

**Raster Engine** 负责：

- TIFF window I/O；
- Label window I/O；
- 多线程；
- 内存限制；
- 写出；
- 错误恢复。

**Augmenter** 负责：

- 仅处理 Train base patch；
- 几何 / 尺度 / 光谱增强；
- safe-region source footprint 校验；
- synthetic lineage；
- 增强数据量控制。

**Validator** 独立负责：

- patch 完整性；
- image-label 对齐；
- spatial leakage；
- dataset reproducibility。

这四个模块之间应保持明确边界。

---

# 54. 第一版开发完成定义（Definition of Done）

当且仅当以下条件全部满足，第一版视为可投入真实数据集使用：

- [ ] 支持超大多光谱 TIFF window 读取；
- [ ] 支持 RGB PNG → class-index georeferenced Label；
- [ ] Label GeoTransform / CRS 从对应 TIFF 正确继承；
- [ ] 支持 configurable valid classes；
- [ ] 支持 configurable `min_valid_ratio`；
- [ ] 支持 512 × 512 patch；
- [ ] 支持 Spatial Unit；
- [ ] 支持 Train / Val / Test spatial split；
- [ ] 支持 Guard Band；
- [ ] patch 不跨 safe split boundary；
- [ ] 输出 Image 保留原 bands / dtype / pixel value；
- [ ] 基础输出 patch 包含正确 GeoTransform；
- [ ] 有完整 Manifest；
- [ ] 有 dataset statistics；
- [ ] 支持 bounded-memory parallel extraction；
- [ ] 支持运行状态持久化和 resume；
- [ ] 相同输入与 seed 结果 deterministic；
- [ ] 最终执行独立 spatial leakage validation；
- [ ] 支持可选 Train-only offline augmentation；
- [ ] 支持任意角旋转与可配置尺度增强；
- [ ] 几何增强保持 Image / Label 参数同步且 Label 使用 nearest-neighbor；
- [ ] scale/context augmentation 不得越过 Train safe region；
- [ ] synthetic sample 具备完整 augmentation lineage；
- [ ] integration test 与 stress test 通过。

---

## 附录 A：推荐第一版 Pipeline

```text
1. DISCOVER
   ├─ pair image / label
   ├─ inspect TIFF
   └─ validate dimensions

2. PREPARE LABEL
   ├─ RGB → class ID
   ├─ inherit TIFF GeoTransform
   ├─ inherit TIFF CRS
   └─ write tiled label cache

3. SCAN
   ├─ generate 512×512 grid
   ├─ compute class histogram
   └─ filter by valid_ratio

4. BUILD SPATIAL MODEL
   ├─ scene footprint
   ├─ scene group
   └─ spatial unit

5. PLAN SPLIT
   ├─ train / val / test
   ├─ class balance
   └─ spatial compactness

6. APPLY GUARD
   ├─ derive safe regions
   └─ reject boundary patches

7. EXTRACT
   ├─ window-read TIFF
   ├─ window-read class label
   ├─ nodata filtering
   └─ write patch pair

8. VALIDATE BASE DATASET
   ├─ raster integrity
   ├─ image-label alignment
   └─ cross-split spatial leakage

9. AUGMENT TRAIN (OPTIONAL)
   ├─ geometric / scale / spectral transforms
   ├─ source footprint safe-region check
   ├─ deterministic parameter generation
   └─ synthetic lineage

10. FINALIZE & VALIDATE
   ├─ manifest.parquet
   ├─ stats.json
   ├─ augmentation statistics
   └─ final integrity validation
```

---

## 附录 B：核心设计决策

| 决策 | 第一版选择 |
|---|---|
| 主实现语言 | Rust |
| TIFF I/O | GDAL window / block I/O |
| Label 输入 | RGB PNG |
| Label 内部缓存 | class-index tiled GeoTIFF |
| Label 地理参考 | 从对应 Image TIFF 继承 |
| unlabeled | 不使用 |
| Candidate 筛选 | 指定 valid classes 的像素比例 |
| Patch | 默认 512 × 512 |
| Stride | 默认 512 |
| Edge | 默认 discard |
| Split 单元 | Spatial Unit / Scene Group |
| Split 方法 | spatially-aware deterministic planning |
| Guard | 必须支持 |
| Image 输出 | GeoTIFF |
| Label 输出 | 单通道 class-index GeoTIFF 为默认 |
| Manifest | Parquet |
| Process State | SQLite |
| 并行策略 | Rust 外层 worker pool |
| 内存控制 | bounded queue + memory budget |
| 断点恢复 | 支持 |
| 预增强 | 可选，仅 Train split |
| 默认增强模式 | none |
| 几何 Label 插值 | nearest-neighbor |
| 尺度增强 | 支持 source-window / FOV scale |
| 任意角旋转 | 支持 |
| Synthetic 空间语义 | 保留 source footprint，不视为新的真实观测 |
| 最终泄露校验 | 必须执行 |


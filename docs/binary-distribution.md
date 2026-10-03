# 系统库动态链接 binary

CI 在 Ubuntu 22.04 和 24.04 的干净容器中分别执行 fmt、Clippy、全目标测试和 release 构建，上传 `uhr-preprocessor-ubuntu-<版本>-x86_64` artifact。每个 artifact 内含 tar.gz 与 SHA-256；解压后含可执行文件、GPL 许可证、本文及构建/动态依赖信息。仅支持 x86_64 GNU/Linux，最低发行版为 Ubuntu 22.04。

产物动态链接运行机器自己的 GDAL、SQLite 和 glibc，不打包这些 `.so`，运行不需要 Rust、编译器或 `-dev` 软件包。PROJ、GEOS、编解码库及 GDAL/PROJ 数据由发行版 GDAL 运行包的依赖安装。CI 在新的同版本容器中仅安装运行库和用于生成测试数据的 python3-gdal，核对帮助/版本，再实际处理混合 3/4/5 波段 TIFF 与 RGB PNG，运行 dry-run、提取、独立校验及再次恢复。

## 安装运行依赖

Ubuntu 22.04：

```sh
sudo apt-get update
sudo apt-get install libgdal30 libsqlite3-0 ca-certificates
```

Ubuntu 24.04：

```sh
sudo apt-get update
sudo apt-get install libgdal34t64 libsqlite3-0 ca-certificates
```

下载对应 artifact 后，在 archive 所在目录检查并解压：

```sh
sha256sum --check uhr-preprocessor-ubuntu-22.04-x86_64.tar.gz.sha256
tar -xzf uhr-preprocessor-ubuntu-22.04-x86_64.tar.gz
./uhr-preprocessor-ubuntu-22.04-x86_64/uhr-preprocessor --help
```

## ABI 与支持范围

Ubuntu 22.04 原生 GDAL 3.4 的 SONAME 是 libgdal.so.30，Ubuntu 24.04 GDAL 3.8 为 libgdal.so.34。因此选择与目标发行版/安装库 ABI 对应的包，不能将最低 glibc 支持解释为一个 binary 可以适配任意 GDAL；勿用手工软链接替代不同 SONAME。自定义 GDAL 安装须与构建所用 ABI 兼容，或在其开发环境重新 `cargo build --release --locked --bin uhr-preprocessor`。

CI 检查动态 GDAL/SQLite 依赖、无构建路径 RPATH/RUNPATH，以及最高 ELF glibc 要求：22.04 产物不得超过 GLIBC_2.35，24.04 产物不得超过 GLIBC_2.39。不同发行版独立构建，避免较新机器编译出的 glibc 要求破坏 22.04 支持。

build.rs 使用 gdal-sys 报告的系统库版本进行 API 编译条件选择；GDAL 3.4 保留 Byte/UInt16/Int16/UInt32/Int32/Float32/Float64，GDAL ≥3.5 增加 UInt64/Int64，≥3.7 增加 Int8。旧库不存在的 dtype 不进行降级或像素转换；新库仍保留原有精确整数 nodata 和像素验证。

相关来源：[Ubuntu 22.04 GDAL](https://packages.ubuntu.com/jammy/libs/libgdal30)、[Ubuntu 24.04 GDAL](https://packages.ubuntu.com/noble/libgdal34t64)。静态/本地验收与 GitHub 远端 CI 的实际执行结果应分别核对；本文件不会把未执行的远端 workflow 记为通过。

## 本地验收记录（2026-10-02，2026-10-03 整理）

| 环境 | 实际验证结果 |
| --- | --- |
| 独立 Ubuntu 22.04 用户空间，GDAL 3.4.1、SQLite 3.37.2、glibc 2.35 | 97 项全目标测试、Clippy `-D warnings`、release 构建通过；ELF 依赖 `libgdal.so.30`/`libsqlite3.so.0`，最高要求 `GLIBC_2.35`，无 RPATH/RUNPATH |
| 另一套 Ubuntu 22.04 用户空间，仅装运行库及 python3-gdal | 打包、SHA-256 校验、解压后帮助/版本通过；没有 Cargo、gdal-config 或 SQLite 开发头文件；混合 3/4/5 波段 UInt16 TIFF + RGB PNG 生成 170 个 patch，dry-run/提取/独立校验/再次恢复通过 |
| 本地 Ubuntu 24.04，GDAL 3.8.4 | 97 项全目标测试、Clippy、release 构建通过；修改后的 TIFF 重试夹具另行复测通过；ELF 依赖 `libgdal.so.34`/`libsqlite3.so.0`，最高要求 `GLIBC_2.38`，无 RPATH/RUNPATH；同一混合波段流水线通过 |
| 工作流静态检查 | fmt、diff、Python 语法、YAML/Bash 解析、actionlint 1.7.12 通过；Rust 禁止直接输出宏检索无匹配 |

22.04 本地验证使用官方 Ubuntu Base rootfs 与 bubblewrap，未借用宿主 GDAL/SQLite；运行验证环境未挂载 Rust 工具链。使用 rustc 1.98.1，基于 `6b29534` 加本次未提交改动。旧 GDAL 的 MEM 与 GTiff 默认 scale/offset 表示差异通过改用真实 TIFF 重试测试输入解决，生产元数据校验没有放宽。

远端首轮 [CI 37088483430](https://github.com/4o3F/UHR-PreProcessor/actions/runs/37088483430) 已通过两套编译、全目标测试和 ELF ABI 检查，但打包时 `git rev-parse HEAD` 因容器仓库所有权被 Git 拒绝，尚未上传 artifact。构建来源改为 Actions 提供的 `GITHUB_SHA`，避免打包步骤依赖仓库所有权配置。

TODO：修复后核对 GitHub 两套打包/上传/下载/运行 job 的实际结果；24.04 的全新、仅装运行库容器尚未在本地执行，交由 workflow 验收。本轮使用合成数据，不替代真实大图压力或业务验收，也不扩展到其他 CPU 架构或任意自定义 GDAL ABI。

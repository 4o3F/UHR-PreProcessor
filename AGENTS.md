# UHR-PreProcessor agent instructions

## 阶段实施门槛

按 `docs/PRD v1.md` 和 `docs/implementation-plan.md` 逐阶段实施。开始每个 Phase 或其中的 P1.x 等子步骤之前，先在对话中说明该阶段的详细计划和目标：交付行为、拟修改的模块或文件、关键设计与依赖、验收标准和验证方法，以及已知风险或未决输入。说明完成后再修改该阶段的功能代码；不把说明本身当作完成验收或额外的批准请求。若实施范围或关键设计发生实质变化，继续修改前先更新说明。

每完成一个子步骤，记录实际验证结果、限制和下一步；未通过的要求标为 TODO，不得宣称阶段完成。Phase 1 的串行正确性不等同于 PRD 第 54 节的第一版完成定义。

## 项目约束

- CLI 参数解析统一使用 Clap；公共配置参数定义在顶层 Cli，Command 只携带命令特有参数。新增命令和参数通过 Clap 定义，解析完成后再加载配置或执行流水线。
- Rust 日志和命令结果统一使用 tracing，CLI 使用 tracing-subscriber 内置格式化器输出到 stderr；禁止使用 println!/eprintln!/print!/eprint!/dbg! 直接输出。Clap 的帮助、版本和参数报错由 Clap 处理。阶段、场景和 patch 使用 span 传递上下文，错误记录 error_code，成功 patch 细节仅用 DEBUG；日志过滤不得影响配置哈希或数据结果。需要机器读取的完整统计使用 metadata/stats.json。
- 运行指标通过 tracing-opentelemetry 与 OpenTelemetry SDK 记录和导出；不手工聚合或回写运行指标到 run.json。成功和失败退出前均关闭 span 并 flush SDK；遥测故障不得改变业务退出码。run.json 保留运行来源信息，进程资源采集及压力验收须单独验证。
- 保持 Planner 与 Raster Extraction 的职责边界；候选扫描只读 Label 像素，Image 只读元数据，最终接受的 patch 才进入 Image 窗口读取。
- 基础多光谱影像保留波段顺序、dtype、像素值和地理参考。RGB 标签使用精确映射；未知颜色报错。
- Train/Val/Test 必须按空间单元或场景组划分，并用完整 patch footprint 检查 guard 和跨文件泄露。
- 大图处理使用行、窗口、块或固定批次；不得整图读入内存。结果不得依赖文件扫描顺序或线程调度。
- 保留仓库中已有的无关改动。提交或推送只在用户明确要求时执行。

<!-- BEGIN constitution -->

## 常载命约（Standing Orders）
1. 任何非平凡变更都要落为 `.agents/notes/` 下一条带 `## Alternatives considered` 的决策记录（程序与校准样例见 `.agents/skills/write-adr/SKILL.md`）。
2. 凡机械可查的承诺，配一条非零退出的命令；机器到不了的，显式标注"靠 review"。
3. 删除代码前先搜消费者；恢复条件立法，拒绝"以后可能用得上"式怀旧。

## 索引
- 文档标准 → docs/AGENTS.md
- 决策记录 → .agents/notes/
- 集群基础设施（K3s/节点/集群 Addons/监控/Runbook）→ 外部平台仓 `cluster-infra`（`/home/dm/cluster-infra`，权责边界见 `docs/architecture/ARCHITECTURE_BOUNDARIES.md`；本仓库只索引、不复述）

## 停止线
槽位未填时本文件为模板态：sync 投影的是**引导内容（bootstrap）**而非命约——指引 AI agent 完成填槽与首篇决策；槽位填妥重跑 sync 后引导自动被命约替换。成熟度目标（meta.yaml level）是硬上限，达到前不抢跑下一档。
<!-- END constitution -->

<!-- BEGIN ui-constitution -->
## UI/UX 质量宪法（PonyGo `ui` 维度）

1. **认知与格式塔**：用留白代替线条分组，用克制确立唯一焦点。
2. **排版与几何**：用标尺与几何建立精密秩序，再用视觉重心做最后校准。
3. **光学、色彩与材质**：用真实光学替代主观调色，用明度与折射交代空间层次。
4. **人机工学与交互**：让可点处有物理手感，让热区宽容、选项克制。
5. **物理动效与空间连续性**：用物理惯性代替固定时长，让每次运动交代空间因果。
6. **工程系统化**：把五层规律写进 Token，用工程约束守住审美下限。
7. **标杆页参照**：新增或重构页面前，先读取 `docs/ui-design.yaml` 中的 `reference_page.file`，对齐其留白密度、组件用法与视觉层级，避免跨页面风格漂移。
<!-- END ui-constitution -->

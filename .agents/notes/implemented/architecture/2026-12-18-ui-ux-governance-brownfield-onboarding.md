# Agent Note: PonyGo UI/UX Governance Brownfield Onboarding

Status: implemented

## Problem

`ponyllm` 的 Web 控制台（Vue 3 + Tailwind CSS v4 + Vanilla CSS）属于历史存量项目，此前缺少统一的 UI/UX 工程治理体系：
1. 缺少声明契约（`docs/ui-design.yaml`）与三层 Design Tokens 体系（`Primitive -> Semantic -> Component`），全局样式 `web/src/style.css` 与各组件内散落 265 处静态违规（180 处硬编码色值、61 处 `transition-all` / `transition: all`、24 处偏离 4px 网格的魔术圆角）。
2. 缺少暗色模式光学海拔 Token 与渲染态自动化门禁，`/connect` 页面在 `[desktop, mobile] × [light, dark]` 矩阵下存在 16 处对比度不足及 2 处移动端按钮热区不足（38px < 44px）。
3. `AGENTS.md` 与 `CLAUDE.md` 未注入 PonyGo `ui` 维度的 UI/UX 质量宪法受控投影块，AI 编码缺少显式审美与工程下限约束。

## Decision

采用 PonyGo `ui` 维度的 **Brownfield 棘轮演进模式**接入规范化 UI/UX 管理：
1. **宪法层（ui0）**：向 `AGENTS.md` 与 `CLAUDE.md` 注入标准 `<!-- BEGIN ui-constitution --> ... <!-- END ui-constitution -->` 受控投影块；新增 Schema v2 声明契约 `docs/ui-design.yaml`（`mode: brownfield`、`stack.styling: [tailwind, vanilla-css]`、`dark_mode.strategy: class`）。
2. **三层 Design Tokens**：新建 `web/src/styles/tokens.css`，保留 PonyLLM 既有品牌色（暖日橙 + 板岩青）与四层玻璃海拔（L0–L3），补齐 OKLCH 渐进增强、暗色光学海拔（`.dark` / `[data-theme="dark"]`）与 `--hit-min: 44px` 契约。
3. **首批高杠杆清理（Batch 1）**：重构 `web/src/style.css` 消费 `tokens.css` 并消除全部 28 处违规；清理基础组件库 `web/src/components/ui/*` 全部 12 处违规（`UiButton`、`UiCard`、`UiInput`、`UiSegmentedControl`、`UiSelect`、`UiToast`、`UptimeBars`），静态违规总数由 265 降至 225，且增量门禁 `--base HEAD` 达到 0 违规。
4. **渲染态棘轮基线（ui2）**：通过 Playwright 在 `[desktop 1440×900, mobile 390×844] × [light, dark]` 矩阵下完成 `/connect` 实测，固化 `.agents/ui-baseline.json`（`total=18`：16 处 `contrast` + 2 处 `hit-target`），确保后续变更满足 `count(HEAD) <= count(base)` 且历史债务按批次单调下降。

## Alternatives considered

1. **Greenfield 模式一次性全量重写**：直接要求 0 存量静态违规与 0 渲染违规。缺点是 `KeySection.vue`（61）、`ModelSection.vue`（46）、`ProviderSection.vue`（39）等存量治理视图改动面过大，回归风险高且阻塞日常迭代，因此放弃，改用 Brownfield 棘轮模式。
2. **仅引入静态检查（ui1）不固化渲染基线（ui2）**：无法捕捉真实浏览器渲染后的混合背景对比度与移动端热区（如 `/connect` 移动端按钮 38px < 44px），因此同步落地 `ui2` 与 `.agents/ui-baseline.json`。

## Verification

- `ui1` 增量检查：`node ../ponygo/skills/ui-onboarding/scripts/check-declaration.mjs --root . --config docs/ui-design.yaml --base HEAD`（退出码 `0`）
- `ui2` 渲染态棘轮门禁：`node ../ponygo/skills/ui-onboarding/scripts/audit-ui.mjs --root . --config docs/ui-design.yaml`（退出码 `0`，`total=18 <= baseline=18`）
- 前端单元测试与构建：`cd web && npm run test && npm run build`（42 个测试文件 / 274 用例全绿，构建与 SRI 注入通过）

## Consequences

- **存量债务受控收敛**：`web/src/style.css`（28 → 0）与 `web/src/components/ui/*`（12 → 0）全部达标，全仓静态违规由 265 降至 225；剩余存量（集中于 `KeySection.vue`、`ModelSection.vue`、`ProviderSection.vue`）由 Brownfield 增量门禁（`--base <PR-base-ref>`）守住不再新增。
- **渲染态覆盖范围**：当前 `.agents/ui-baseline.json`（`total=18`，`sampled_pages=4` = 1 个目标 `/connect` × 2 视口 × 2 主题）固化了登录页的 16 处对比度与 2 处移动端热区基线；其余鉴权路由（`/dashboard`、`/recorder`、`/governance`、`/tokens`）将在后续批次接入并确立 `reference_page`。
- **Token 隔离与兼容性**：`web/src/styles/tokens.css` 的原始标尺变量采用 `--pony-*` 命名空间，避免覆盖 Tailwind CSS v4 `@layer theme` 内置变量；`:root` 显式声明 `color-scheme: light`，仅在 `.dark` / `[data-theme="dark"]` 切换为 `dark`，避免系统暗色模式下亮色页面渗出暗色原生控件。

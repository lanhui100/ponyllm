# Agent Note: 插件化供应商/出口架构与热点分层极简控制台

Status: implemented

## Problem

1. **后端扩展成本高、控制面与数据面耦合**：历史上供应商鉴权（如 Antigravity OAuth）、多窗口订阅配额探测与静态/动态出口代理（如 Zen Free 免费池）硬编码在核心网关流程中。新增一个非标准供应商、订阅配额探针或自定义出口代理池需要修改核心代码、重新编译并承担破坏零拷贝数据面快路径的风险。
2. **前端配置项随功能演进线性膨胀**：随着多协议端点、多窗口配额、单代理/出口代理池/出口策略以及外部插件的引入，治理面板容易堆叠低频专家参数，干扰日常高频运维（一屏看状态、快速聚焦异常、一键加供应商/密钥）。

## Decision

分四阶段落地「控制面默认内置 + 外部 Sidecar 可插拔」插件架构与「L1/L2/L3 热点分层极简控制台」：

1. **正交插件 SDK 与内置实现（`crates/ponyllm-plugin-sdk`、`crates/ponyllm-plugins`）**：
   - 拆分 4 个正交且 dyn-safe 的能力 trait：`ProviderPlugin`、`AuthProvider`、`QuotaProbe`、`UpstreamTransport`，通过 `PluginRegistry` 统一管理内置与外部插件生命周期。
   - 插件声明 `PluginManifest` 与 `PluginConfigField`，由 `PluginManifest::to_json_schema()` 导出带 `x-tier`（`hot` / `warm` / `cold`）、`x-order` 与 `x-secret` 注解的标准 JSON Schema，实现「后端声明、前端零硬编码渲染」。
   - 内置 `StandardHttpPlugin`、`AntigravityBuiltinPlugin` 与 `ZenFreeEgressPlugin`，保持现有热路径零额外分配与零行为回归。
2. **外部 Sidecar 宿主与管理 API（`crates/ponyllm-server/src/plugin_host.rs`、`crates/ponyllm-server/src/routes/admin/plugins.rs`、`examples/plugins/node-sidecar-example/server.mjs`）**：
   - `ExternalPluginAdapter` 通过环回 HTTP 或受信任 HTTPS 与外部 Sidecar 通信，强制执行 SSRF DNS 校验、TTFB 流式超时、`/v1/health` JSON 解析、RFC 9110 头部合法性校验与 URL 凭据脱敏。
   - 提供 `/api/admin/plugins` 完整管理接口（列表、注册、启停、注销、健康探测），写操作受 `admin_write_enabled` 与 `admin_write_lock` 保护且在锁外完成网络探测。
3. **极简热点分层前端治理页与通用配额卡（`web/src/views/GovernanceView.vue`、`web/src/components/governance/ProviderCard.vue`、`web/src/components/governance/SubscriptionQuotaCard.vue`）**：
   - 保留既有 Warm Solar Orange (`--primary`) + Deep Slate Teal (`--secondary`) + L0–L3 毛玻璃视觉语言与 WEB-07 零抽屉规范（仅使用内联 `UiCollapsible`）。
   - 在 `GovernanceView.vue` 顶部增加 4 格极简 L1 热点态势条及「仅看异常」一键聚焦；在 `ProviderCard.vue` 中以橙点标识 L3 专家覆盖项，并将代理/出口池/策略收敛于 L3 内联折叠区（按字段独立 dirty 标记避免误覆盖服务端脱敏凭据）。
   - 抽象通用多窗口 `SubscriptionQuotaCard.vue`，支持任意插件/供应商的 L1 进度条与 L2 账号明细内联展开。
4. **Schema 驱动动态表单与插件管理面板（`web/src/components/governance/PluginSchemaForm.vue`、`web/src/components/governance/PluginsSection.vue`、`web/src/composables/useAdminPlugins.ts`）**：
   - `PluginSchemaForm.vue` 按 `x-tier`（Hot 直接展示 / Warm 次级分组 / Cold 默认内联折叠并带橙色自定义计数点）与 `x-order` 渲染字符串、密钥、数值、布尔、枚举与列表字段。
   - `PluginsSection.vue` 以懒加载标签页 `插件扩展` 接入 `GovernanceView.vue`，提供内置/外部插件状态总览、健康探测、启停、内联二次确认注销、内联 Sidecar 注册及 Schema 预览；同时在 `web/src/lib/alova.ts` 中兼容 `204 No Content` 响应。

## Alternatives considered

1. **进程内 WASM 沙箱（wasmtime / extism）作为第一期外部插件运行时**：
   - 落选理由：会引入显著的 Rust 依赖与二进制体积膨胀（违背零新增外部重型依赖约束），且生态插件（Node.js / Python / Go）调试与本地代理联调门槛高于轻量 HTTP Sidecar。保留后续通过同一 `ProviderPlugin` trait 叠加 WASM 适配器的扩展空间。
2. **使用侧滑抽屉（Slide-out Drawer）承载 L2/L3 专家配置与外部 Sidecar 注册**：
   - 落选理由：违背项目既定 WEB-07 零抽屉契约（`modern-ui.flow.test.ts` 显式断言 `.drawer-panel` 为空），且抽屉会割裂卡片上下文；内联 `UiCollapsible` 能在保持视觉极简的同时保留完整上下文。
3. **为每个供应商插件手写独立 Vue 配置组件**：
   - 落选理由：每新增一个外部 Sidecar 都需要改动前端代码并重新发布，无法实现真正可插拔；采用带 `x-tier` / `x-order` 的 JSON Schema 驱动表单可让后端与 Sidecar 自描述 UI 分层。

## Consequences

- **正向收益**：新增供应商鉴权、配额探针或出口代理无需修改核心路由或前端组件；默认视图信息密度显著收敛，同时保留全部专家能力；零新增外部 Cargo 与 npm 依赖（参考既有前端无抽屉与管理写硬门禁记录：`.agents/notes/implemented/architecture/2026-09-07-web-console-modern-ui-ux-refactor.md`、`.agents/notes/implemented/feature/2026-12-12-admin-write-hardgate-and-audit-trail.md`）。
- **维护约束**：外部 Sidecar 协议版本需遵循 `PLUGIN_API_VERSION`（`^1.0`）主版本兼容规则；`PluginSchemaForm.vue` 在接入持久化配置写回时需确保 `x-secret` 字段采用独立 dirty 标记以防覆盖服务端密文。

# Agent Note: 模型 max_output 默认值统一为 128K 并在编辑面暴露

Status: implemented

## Problem

现有模型的输出上限默认值口径分散且偏低：Admin API 新建/兜底写死 `16K`，配置 serde 与 CLI/TUI 默认 `32K`。当前接入的模型（如 `workbuddy/deepseek-v4.1-flash`）输出能力普遍在 128K 以上，低默认值会在思考 token 与正文/JSON 共用预算时提前截断长输出。同时 Admin API 的 `ModelView` 没有返回 `max_output`，前端模型新增/编辑表单也没有该字段，运维无法在控制台修正既有模型的输出上限。

## Decision

1. 统一新建模型默认 `max_output` 为 `128K`：`ponyllm-config` 的 serde/`ModelSpec` 默认、Admin API 创建与更新兜底、CLI `model add --max-output` 默认值、TUI 新建/空值兜底及提示文案全部对齐；显式配置过的存量模型值保持不变。
2. 在所有 `ModelView` 返回路径（`GET /api/admin/models`、创建/更新模型响应、`GET /api/admin/providers/{name}/models`）暴露 `max_output`，并同步 `web/openapi.json`。
3. 前端 `ModelView` 类型与 `ModelSubSection.vue` 的新增/编辑表单增加「最大输出上限」字段（默认 `128k`，回显模型当前值，提交时随载荷发送）；批量添加模型显式使用 `128k`。
4. 保持思考输出保护语义不变：保底 floor 与 `max_output` 天花板分别计算；`128K` 只是声明默认上限，不会被保底逻辑自动抬高。

## Alternatives considered

- 维持 `16K`/`32K` 默认：拒绝。现代长上下文/长推理模型的思考与 JSON 输出共享预算，低默认值会持续造成截断与运维误判。
- 默认改为 `1M` 或不设上限：拒绝。声明值即 safeguard 天花板，超出上游真实能力会导致上游 400/截断，且模型目录虚报容量。
- 只加前端编辑字段、不改默认值：拒绝。新建模型仍会先落低默认值，运维每次都要手工修改。
- 不在 `ModelView` 返回 `max_output`、仅在表单里硬编码默认值：拒绝。编辑已有模型无法回显当前真实值，提交会静默覆盖为默认值。

## Consequences

- 新增模型未显式指定 `max_output` 时：Admin API/CLI/TUI/前端默认均为 `128K`。
- 存量显式配置（如 `workbuddy/deepseek-v4.1-flash` 仍为 `16K`）不会被本次变更改写，可在控制台模型编辑或 Admin API/`PUT` 中调整。
- 测试覆盖：CLI/配置默认值断言、容量验收（`acceptance_b003_model_capacity_tests`）、管理面模型 CUD（默认值与更新回显）与前端 `ModelSubSection` 新增/编辑 `max_output` 用例；`web/openapi.json` 同步。
- 依赖边界：模型编辑表单依赖 `ModelView.max_output`；旧客户端忽略新增响应字段仍向后兼容。
- 模型编辑表的纯辅助逻辑（限额/数值解析与 payload 收敛）抽离到 `modelFormHelpers.ts`，保持 `ModelSubSection.vue` 行数在架构棘轮基线内。

# Agent Note: 彻底删除零生产消费者的 `crates/ponyllm-billing` 孤立包

Status: implemented

## Problem

架构审计通过负空间检索确认，`crates/ponyllm-billing`（1,619 行源码 + 1,311 行测试）在主仓生产代码中零消费者：`ponyllm-server`、`ponyllm-cli`、`ponyllm-config` 均未依赖该 crate。该孤立包及其配套 `migrations/commercial/`、`scripts/commercial/` 与 `docs/commercial-stage0-rfc.md` 长期处于“已入仓未接线”状态，持续增加 workspace 编译、依赖审计与维护认知成本。经人工审阅拍板采用选项 C（彻底删除）。

本决策取代并归档既有商业化 Stage 0/Stage 1 记录：
- `.agents/notes/archived/architecture/2026-09-27-commercial-persistence-and-config-foundation.md`（原 `implemented/architecture/`）
- `.agents/notes/archived/process/2026-09-27-commercial-stage0-executable-gates.md`（原 `implemented/process/`）
- 并更新 `.agents/notes/proposed/architecture/2026-09-27-commercial-platform-roadmap.md` 的落地状态说明。

## Decision

按 `change-review` 五件同提交清单彻底移除 `crates/ponyllm-billing` 及其商业化 Stage 1 孤立资产，并通过全工作区编译与零残留检索验收：

1. 删除 `crates/ponyllm-billing/`、`migrations/commercial/`、`scripts/commercial/`、`docs/commercial-stage0-rfc.md`。
2. 从根 `Cargo.toml` 移除 workspace member `"crates/ponyllm-billing"` 与 workspace dependency `ponyllm-billing`，同步更新 `Cargo.lock`。
3. 删除仅含商业化规则的 `.gitattributes`，清理 `README.md` 中的商业化底座索引段与 `crates/ponyllm-config/src/commercial.rs` 对已删 RFC 的失效注释引用（保留 `[commercial]` opt-in 配置 schema 兼容存量 TOML）。
4. 同提交走 supersession 归档两篇 `2026-09-27` 既有商业化 ADR 并执行 `archive-verify.sh seal` 封印。

## Alternatives considered

1. **选项 A（冻结迁出至独立归档分支）**：保留短期迁移缓冲区，但用户明确拍板选择选项 C 彻底删除（Git 历史本身已完整保留提交快照），故否决。
2. **选项 B（继续留在主 workspace 并设定接线期限）**：持续占用编译与依赖审计开销，且当前无商业化 Stage 2 排期，故否决。

## Removed surface

- `crates/ponyllm-billing/`（全部源码、测试与 `README.md`）
- `migrations/commercial/0001_roles.sql` .. `0006_rls.sql`
- `scripts/commercial/`（门禁与对账脚本）
- `docs/commercial-stage0-rfc.md`
- 根 `Cargo.toml` workspace member/dep、`.gitattributes`、`README.md` 索引段、`crates/ponyllm-config/src/commercial.rs` 失效 RFC 引用

检索收据（生产树与配置零残留）：
`grep -rn "ponyllm-billing\|ponyllm_billing\|migrations/commercial\|scripts/commercial\|commercial-stage0-rfc" . --exclude-dir=.git --exclude-dir=.scratch --exclude-dir=target --exclude-dir=.agents` → 0 hits (exit 1 / 无命中)。

## Reintroduction conditions

仅当以下两条同时满足时方可重新引入多租户商业化计费底座：
1. 明确立项商业化 Stage 2（外部付费租户上线、真实计费网关与结算 SLA），并完成网关推理链路接入设计评审；
2. 新建计费模块须在同一里程碑内直接接入 `ponyllm-server` 生产调用链并配套端到端集成测试，禁止再次引入无生产消费者的孤立 crate。

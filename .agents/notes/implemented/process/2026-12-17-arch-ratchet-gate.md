# Agent Note: 新增生产代码 panic 与单文件行数架构棘轮门禁

Status: implemented

## Problem

全仓生产 Rust 代码已累积大量 `.unwrap()`/`.expect()`/`todo!()` 调用，且存在多个超过 1,500 行的巨型单文件（最高达 7,547 行）。仅靠人工 code review 难以阻止在日常迭代中持续新增 panic 隐患或让巨型文件进一步膨胀。

## Decision

引入轻量、离线可执行的架构棘轮门禁并接入 CI：

1. 新增 `scripts/check-arch-ratchet.mjs` 与基线快照 `scripts/arch-ratchet-baseline.json`：
   - 扫描 `crates/*/src/**/*.rs`（剔除 `#[cfg(test)]` 尾部）统计生产 panic 调用数，禁止任何文件超过其基线计数。
   - 扫描 `crates/*/src/**/*.rs` 与 `web/src/**/*.{ts,vue}`（排除测试文件），禁止新文件超过 1,500 行，且禁止既有巨型文件行数超过其基线。
   - 提供 `--self-test` 模式验证正/负样本（3 项断言：排除 `#[cfg(test)]`、拦截新增 `expect()`、拦截超 1,500 行新文件）。
2. 在 `.github/workflows/ci.yml` 的 `backlog-ledger` job 中接入 `node scripts/check-arch-ratchet.mjs --self-test && node scripts/check-arch-ratchet.mjs`（非零退出即阻断 CI）。

## Alternatives considered

1. **直接开启全局 `#![deny(clippy::unwrap_used)]` 并一次性清零全部存量**：改动半径覆盖数十个核心文件，短期风险极高且易引入错误处理回归，故否决；改用基线棘轮渐进收敛。
2. **仅靠人工 review 提醒控制文件大小与 `unwrap()`**：违反常载命约第 2 条（凡机械可查的承诺配非零退出命令），长期必然回潮，故否决。

## Consequences

- 任何新增生产 `unwrap()`/`expect()`/`todo!()` 或超出 1,500 行的新文件都会在 CI 被机械拦截，而存量债务可随日常重构逐步向下收紧基线（`--update`）。
- 仅依赖仓库已内置的 Node.js 22，零额外依赖、毫秒级执行。

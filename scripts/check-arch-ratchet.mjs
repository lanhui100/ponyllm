#!/usr/bin/env node
// Architecture ratchet gate: prevents new production `.unwrap()` / `.expect()` / `todo!()`
// calls and prevents giant source files (> 1500 LOC) from growing further.
//
// Usage:
//   node scripts/check-arch-ratchet.mjs                # verify repo against baseline
//   node scripts/check-arch-ratchet.mjs --update       # regenerate baseline json
//   node scripts/check-arch-ratchet.mjs --self-test    # run positive/negative unit checks

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");
const BASELINE_PATH = path.join(__dirname, "arch-ratchet-baseline.json");
const NEW_FILE_MAX_LOC = 1500;
const PANIC_RE = /\b(?:todo!|unimplemented!)\s*\(|\.(?:unwrap|expect)\s*\(/g;

function walk(dir, predicate, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "target" || entry.name === "node_modules" || entry.name === ".git") {
      continue;
    }
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full, predicate, out);
    } else if (predicate(full)) {
      out.push(full);
    }
  }
  return out;
}

function stripCfgTestTail(content) {
  const idx = content.search(/^\s*#\[cfg\(test\)\]/m);
  return idx === -1 ? content : content.slice(0, idx);
}

export function scanRepo(root) {
  const panicCounts = {};
  const giantFiles = {};

  const rustFiles = walk(
    path.join(root, "crates"),
    (p) => p.endsWith(".rs") && !p.includes(`${path.sep}tests${path.sep}`)
  );
  for (const abs of rustFiles) {
    const rel = path.relative(root, abs).replaceAll("\\", "/");
    const raw = fs.readFileSync(abs, "utf8");
    const loc = raw.split("\n").length;
    if (loc > NEW_FILE_MAX_LOC) {
      giantFiles[rel] = loc;
    }
    const prod = stripCfgTestTail(raw);
    const matches = prod.match(PANIC_RE);
    if (matches && matches.length > 0) {
      panicCounts[rel] = matches.length;
    }
  }

  const webFiles = walk(
    path.join(root, "web", "src"),
    (p) =>
      (p.endsWith(".ts") || p.endsWith(".vue")) &&
      !p.endsWith(".test.ts")
  );
  for (const abs of webFiles) {
    const rel = path.relative(root, abs).replaceAll("\\", "/");
    const loc = fs.readFileSync(abs, "utf8").split("\n").length;
    if (loc > NEW_FILE_MAX_LOC) {
      giantFiles[rel] = loc;
    }
  }

  return {
    new_file_max_loc: NEW_FILE_MAX_LOC,
    panic_counts: Object.fromEntries(Object.entries(panicCounts).sort()),
    giant_files: Object.fromEntries(Object.entries(giantFiles).sort()),
  };
}

export function compareAgainstBaseline(current, baseline) {
  const violations = [];
  const maxLoc = baseline.new_file_max_loc ?? NEW_FILE_MAX_LOC;

  for (const [file, count] of Object.entries(current.panic_counts)) {
    const allowed = baseline.panic_counts?.[file] ?? 0;
    if (count > allowed) {
      violations.push(
        `panic-ratchet: ${file} has ${count} prod unwrap/expect/todo calls (baseline: ${allowed})`
      );
    }
  }

  for (const [file, loc] of Object.entries(current.giant_files)) {
    const allowed = baseline.giant_files?.[file] ?? maxLoc;
    if (loc > allowed) {
      violations.push(
        `loc-ratchet: ${file} has ${loc} lines (allowed max: ${allowed})`
      );
    }
  }

  return violations;
}

function runSelfTest() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "arch-ratchet-test-"));
  try {
    const srcDir = path.join(tmp, "crates", "demo", "src");
    fs.mkdirSync(srcDir, { recursive: true });
    fs.writeFileSync(
      path.join(srcDir, "lib.rs"),
      "pub fn ok() { let _ = Some(1).unwrap(); }\n#[cfg(test)]\nmod tests { #[test] fn t() { Some(1).unwrap(); } }\n"
    );
    const base = scanRepo(tmp);
    if (base.panic_counts["crates/demo/src/lib.rs"] !== 1) {
      throw new Error(`Expected 1 prod unwrap (excluding #[cfg(test)]), got ${JSON.stringify(base.panic_counts)}`);
    }
    const vPass = compareAgainstBaseline(base, base);
    if (vPass.length !== 0) {
      throw new Error(`Expected 0 violations on baseline, got ${vPass}`);
    }
    fs.writeFileSync(
      path.join(srcDir, "lib.rs"),
      "pub fn ok() { let _ = Some(1).unwrap(); let _ = Some(2).expect(\"boom\"); }\n"
    );
    const vFail = compareAgainstBaseline(scanRepo(tmp), base);
    if (vFail.length !== 1 || !vFail[0].includes("panic-ratchet")) {
      throw new Error(`Expected panic-ratchet violation, got ${JSON.stringify(vFail)}`);
    }
    fs.writeFileSync(
      path.join(srcDir, "huge.rs"),
      Array.from({ length: NEW_FILE_MAX_LOC + 5 }, (_, i) => `// line ${i}`).join("\n")
    );
    const vLoc = compareAgainstBaseline(scanRepo(tmp), base);
    if (!vLoc.some((v) => v.includes("loc-ratchet") && v.includes("huge.rs"))) {
      throw new Error(`Expected loc-ratchet violation for huge.rs, got ${JSON.stringify(vLoc)}`);
    }
    console.log("[arch-ratchet] self-test PASS (3/3 assertions)");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

const args = process.argv.slice(2);
if (args.includes("--self-test")) {
  runSelfTest();
  process.exit(0);
}

const current = scanRepo(REPO_ROOT);
if (args.includes("--update")) {
  fs.writeFileSync(BASELINE_PATH, JSON.stringify(current, null, 2) + "\n", "utf8");
  console.log(
    `[arch-ratchet] baseline updated: ${Object.keys(current.panic_counts).length} files with panic calls, ${Object.keys(current.giant_files).length} giant files`
  );
  process.exit(0);
}

if (!fs.existsSync(BASELINE_PATH)) {
  console.error(`[arch-ratchet] FAIL: missing baseline ${BASELINE_PATH}`);
  process.exit(1);
}

const baseline = JSON.parse(fs.readFileSync(BASELINE_PATH, "utf8"));
const violations = compareAgainstBaseline(current, baseline);
if (violations.length > 0) {
  console.error(`[arch-ratchet] FAIL (${violations.length} violations):`);
  for (const v of violations) console.error(`  - ${v}`);
  process.exit(1);
}
console.log(
  `[arch-ratchet] PASS (${Object.keys(current.panic_counts).length} panic-tracked files, ${Object.keys(current.giant_files).length} giant files within baseline)`
);

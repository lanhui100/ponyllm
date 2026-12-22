#!/usr/bin/env node
// ==============================================================================
// pack-skill-zip.mjs — 将 skills/ponyllm-gateway-ops/ 打包为确定性 ZIP，
// 输出到 web/public/skills/ponyllm-gateway-ops.zip，供 Web 控制台一键下载
// （生产环境由 /app/skills/ponyllm-gateway-ops.zip 静态分发）。
//
// 特性：
// - 零 npm 依赖（仅用 Node 内置 fs / path / zlib）。
// - 确定性时间戳与文件排序，保留 .sh / .py 的可执行位（0755）。
// ==============================================================================
import { deflateRawSync } from 'node:zlib';
import { mkdir, readFile, stat, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SKILL_NAME = 'ponyllm-gateway-ops';
const SKILL_DIR = path.join(REPO_ROOT, 'skills', SKILL_NAME);
const OUT_ZIP = path.join(REPO_ROOT, 'web', 'public', 'skills', `${SKILL_NAME}.zip`);

const FILES = [
  { rel: 'SKILL.md', mode: 0o100644 },
  { rel: 'install.sh', mode: 0o100755 },
  { rel: 'scripts/gateway_ops.py', mode: 0o100755 },
];

// 固定 DOS 时间（2026-01-01 00:00:00），确保构建产物确定性
const DOS_TIME = 0;
const DOS_DATE = ((2026 - 1980) << 9) | (1 << 5) | 1;

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) {
    crc = CRC_TABLE[(crc ^ buf[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function buildZip(entries) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name, 'utf8');
    const raw = entry.data;
    const compressed = deflateRawSync(raw, { level: 9 });
    const crc = crc32(raw);

    // Local file header (30 bytes + name)
    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0); // signature
    lfh.writeUInt16LE(20, 4); // version needed (2.0)
    lfh.writeUInt16LE(0x0800, 6); // UTF-8 filename flag
    lfh.writeUInt16LE(8, 8); // compression method: deflate
    lfh.writeUInt16LE(DOS_TIME, 10);
    lfh.writeUInt16LE(DOS_DATE, 12);
    lfh.writeUInt32LE(crc, 14);
    lfh.writeUInt32LE(compressed.length, 18);
    lfh.writeUInt32LE(raw.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28); // extra len

    localParts.push(lfh, nameBuf, compressed);

    // Central directory header (46 bytes + name)
    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0); // signature
    cdh.writeUInt16LE((3 << 8) | 20, 4); // version made by: UNIX (3), spec 2.0
    cdh.writeUInt16LE(20, 6); // version needed
    cdh.writeUInt16LE(0x0800, 8); // UTF-8 flag
    cdh.writeUInt16LE(8, 10); // deflate
    cdh.writeUInt16LE(DOS_TIME, 12);
    cdh.writeUInt16LE(DOS_DATE, 14);
    cdh.writeUInt32LE(crc, 16);
    cdh.writeUInt32LE(compressed.length, 20);
    cdh.writeUInt32LE(raw.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30); // extra len
    cdh.writeUInt16LE(0, 32); // comment len
    cdh.writeUInt16LE(0, 34); // disk start
    cdh.writeUInt16LE(0, 36); // internal attrs
    cdh.writeUInt32LE((entry.mode << 16) >>> 0, 38); // external attrs (UNIX mode)
    cdh.writeUInt32LE(offset, 42); // local header offset

    centralParts.push(cdh, nameBuf);
    offset += lfh.length + nameBuf.length + compressed.length;
  }

  const centralBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0); // signature
  eocd.writeUInt16LE(0, 4); // disk number
  eocd.writeUInt16LE(0, 6); // cd start disk
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20); // comment len

  return Buffer.concat([...localParts, centralBuf, eocd]);
}

async function main() {
  const entries = [];
  for (const file of FILES) {
    const abs = path.join(SKILL_DIR, file.rel);
    const info = await stat(abs);
    if (!info.isFile()) {
      throw new Error(`Missing skill file: ${abs}`);
    }
    const data = await readFile(abs);
    entries.push({
      name: `${SKILL_NAME}/${file.rel}`,
      mode: file.mode,
      data,
    });
  }

  const zipBuf = buildZip(entries);
  await mkdir(path.dirname(OUT_ZIP), { recursive: true });
  await writeFile(OUT_ZIP, zipBuf);
  console.log(`pack-skill-zip: wrote ${OUT_ZIP} (${zipBuf.length} bytes, ${entries.length} files)`);
}

main().catch((err) => {
  console.error('pack-skill-zip: FAIL —', err.message || err);
  process.exit(1);
});

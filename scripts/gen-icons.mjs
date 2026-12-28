// Generate zzodown app icons (PNG + ICO + ICNS) with Node stdlib only.
// Icons are not committed to git, so a fresh clone runs this via the
// predev/prebuild npm hooks and builds without manual steps.
// Existing icons are kept; pass --force to regenerate everything.
import { deflateSync } from "node:zlib";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const force = process.argv.includes("--force");
const iconsDir = join(dirname(fileURLToPath(import.meta.url)), "..", "src-tauri", "icons");
mkdirSync(iconsDir, { recursive: true });

// --- PNG encoder (RGBA, filter 0) ---
const crcTable = Array.from({ length: 256 }, (_, n) => {
  let c = n;
  for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  return c >>> 0;
});
function crc32(buf) {
  let c = 0xffffffff;
  for (const b of buf) c = crcTable[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body));
  return Buffer.concat([len, body, crc]);
}
function png(size, pixel) {
  const raw = Buffer.alloc(size * (1 + size * 4));
  let o = 0;
  for (let y = 0; y < size; y++) {
    raw[o++] = 0;
    for (let x = 0; x < size; x++) {
      const [r, g, b, a] = pixel(x / size, y / size);
      raw[o++] = r; raw[o++] = g; raw[o++] = b; raw[o++] = a;
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // RGBA
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

// --- artwork: orange rounded square, milky down-arrow (zzodown palette) ---
function pixel(u, v) {
  const r = 0.22; // corner radius
  const dx = Math.max(r - u, u - (1 - r), 0);
  const dy = Math.max(r - v, v - (1 - r), 0);
  if (dx * dx + dy * dy > r * r) return [0, 0, 0, 0];
  // vertical orange gradient
  const t = v;
  let rgb = [249 - 20 * t, 115 - 25 * t, 22 + 10 * t];
  // arrow: shaft + head, in unit space
  const inShaft = u > 0.435 && u < 0.565 && v > 0.24 && v < 0.58;
  const headHalf = 0.24 * (1 - (v - 0.52) / 0.26);
  const inHead = v >= 0.52 && v <= 0.78 && Math.abs(u - 0.5) < headHalf;
  const inBar = u > 0.30 && u < 0.70 && v > 0.815 && v < 0.875;
  if (inShaft || inHead || inBar) rgb = [255, 248, 240];
  return [Math.round(rgb[0]), Math.round(rgb[1]), Math.round(rgb[2]), 255];
}

const sizes = { "32x32.png": 32, "128x128.png": 128, "128x128@2x.png": 256, "icon.png": 1024 };
const pngs = {};
for (const [name, size] of Object.entries(sizes)) {
  pngs[size] = png(size, pixel);
  const path = join(iconsDir, name);
  if (force || !existsSync(path)) {
    writeFileSync(path, pngs[size]);
    console.log("wrote", name);
  }
}

// --- ICO (PNG-compressed 256 entry, Vista+) ---
const icoPath = join(iconsDir, "icon.ico");
if (force || !existsSync(icoPath)) {
  const img = pngs[256];
  const head = Buffer.alloc(6 + 16);
  head.writeUInt16LE(0, 0); head.writeUInt16LE(1, 2); head.writeUInt16LE(1, 4);
  head[6] = 0; head[7] = 0; // 256x256
  head.writeUInt16LE(1, 10); head.writeUInt16LE(32, 12);
  head.writeUInt32LE(img.length, 14);
  head.writeUInt32LE(head.length, 18);
  writeFileSync(icoPath, Buffer.concat([head, img]));
  console.log("wrote icon.ico");
}

// --- ICNS (PNG elements) ---
const icnsPath = join(iconsDir, "icon.icns");
if (force || !existsSync(icnsPath)) {
  const elements = [["ic07", 128], ["ic08", 256], ["ic09", 512], ["ic10", 1024]]
    .map(([type, size]) => {
      const img = pngs[size] ?? png(size, pixel);
      const head = Buffer.alloc(8);
      head.write(type, 0, "ascii");
      head.writeUInt32BE(8 + img.length, 4);
      return Buffer.concat([head, img]);
    });
  const body = Buffer.concat(elements);
  const head = Buffer.alloc(8);
  head.write("icns", 0, "ascii");
  head.writeUInt32BE(8 + body.length, 4);
  writeFileSync(icnsPath, Buffer.concat([head, body]));
  console.log("wrote icon.icns");
}

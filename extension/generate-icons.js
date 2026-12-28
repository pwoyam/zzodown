"use strict";

/*
 * Generates icons/icon16.png, icon48.png and icon128.png with no
 * dependencies (Node's built-in zlib only):
 *
 *   node generate-icons.js
 *
 * Design: orange (#F97316) rounded square, bold white down arrow over
 * a tray line. Each pixel is supersampled 4x4 for smooth edges.
 */

const fs = require("fs");
const path = require("path");
const zlib = require("zlib");

const ORANGE = [0xf9, 0x73, 0x16];
const WHITE = [0xff, 0xff, 0xff];

// --- PNG encoding -----------------------------------------------------------

const CRC_TABLE = (() => {
  const table = new Int32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c;
  }
  return table;
})();

function crc32(buffer) {
  let c = 0xffffffff;
  for (let i = 0; i < buffer.length; i++) {
    c = CRC_TABLE[(c ^ buffer[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const length = Buffer.alloc(4);
  length.writeUInt32BE(data.length, 0);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body), 0);
  return Buffer.concat([length, body, crc]);
}

function encodePng(size, rgba) {
  const signature = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);

  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0); // width
  ihdr.writeUInt32BE(size, 4); // height
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // colour type: RGBA
  ihdr[10] = 0; // compression
  ihdr[11] = 0; // filter
  ihdr[12] = 0; // interlace

  // Raw scanlines, each prefixed with filter type 0 (none).
  const stride = size * 4;
  const raw = Buffer.alloc((stride + 1) * size);
  for (let y = 0; y < size; y++) {
    raw[y * (stride + 1)] = 0;
    rgba.copy(raw, y * (stride + 1) + 1, y * stride, (y + 1) * stride);
  }

  return Buffer.concat([
    signature,
    chunk("IHDR", ihdr),
    chunk("IDAT", zlib.deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

// --- Drawing (coordinates in unit space, 0..1) ------------------------------

function insideRoundedSquare(x, y) {
  const r = 0.22; // corner radius
  const cx = Math.min(Math.max(x, r), 1 - r);
  const cy = Math.min(Math.max(y, r), 1 - r);
  const dx = x - cx;
  const dy = y - cy;
  return dx * dx + dy * dy <= r * r;
}

function insideArrow(x, y) {
  // Shaft.
  if (x >= 0.415 && x <= 0.585 && y >= 0.2 && y <= 0.54) return true;
  // Head: triangle widening upward from the tip at (0.5, 0.72).
  if (y >= 0.46 && y <= 0.72) {
    const halfWidth = 0.27 * ((0.72 - y) / 0.26);
    if (Math.abs(x - 0.5) <= halfWidth) return true;
  }
  // Tray line under the arrow, with rounded ends.
  if (y >= 0.79 && y <= 0.855 && x >= 0.26 && x <= 0.74) {
    const endCx = Math.min(Math.max(x, 0.2925), 0.7075);
    const dx = x - endCx;
    const dy = y - 0.8225;
    if (dx * dx + dy * dy <= 0.0325 * 0.0325) return true;
  }
  return false;
}

function renderIcon(size) {
  const rgba = Buffer.alloc(size * size * 4);
  const SS = 4; // supersamples per axis
  for (let py = 0; py < size; py++) {
    for (let px = 0; px < size; px++) {
      let r = 0;
      let g = 0;
      let b = 0;
      let a = 0;
      for (let sy = 0; sy < SS; sy++) {
        for (let sx = 0; sx < SS; sx++) {
          const x = (px + (sx + 0.5) / SS) / size;
          const y = (py + (sy + 0.5) / SS) / size;
          if (!insideRoundedSquare(x, y)) continue; // transparent
          const colour = insideArrow(x, y) ? WHITE : ORANGE;
          r += colour[0];
          g += colour[1];
          b += colour[2];
          a += 255;
        }
      }
      const samples = SS * SS;
      const i = (py * size + px) * 4;
      // Un-premultiply: average colour over covered samples only, so
      // edge pixels keep the right hue at partial alpha.
      const covered = a / 255;
      rgba[i] = covered ? Math.round(r / covered) : 0;
      rgba[i + 1] = covered ? Math.round(g / covered) : 0;
      rgba[i + 2] = covered ? Math.round(b / covered) : 0;
      rgba[i + 3] = Math.round(a / samples);
    }
  }
  return encodePng(size, rgba);
}

// --- Main -------------------------------------------------------------------

const outDir = path.join(__dirname, "icons");
fs.mkdirSync(outDir, { recursive: true });
for (const size of [16, 48, 128]) {
  const file = path.join(outDir, `icon${size}.png`);
  fs.writeFileSync(file, renderIcon(size));
  console.log(`wrote ${file}`);
}

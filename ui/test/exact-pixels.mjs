import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { PNG } from 'pngjs';

export async function readGolden(path, sha256) {
  const bytes = await readFile(path).catch((error) => {
    if (error.code === 'ENOENT') throw new Error(`Missing golden: ${path}`, { cause: error });
    throw error;
  });
  if (sha256 && createHash('sha256').update(bytes).digest('hex') !== sha256) {
    throw new Error(`Golden hash mismatch: ${path}`);
  }
  return PNG.sync.read(bytes);
}

export function comparePixels(expected, actual) {
  const { width, height } = expected;
  if (width !== actual.width || height !== actual.height) {
    throw new Error(`Expected ${width}×${height}, received ${actual.width}×${actual.height}`);
  }
  if (expected.data.equals(actual.data)) return { changedPixels: 0 };

  const diff = new PNG({ width, height });
  let changedPixels = 0;
  let significantPixels = 0;
  let deltaSum = 0;
  let maxDelta = 0;
  let left = width;
  let top = height;
  let right = 0;
  let bottom = 0;

  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const offset = (y * width + x) * 4;
      if (expected.data.readUInt32LE(offset) === actual.data.readUInt32LE(offset)) {
        const gray = Math.round(
          (expected.data[offset] + expected.data[offset + 1] + expected.data[offset + 2]) / 9 + 160
        );
        diff.data.set([gray, gray, gray, 255], offset);
        continue;
      }
      changedPixels += 1;
      let delta = 0;
      for (let channel = 0; channel < 3; channel += 1) {
        delta = Math.max(
          delta,
          Math.abs(expected.data[offset + channel] - actual.data[offset + channel])
        );
      }
      deltaSum += delta;
      maxDelta = Math.max(maxDelta, delta);
      if (delta > 8) significantPixels += 1;
      left = Math.min(left, x);
      top = Math.min(top, y);
      right = Math.max(right, x);
      bottom = Math.max(bottom, y);
      diff.data.set([255, 0, 85, 255], offset);
    }
  }

  return {
    changedPixels,
    significantPixels,
    meanDelta: deltaSum / (width * height),
    maxDelta,
    bounds: { x: left, y: top, width: right - left + 1, height: bottom - top + 1 },
    diff
  };
}

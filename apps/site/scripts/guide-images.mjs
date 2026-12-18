import sharp from 'sharp';
import { mkdir } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';

// Pixel bounds in the original 2x window captures. Keep the real labels and
// the controls needed for each step together, especially on narrow screens.
const regions = {
  import: ['imports', 16, 1248, 572, 180],
  library: ['workspace', 16, 1248, 1904, 300],
  order: ['workspace', 893, 18, 812, 84],
  handoff: ['workspace', 516, 122, 1792, 260],
  deck: ['workspace', 16, 400, 1120, 680],
  stems: ['workspace', 110, 606, 188, 188],
  effects: ['workspace', 16, 1096, 1380, 136],
  audio: ['audio', 240, 222, 1400, 1216],
  general: ['general', 42, 224, 1796, 914],
  automix: ['general', 950, 736, 882, 390],
  controllers: ['controllers', 32, 218, 1816, 1086],
  mapping: ['controllers', 48, 686, 660, 408],
  shortcuts: ['help', 840, 180, 1200, 434],
  compression: ['general', 48, 1326, 750, 260],
  models: ['storage', 160, 288, 1560, 722]
};

export async function writeGuideImages() {
  const output = new URL('../static/images/guide/', import.meta.url);
  await mkdir(output, { recursive: true });
  for (const [name, [scene, left, top, width, height]] of Object.entries(regions)) {
    const source = scene === 'workspace' ? 'workspace-020' : 'guide-020/' + scene;
    const file = new URL(`../../../assets/screenshots/${source}.png`, import.meta.url);
    await sharp(fileURLToPath(file)).extract({ left, top, width, height })
      .webp({ quality: 94 }).toFile(fileURLToPath(new URL(name + '.webp', output)));
  }
}

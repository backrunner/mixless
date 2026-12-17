import { readdirSync, statSync, writeFileSync } from 'node:fs';

// The ASSETS binding can omit Content-Length, which a byte range needs.
const media = new URL('../build/media/', import.meta.url);
const sizes = {};
for (const file of readdirSync(media, { recursive: true })) {
  if (!file.endsWith('.mp4')) continue;
  const url = new URL(file, media);
  sizes[`/media/${file.replaceAll('\\', '/')}`] = statSync(url).size;
}
writeFileSync(new URL('video-sizes.json', media), JSON.stringify(sizes));

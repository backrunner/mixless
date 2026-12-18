import { test, expect, type Page } from '@playwright/test';
import { readFileSync } from 'node:fs';

const releases = 'https://github.com/backrunner/mixless/releases';
function release(version: string, channel: 'stable' | 'beta') {
  return {
    version, channel, size: 128040757,
    bundled: { url: `${releases}/download/${version}/Mixless-macOS-${version.slice(1)}-with-models.dmg`, size: 374950944 },
    notes: `${releases}/tag/${version}`,
    checksum: `${releases}/download/${version}/SHA256SUMS.txt`
  };
}
const stable = release('v0.2.0', 'stable');
const beta = release('v0.1.0-beta.4', 'beta');
test.beforeEach(async ({ page }) => {
  // Deterministic browser coverage; the release resolver is also tested against live GitHub separately.
  await page.route('**/api/releases', route => route.fulfill({ json: { stable, beta, recommended: stable } }));
});

async function hydrated(page: Page) {
  await page.waitForFunction(() => document.documentElement.hasAttribute('data-svedocs-route'));
}

async function noOverflow(page: Page) {
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
}

test('download buttons stay opaque through hover, press and release', async ({ page }) => {
  await page.goto('/');
  await hydrated(page);
  const buttons = page.locator('.mx-primary[href="/download"]');
  await expect(buttons).toHaveCount(2);
  for (const button of await buttons.all()) {
    const checkTransition = async () => {
      const opaque = await button.evaluate(async el => {
        for (let i = 0; i < 12; i++) {
          await new Promise(requestAnimationFrame);
          const style = getComputedStyle(el);
          if (!style.backgroundColor.startsWith('rgb(') || !style.backgroundImage.includes('gradient')) return false;
        }
        return true;
      });
      expect(opaque).toBe(true);
    };
    await button.hover();
    await checkTransition();
    await page.mouse.down();
    await checkTransition();
    await page.mouse.move(1, 1);
    await page.mouse.up();
    await checkTransition();
  }
});

test('search opens with ordered chapters and supports keyboard selection', async ({ page }) => {
  await page.goto('/docs/');
  await hydrated(page);
  await page.keyboard.press('Control+k');
  const input = page.getByRole('combobox');
  await expect(input).toBeFocused();
  const options = page.getByRole('option');
  await expect(options.first()).toHaveText('Your first mix');
  await expect(options.nth(1)).toHaveText('Your music library');
  await expect(page.locator('.sd-search-results p')).toHaveCount(0);
  await expect(input).toHaveCSS('outline-style', 'none');
  await input.fill('zzznomatch');
  await expect(page.locator('.sd-search-content .sd-empty-state')).toBeVisible();
  await input.fill('MIDI');
  await expect(options.nth(1)).toBeVisible();
  await page.keyboard.press('ArrowDown');
  const selected = options.nth(1);
  await expect(selected).toHaveAttribute('aria-selected', 'true');
  await expect(input).toHaveAttribute('aria-activedescendant', await selected.getAttribute('id') as string);
  const href = await selected.getAttribute('href');
  await page.keyboard.press('Enter');
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(page).toHaveURL(url => url.pathname.replace(/\/$/, '') + url.hash === href);
});

for (const locale of ['en', 'zh'] as const) {
  const home = locale === 'zh' ? '/zh/' : '/';
  const docs = locale === 'zh' ? '/docs/zh' : '/docs';

  test(`${locale}: home, transitions, language and metadata`, async ({ page }, info) => {
    const errors: string[] = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.goto(home);
    await hydrated(page);
    await expect(page.locator('main')).toHaveCount(1);
    await expect(page.locator('h1')).toContainText(locale === 'zh' ? '混成一场演出' : 'into a DJ set');
    await expect(page.locator('html')).toHaveAttribute('lang', locale === 'zh' ? 'zh-CN' : 'en');
    await expect(page.locator('link[rel="canonical"]')).toHaveAttribute('href', new RegExp(`https://mixless.alkinum.com${locale === 'zh' ? '/zh' : '/'}/*$`));
    await expect(page.locator('link[hreflang="zh-CN"]')).toHaveCount(1);
    await expect(page.locator('meta[name="twitter:card"]')).toHaveAttribute('content', 'summary_large_image');
    await expect(page.locator('.mx-product img')).toBeVisible();
    // With width-descriptor srcset, naturalWidth is density-corrected CSS pixels.
    const sourceWidth = await page.locator('.mx-product img').evaluate(async (img: HTMLImageElement) => {
      const bitmap = await createImageBitmap(await (await fetch(img.currentSrc)).blob());
      const width = bitmap.width;
      bitmap.close();
      return width;
    });
    expect(sourceWidth).toBeGreaterThanOrEqual(840);
    await noOverflow(page);
    await expect(page).toHaveTitle(/mixless/);
    await expect(page.locator('.mx-release-badge')).toHaveText(locale === 'zh' ? '正式版' : 'Stable');
    await page.screenshot({ path: info.outputPath(`${locale}-home.png`), fullPage: true, animations: 'disabled' });

    const chapters = page.locator('.setlist a');
    await expect(chapters).toHaveCount(3);
    await expect(chapters.nth(1)).toContainText(locale === 'zh' ? '鼓点重叠' : 'Drums overlap');
    await chapters.nth(1).click();
    const session = page.locator('.mx-session');
    await expect(session).toBeVisible();
    await expect(session.locator('.chapters button').nth(1)).toHaveAttribute('aria-pressed', 'true');
    await expect(session.locator('.deck h3')).toHaveText(['A In Reverse', 'B Slipstream']);
    await page.keyboard.press('Escape');
    await expect(session).not.toBeVisible();
    await expect(chapters.nth(1)).toBeFocused();
    await page.locator('.mx-motion-toggle').click();
    await expect(page.locator('.mx-landing')).toHaveAttribute('data-motion', 'paused');
    expect(await page.locator('.mx-signal i').first().evaluate(el => getComputedStyle(el).animationPlayState)).toBe('paused');
    for (const layer of ['::before', '::after']) {
      const ambient = await page.locator('.mx-hero').evaluate((el, pseudo) => {
        const style = getComputedStyle(el, pseudo);
        return { state: style.animationPlayState, duration: parseFloat(style.animationDuration) };
      }, layer);
      expect(ambient.state).toBe('paused');
      expect(ambient.duration).toBeGreaterThanOrEqual(18);
    }
    await expect(page.locator('.mx-actions a').first()).toHaveAttribute('href', '/download');
    await page.locator('.mx-download-caption a').click();
    await expect(page.locator('#download-title')).toBeInViewport();
    expect(await page.locator('#downloads').evaluate(el => getComputedStyle(el).opacity)).toBe('1');
    const panel = page.locator('#downloads');
    await expect(panel.locator('a')).toHaveCount(4);
    await expect(panel).not.toContainText(/beta/i);
    await expect(panel.locator('a[href="/download"]')).toContainText('122.1 MB');
    const bundled = panel.locator('a[href="/download?variant=bundled"]');
    await expect(bundled).toHaveAccessibleDescription(locale === 'zh' ? /离线分轨/ : /Offline stem analysis/);
    await expect(bundled).toContainText('357.6 MB');
    await expect(panel.locator(`a[href="${stable.notes}"]`)).toBeVisible();
    await expect(panel.locator(`a[href="${releases}"]`)).toBeVisible();
    await panel.screenshot({ path: info.outputPath(`${locale}-downloads.png`), animations: 'disabled' });

    await page.locator('.mx-language').click();
    await expect(page).toHaveURL(locale === 'zh' ? /\/$/ : /\/zh\/?$/);
    await expect(page.locator('h1')).toContainText(locale === 'zh' ? 'Turn a playlist' : '把你的歌单');
    expect(errors).toEqual([]);
  });

  test(`${locale}: guide, local search, mobile navigation and anchors`, async ({ page }, info) => {
    await page.goto(`${docs}/`);
    await hydrated(page);
    await expect(page.locator('h1')).toHaveText(locale === 'zh' ? '第一次混音' : 'Your first mix');
    await page.locator('.sd-search-trigger').click();
    await expect(page.getByRole('dialog')).toBeVisible();
    await page.getByRole('combobox').fill('MIDI');
    const result = page.locator(`.sd-search-results a[href^="${docs}/midi"]`).first();
    await expect(result).toBeVisible();
    const results = await page.locator('.sd-search-results a').evaluateAll(links => links.map(a => a.getAttribute('href')!));
    expect(results.length).toBeGreaterThan(0);
    expect(results.every(href => locale === 'zh' ? href.includes('/zh/') : !href.includes('/zh/'))).toBe(true);
    await result.click();
    await expect(page).toHaveURL(new RegExp(`${docs}/midi`));
    await expect(page.getByRole('dialog')).toHaveCount(0);
    await noOverflow(page);
    await page.screenshot({ path: info.outputPath(`${locale}-guide.png`), fullPage: true, animations: 'disabled' });

    // Language switching keeps the current article rather than returning home.
    await page.locator('.mx-language').click();
    await expect(page).toHaveURL(new RegExp(locale === 'zh' ? '/docs/midi/?$' : '/docs/zh/midi/?$'));
    await page.goto(`${docs}/`);
    await hydrated(page);
    if (info.project.name === 'mobile') {
      const menu = page.locator('.mx-menu-button');
      await menu.click();
      await page.keyboard.press('Escape');
      await expect(menu).toBeFocused();
      await expect(menu).toHaveAttribute('aria-expanded', 'false');
      await menu.click();
      await expect(page.locator('.mx-menu-button')).toHaveAttribute('aria-expanded', 'true');
      await page.locator(`.mx-mobile-menu .sd-mobile-docnav a[href="${docs}/automix"]`).click();
      await expect(page).toHaveURL(new RegExp(`${docs}/automix`));
      await expect(page.locator('.mx-menu-button')).toHaveAttribute('aria-expanded', 'false');
    }
    const heading = page.locator('.sd-prose h2').first();
    const id = await heading.getAttribute('id');
    await page.goto(`${page.url().split('#')[0]}#${id}`);
    await expect(heading).toBeInViewport();
    expect(await heading.evaluate(el => el.getBoundingClientRect().top)).toBeGreaterThanOrEqual(65);
    await page.keyboard.press('Control+k');
    await expect(page.getByRole('dialog')).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('dialog')).toHaveCount(0);
  });
}

test('all public routes, assets, agent endpoints, missing routes and reduced motion', async ({ page, request }, info) => {
  // Sequential navigation across every route needs time for production network requests.
  test.setTimeout(120_000);
  const errors: string[] = [];
  page.on('pageerror', error => errors.push(error.message));
  for (const prefix of ['', '/zh']) {
    for (const slug of ['/', '/library/', '/automix/', '/decks/', '/audio/', '/midi/', '/shortcuts/', '/storage/', '/development/']) {
      const response = await page.goto(`/docs${prefix}${slug}`);
      expect(response?.status()).toBe(200);
      await expect(page.locator('main h1')).toBeVisible();
      await noOverflow(page);
    }
    for (const slug of ['privacy', 'support']) {
      const response = await page.goto(`${prefix}/${slug}/`);
      expect(response?.status()).toBe(200);
      await expect(page.locator('main h1')).toBeVisible();
      await noOverflow(page);
    }
  }
  for (const [path, content] of [
    ['/sitemap.xml', '<urlset'], ['/robots.txt', 'Sitemap:'],
    ['/llms.txt', 'mixless'], ['/llms-full.txt', 'mixless'],
    ['/docs/midi/index.md', '# Controllers\n'],
    ['/docs/zh/midi/index.md', '# 控制器\n']
  ]) {
    const response = await request.get(path);
    expect(response.status()).toBe(200);
    expect(await response.text()).toContain(content);
  }
  const missing = await page.goto('/no-such-page/');
  expect(missing?.status()).toBe(404);
  await expect(page.getByRole('heading', { name: 'Page not found' })).toBeVisible();
  await noOverflow(page);
  await page.emulateMedia({ reducedMotion: 'reduce', colorScheme: 'light' });
  await page.goto('/');
  await hydrated(page);
  for (const size of [32, 64]) {
    const favicon = page.locator(`link[rel="icon"][sizes="${size}x${size}"]`);
    await expect(favicon).toHaveAttribute('href', new RegExp(`/brand/favicon-${size}\\.png$`));
    const response = await request.get((await favicon.getAttribute('href'))!);
    expect(response.status()).toBe(200);
    expect(response.headers()['content-type']).toContain('image/png');
  }
  expect(await page.locator('.sd-root').evaluate(el => getComputedStyle(el).backgroundColor)).toBe('rgb(12, 12, 14)');
  expect(await page.locator('.setlist img').first().evaluate(el => getComputedStyle(el).transitionDuration)).toBe('0s');
  expect(await page.locator('.mx-signal i').first().evaluate(el => getComputedStyle(el).animationName)).toBe('none');
  for (const layer of ['::before', '::after']) {
    expect(await page.locator('.mx-hero').evaluate((el, pseudo) => getComputedStyle(el, pseudo).animationName, layer)).toBe('none');
  }
  await page.setViewportSize({ width: 360, height: 780 });
  await noOverflow(page);
  await page.screenshot({ path: info.outputPath('narrow-home.png'), fullPage: true, animations: 'disabled' });
  expect(errors).toEqual([]);
});

test('guide downloads go to the Worker even when served on the same origin', async ({ page }) => {
  await page.route('**/download*', route => route.fulfill({ status: 204 }));
  for (const docs of ['/docs/', '/docs/zh/']) {
    for (const [slug, suffixes] of [['', ['', '?asset=checksum']], ['storage/', ['?variant=bundled']]] as const) {
      await page.goto(docs + slug);
      await hydrated(page);
      for (const suffix of suffixes) {
        const href = '/download' + suffix;
        const link = page.locator(`.sd-prose a[href$="${href}"]`);
        await expect(link).toHaveAttribute('href', `https://mixless.alkinum.com${href}`);
        // Reproduce the production origin while running against the local Worker.
        await link.evaluate((el, path) => el.setAttribute('href', path), href);
        await Promise.all([
          page.waitForRequest(req => req.isNavigationRequest() && req.url().endsWith(href)),
          link.click()
        ]);
      }
    }
  }
});

test('only a beta ahead of stable adds download links', async ({ page }) => {
  const panel = page.locator('#downloads');
  for (const [version, visible] of [
    ['v0.2.0-beta.8', false],
    ['v0.2.1-beta.1', true],
    ['v0.10.0-beta.2', true],
    ['v1.0.0-beta.1', true],
    ['v0.1.99-beta.4', false],
    ['unknown-beta', false]
  ] as const) {
    const candidate = release(version, 'beta');
    await page.route('**/api/releases', route => route.fulfill({
      json: { stable, beta: candidate, recommended: stable }
    }), { times: 1 });
    await page.goto('/');
    await expect(panel.locator('.mx-release-status')).toContainText(stable.version);
    await expect(panel.locator('a[href="/download?channel=beta"]'), version).toHaveCount(visible ? 1 : 0);
    await expect(panel.locator('a[href="/download?channel=beta&variant=bundled"]'), version).toHaveCount(visible ? 1 : 0);
    if (visible) await expect(panel.locator('.mx-beta')).toContainText(version);
  }
});

test('a beta fallback is labeled once without duplicate installers', async ({ page }) => {
  await page.route('**/api/releases', route => route.fulfill({ json: { stable: null, beta, recommended: beta } }));
  await page.goto('/');
  await expect(page.locator('.mx-release-badge')).toHaveText('Beta');
  await expect(page.locator('.mx-release-status')).toContainText(beta.version);
  await expect(page.locator('#downloads a[href^="/download"]')).toHaveCount(2);
  await expect(page.locator('#downloads a[href*="channel=beta"]')).toHaveCount(0);
});

test('release service failure keeps a direct download and one release history link', async ({ page }) => {
  await page.route('**/api/releases', route => route.fulfill({ status: 503, json: { error: 'unavailable' } }));
  await page.goto('/');
  await expect(page.locator('.mx-release-policy')).toContainText('Release details unavailable');
  await expect(page.locator('#downloads a')).toHaveCount(2);
  await expect(page.locator('.mx-download-options a')).toHaveAttribute('href', '/download');
  await expect(page.locator('#downloads a', { hasText: 'All versions' })).toHaveAttribute('href', releases);
});

test('older releases do not advertise an unavailable model installer', async ({ page }) => {
  const standardOnly = { ...beta, bundled: null };
  await page.route('**/api/releases', route => route.fulfill({ json: { stable: null, beta: standardOnly, recommended: standardOnly } }));
  await page.goto('/');
  await expect(page.locator('.mx-release-status')).toContainText(beta.version);
  await expect(page.locator('#downloads a[href*="variant=bundled"]')).toHaveCount(0);
  await expect(page.locator('.mx-download-options a')).toHaveAttribute('href', '/download');
});

test('video byte ranges match the source when seeking and probing the end', async ({ request }) => {
  for (const movie of ['/media/automix-020.mp4', '/media/night-shift/performance.mp4']) {
    const bytes = readFileSync(`static${movie}`);
    const size = bytes.length;
    const mid = Math.floor(size / 2);
    const head = await request.head(movie);
    expect(head.headers()['accept-ranges']).toBe('bytes');
    expect(head.headers()['content-length']).toBe(String(size));
    for (const [range, start, end] of [
      [`${mid}-${mid + 63}`, mid, mid + 63],
      ['-32', size - 32, size - 1],
      [`${size - 16}-`, size - 16, size - 1]
    ] as const) {
      const response = await request.get(movie, { headers: { Range: `bytes=${range}` } });
      expect(response.status()).toBe(206);
      expect(response.headers()['content-range']).toBe(`bytes ${start}-${end}/${size}`);
      expect(response.headers()['content-length']).toBe(String(end - start + 1));
      expect((await response.body()).equals(bytes.subarray(start, end + 1))).toBe(true);
    }
    const pastEnd = await request.get(movie, { headers: { Range: `bytes=${size}-` } });
    expect(pastEnd.status()).toBe(416);
    expect(pastEnd.headers()['content-range']).toBe(`bytes */${size}`);
  }
});

for (const locale of ['en', 'zh']) {
  test(`${locale}: load the demo on demand, seek, close and replay`, async ({ page, request }) => {
    const movie = '/media/automix-020.mp4';
    const loads: string[] = [];
    page.on('request', r => { if (r.url().endsWith(movie)) loads.push(r.url()); });
    await page.goto(locale === 'zh' ? '/zh/' : '/');
    await hydrated(page);
    const trigger = page.locator('.mx-product .recording');
    await expect(trigger).toHaveAttribute('href', movie);
    await expect(trigger.locator('.duration')).toHaveText('1:32');
    expect(loads).toEqual([]);
    const response = await request.get(movie, { headers: { Range: 'bytes=0-31' } });
    expect(response.status()).toBe(206);
    expect(response.headers()['content-type']).toContain('video/mp4');
    expect((await response.body()).toString('ascii', 4, 8)).toBe('ftyp');

    const player = page.locator('dialog:has(video)');
    const video = player.locator('video');
    await trigger.click();
    await expect(player).toBeVisible();
    await expect(video).toHaveAttribute('controls', '');
    await expect(video.locator('track')).toHaveAttribute('src', `/media/automix-020.${locale}.vtt`);
    // Some Linux Chromium builds omit proprietary codecs. Exercise the actual
    // unsupported-media state there and run the decoder path in a capable browser.
    if (await video.evaluate((v: HTMLVideoElement) => !!v.canPlayType('video/mp4; codecs="avc1.640028, mp4a.40.2"'))) {
      await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(0);
      expect(await video.evaluate((v: HTMLVideoElement) => v.muted)).toBe(false);
      expect(await video.evaluate((v: HTMLVideoElement) => Math.round(v.duration))).toBe(92);
      await video.evaluate((v: HTMLVideoElement) => { v.textTracks[0].mode = 'hidden'; });
      await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.textTracks[0].cues?.length)).toBe(7);
      const chapters = player.locator('.chapters button');
      await chapters.nth(1).click();
      await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(57);
      await expect(chapters.nth(1)).toHaveAttribute('aria-pressed', 'true');
      await chapters.first().click();
      await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeLessThan(5);
      await expect(chapters.first()).toHaveAttribute('aria-pressed', 'true');
    } else {
      await expect(player.getByRole('alert')).toBeVisible();
    }
    await page.keyboard.press('Escape');
    await expect(player).not.toBeVisible();
    await expect(trigger).toBeFocused();
    await expect(video).not.toHaveAttribute('src');
    expect(await video.evaluate((v: HTMLVideoElement) => v.paused)).toBe(true);
    await trigger.press('Enter');
    await expect(player).toBeVisible();
    await player.locator('.bar button').click();
    await expect(player).not.toBeVisible();
  });
}

test('demo errors give an alternative and release the player for a retry', async ({ page }) => {
  await page.route('**/media/*.mp4', route => route.abort());
  await page.goto('/');
  await hydrated(page);
  await page.locator('.recording').click();
  const error = page.getByRole('alert');
  await expect(error).toContainText('video');
  await expect(error.getByRole('link')).toHaveAttribute('href', '/media/automix-020.mp4');
  await page.keyboard.press('Escape');
  await expect(page.locator('video')).not.toHaveAttribute('src');
});

for (const locale of ['en', 'zh'] as const) {
  test(`${locale}: Night Shift loads on demand and keeps time across solo, pause and seek`, async ({ page }, info) => {
    const loads: string[] = [];
    page.on('request', r => {
      if (/\.mp[34]$/.test(r.url())) loads.push(r.url().split('/').pop()!);
    });
    await page.goto(locale === 'zh' ? '/zh/' : '/');
    await hydrated(page);
    const trigger = page.locator('.preview');
    await expect(trigger).toHaveAttribute('href', '/media/night-shift/performance.mp4');
    await expect(trigger.locator('.duration')).toHaveText('0:39');
    expect(loads).toEqual([]);
    await trigger.click();
    const player = page.locator('.mx-session');
    const slider = player.getByRole('slider');
    const time = () => slider.evaluate((el: HTMLInputElement) => el.valueAsNumber);
    const toggle = player.locator('.toggle');
    const parts = player.locator('.parts button');
    const chapters = player.locator('.chapters button');
    await expect.poll(time).toBeGreaterThan(0.1);
    expect(loads).toEqual(['mix.mp3']);
    await chapters.nth(1).click();
    await expect.poll(time).toBeGreaterThan(8);
    await expect(player.locator('.wave path').first()).toHaveAttribute('d', /^M0,/);
    await parts.nth(2).click();
    await expect(parts.nth(2)).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(time).toBeGreaterThan(8.3);
    expect(loads).toEqual(['mix.mp3', 'drums.mp3']);
    await toggle.click();
    const paused = await time();
    for (const part of [1, 3, 4, 0]) {
      await parts.nth(part).click();
      await expect(parts.nth(part)).toHaveAttribute('aria-pressed', 'true');
      expect(await time()).toBe(paused);
    }
    expect(loads).toEqual(['mix.mp3', 'drums.mp3', 'vocals.mp3', 'bass.mp3', 'instruments.mp3']);
    await slider.press('End');
    expect(await time()).toBe(39);
    await expect(chapters.last()).toHaveAttribute('aria-pressed', 'true');
    await toggle.click();
    await expect.poll(time).toBeLessThan(4);
    await chapters.last().click();
    await expect.poll(time).toBeGreaterThan(16);
    await player.screenshot({ path: info.outputPath(`${locale}-night-shift.png`) });
    await page.keyboard.press('Escape');
    await expect(player).not.toBeVisible();
    await expect(trigger).toBeFocused();
    await trigger.press('Enter');
    await expect(parts.first()).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(time).toBeGreaterThan(0);
    await expect(parts.nth(1)).toContainText('0:28');
    await parts.nth(1).click();
    await expect.poll(time).toBeGreaterThan(28);
    await expect(chapters.last()).toHaveAttribute('aria-pressed', 'true');
    await player.locator('.close').click();
    await expect(player).not.toBeVisible();
  });
}

test('Night Shift keeps both waveforms and the running audio source across listening points', async ({ page }) => {
  await page.addInitScript(() => {
    const start = AudioBufferSourceNode.prototype.start;
    AudioBufferSourceNode.prototype.start = function (...args) {
      const root = document.documentElement;
      root.dataset.audioStarts = String(Number(root.dataset.audioStarts ?? 0) + 1);
      return start.apply(this, args);
    };
  });
  await page.goto('/');
  await hydrated(page);
  await page.locator('.preview').click();
  const player = page.locator('.mx-session');
  const slider = player.getByRole('slider');
  const waves = () => player.locator('.wave path').evaluateAll(paths => paths.map(p => p.getAttribute('d')));
  await expect(player.locator('.toggle')).toHaveAccessibleName('Pause');
  const initial = await waves();
  expect(initial).toHaveLength(2);
  for (const [index, edge] of [8, 16].entries()) {
    await slider.evaluate((el: HTMLInputElement, time) => {
      el.valueAsNumber = time - 0.5;
      el.dispatchEvent(new Event('input', { bubbles: true }));
    }, edge);
    await expect(player.locator('.chapters button').nth(index + 1)).toHaveAttribute('aria-pressed', 'true');
    expect(await waves()).toEqual(initial);
    // Only the initial play and the explicit seeks may start a new source.
    await expect(page.locator('html')).toHaveAttribute('data-audio-starts', String(index + 2));
  }
});

test('Night Shift recovers from failed audio and ignores a delayed request after close', async ({ page }) => {
  await page.route('**/night-shift/mix.mp3', route => route.abort(), { times: 1 });
  await page.goto('/');
  await hydrated(page);
  await page.locator('.preview').click();
  const player = page.locator('.mx-session');
  await expect(player.getByRole('status')).toContainText('load this audio');
  await player.getByRole('button', { name: 'Try again' }).click();
  await expect(player.locator('.toggle')).toHaveAccessibleName('Pause');
  let release!: () => void;
  const pending = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/night-shift/bass.mp3', async route => {
    await pending;
    await route.continue();
  });
  await player.getByRole('button', { name: 'Bass' }).click();
  await expect(player.getByRole('status')).toContainText('Loading');
  await page.keyboard.press('Escape');
  release();
  await page.locator('.setlist a').last().click();
  await expect(player.locator('.toggle')).toHaveAccessibleName('Pause');
  await expect(player.locator('.parts button').first()).toHaveAttribute('aria-pressed', 'true');
  await expect(player.locator('.chapters button').last()).toHaveAttribute('aria-pressed', 'true');
});

test('the same Night Shift video and all three cue points work without JavaScript', async ({ browser, request, baseURL }) => {
  const page = await browser.newPage({ baseURL, javaScriptEnabled: false });
  try {
    await page.goto('/');
    const movie = '/media/night-shift/performance.mp4';
    await expect(page.locator('.preview')).toHaveAttribute('href', movie);
    const links = page.locator('.setlist a');
    for (const [index, time] of [0, 8, 16].entries()) {
      await expect(links.nth(index)).toHaveAttribute('href', movie + '#t=' + time);
    }
    const response = await request.get(movie, { headers: { Range: 'bytes=0-31' } });
    expect(response.status()).toBe(206);
    expect(response.headers()['content-type']).toContain('video/mp4');
    expect((await response.body()).toString('ascii', 4, 8)).toBe('ftyp');
  } finally {
    await page.close();
  }
});

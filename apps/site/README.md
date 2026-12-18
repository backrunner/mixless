# mixless website

The official website and user guide, built with **svedocs / svedocs-cli 0.5.0** and SvelteKit 3. Pages are prerendered with a custom dark theme, product landing, local search, and English/Chinese content. A small Cloudflare Worker resolves current GitHub releases for direct downloads; it needs no credentials.

## Develop and validate

Requires Node.js 22.17+ and the pnpm version pinned in `package.json`.

```sh
pnpm install --frozen-lockfile
pnpm dev
pnpm check
pnpm check:content
pnpm test:releases
pnpm build
pnpm exec playwright install chromium
pnpm test:e2e
```

Run these commands in `apps/site`, or use `pnpm -C apps/site` from the repository root. `check:content` validates internal links, assets, and complete translation coverage. CI runs the same checks, build, and desktop/mobile browser smoke tests.

## Content and design

- `content/pages/index.md` owns home metadata and the Markdown representation for agents. Other standalone pages are privacy and support.
- `content/docs` contains the user guide. Chinese mirrors the same paths under `zh` in both content roots. English routes are `/` and `/docs`; Chinese routes are `/zh` and `/docs/zh`.
- `src/lib/landing` owns the responsive workspace image, Night Shift player and chapter links. The main click opens the interactive mix. A direct MP4 link works without JavaScript or Web Audio. The app recording is available under the image. Keep the original MP4 and its two caption tracks in sync with the chapter times in `Demo.svelte`.
- The [brand skill](../../.agents/skills/mixless-brand/SKILL.md) defines lowercase spelling, wordmark tracking, palette, and image capture rules. `Wordmark.svelte` is shared by the navbar, footer, and download panel.
- `src/lib/theme` replaces navigation and footer through the public svedocs component contract.
- `src/lib/styles/theme.css` restyles reading surfaces and tools. The framework CSS retains accessible dialog and content behavior; the default home, pixel decoration, header and footer are not used.
- Reading pages use the framework's `plain` mode and open article columns. The hero divider is the single heading separator; prose headings have no decorative border or extra top padding. Keep table, code, navigation and focus boundaries intact. `tests/reading.spec.ts` audits every English/Chinese reading route at desktop/mobile widths under both OS color preferences and saves screenshots plus computed style evidence.
- `src/lib/messages.ts` contains translated interface and landing copy. Use `resolveLocalizedHref` for internal component links.

## Night Shift

Night Shift features original music made for the demo with locally generated ACE Music vocals and instrumentation. We evaluated all 12 directed pairs from the four source tracks in mixless 0.2.0. Slipstream → In Reverse had the highest planner score among the overlapping transitions that ran without fallback. We also listened to the renders. Best order placed this pair together in Overpass → Slipstream → In Reverse.

The player and waveform video use one uninterrupted excerpt from 118.5 to 157.5 seconds of that render. The only edits are a constant gain and fades at the two outer edges. The three links seek to the opening, drum overlap and bass change within this take. For future selections, audition the handoff and exclude fallback plans, hard cuts and internal splices.

The mix and four stems in `static/media/night-shift` share a 39-second clock. mixless separated the master for solo listening. Only requested audio loads. Regenerate `night-shift.json` with the audio and update the listening points in `session.ts` together. The timeline stores 400 waveform samples per physical deck, crossfader positions at 20 Hz and one level digit per 100 ms of each audio file. Deck A carries In Reverse and deck B carries Slipstream throughout.

The separate 92-second recording shows one continuous native 0.2.0 Best order session. BackRunner’s Summer Endpoint leads into BubbleCan’s Don’t trust me, followed by BackRunner’s Neon. The second link seeks to 0:57. The video follows the engine master with a constant gain and short fades at the beginning and end.

The site uses `assets/screenshots/workspace-020.png` for the landing page and social card. The README uses the same capture with transparent rounded corners and links to the original PNG. Keep original recordings, working files and social exports out of the site build.

The root and catch-all routes share `SitePage.svelte`, preserving svedocs page loading, search, metadata, alternate languages and compiled Markdown. Keep the generated Markdown-twin and `llms.txt` routes connected.

## Product assets

```sh
pnpm assets
```

This regenerates the committed site icon, transparent rounded favicons, rounded README icon and screenshot, responsive WebP screenshots, intrinsic-size metadata, and social card from the repository's `assets/branding` and `assets/screenshots`. The guide uses focused WebP crops from the full 0.2.0 workspace and the original 2× native windows under `assets/screenshots/guide-020/`. `scripts/guide-images.mjs` defines bounds in source pixels. When a control changes, recapture the window, inspect the crop and update the intrinsic dimensions, alt text and instructions in both languages. Figure links open the native-size image even without JavaScript.

Native capture provenance is recorded in `assets/screenshots/capture.json`; the workspace source must be at least 2560 px wide. Keep source screenshots real; inspect the generated files after an asset change. README and favicon corners are baked into their alpha channels because those surfaces do not support CSS rounding. Fonts use the system stack and do not contact a font CDN.

## Hosting

`pnpm build` writes the static site to `build/` and indexes MP4 sizes for seeking. Wrangler publishes those files using Cloudflare Workers Static Assets. `wrangler.jsonc` owns the `mixless-site` Worker and its custom domain, `mixless.alkinum.com`, in the Alkinum account. `worker.mjs` handles `/download`, `/api/releases` and byte ranges for the two demo videos. Add any new demo MP4 paths to `run_worker_first`. Other requests use the `ASSETS` binding. No secrets are needed.

After the validation commands above pass, deploy from `apps/site` using an authenticated Wrangler session:

```sh
pnpm exec wrangler whoami
pnpm run deploy
```

By default Playwright starts a local Worker on port 4174 to exercise the deployed routing and video streaming code. The optional static host (`node scripts/serve-build.mjs 4175`) shares the release resolver and range parser. Plain static hosting or `svedocs preview` alone does not serve the download endpoints.

For a deployment preview without publishing, run `pnpm build && pnpm exec wrangler deploy --dry-run --no-autoconfig`. Credentials stay in Wrangler's local login or the deployment environment; never put them in the repository. Deployment is manual; the website CI only validates and uploads a build artifact.

The default canonical origin is `https://mixless.alkinum.com`. To target another domain, set `SITE_URL` at build time:

```sh
SITE_URL=https://example.com pnpm build
```

Wrangler serves unknown paths with `404.html` **and HTTP 404** and redirects HTML paths to extensionless URLs with a trailing slash, matching svedocs static canonicals and sitemap URLs. The server hook writes the page language into prerendered HTML before JavaScript runs. The output includes `sitemap.xml`, `robots.txt`, per-page Markdown, `llms.txt`, and `llms-full.txt`. No SPA fallback or server-side AI/search endpoint is needed.

Building alone does not publish the site. `pnpm run deploy` invokes this project's deployment script and attaches the configured custom domain; plain `pnpm deploy` is pnpm's separate workspace deployment command. After deploying, verify the English and Chinese homepages, a docs page and local search, missing-route status, and sitemap on the production domain. Changing `SITE_URL` also requires matching the custom domain in `wrangler.jsonc`.

Run the SEO checks against the actual Cloudflare asset router after building:

```sh
pnpm exec wrangler dev --ip 127.0.0.1 --port 4175
# In another terminal:
SITE_TEST_URL=http://127.0.0.1:4175 pnpm test:seo
# After publishing:
SITE_TEST_URL=https://mixless.alkinum.com pnpm test:seo
```

The checks cover all 24 public routes with JavaScript disabled and a Googlebot user agent, title uniqueness, descriptions, canonical URLs without redirects, reciprocal hreflang, structured data, social assets, hydrated titles, language switching, and HTTP 404. A Googlebot user agent is a response-parity check; actual Google crawl and indexing state must be checked in Search Console. Each run attaches a per-page `seo-audit.json` report to the Playwright results.

## Release downloads

`/download` redirects directly to the latest published stable macOS DMG. If GitHub has no stable release (404 from its `/latest` endpoint), it selects the latest published beta with a complete installer. Drafts and alpha releases are excluded. `/download?channel=beta` explicitly selects beta; `/download?asset=checksum` follows the recommended release's SHA256SUMS. Existing release asset filenames remain case sensitive. The homepage only lists a separate beta when its major, minor or patch version is higher than stable. Older betas remain accessible via the explicit channel URL and GitHub Releases. The installation guide links to checksums and source code. Use `data-sveltekit-reload` on download links in Markdown as well as components so the browser reaches the Worker instead of the catch-all page.

The GitHub API is cached at the edge for five minutes; downloads use non-cacheable redirects so release updates do not require a site rebuild. `/api/releases` supplies the displayed version, channel, size, notes and checksum availability. During an API failure, the UI explains that details are unavailable and direct downloads fall back to GitHub Releases. An incomplete stable release is an error, not a reason to silently substitute beta.

`pnpm test:releases` verifies selection and redirects with synthetic feeds. Browser tests mock release metadata for repeatability; separately probe `/api/releases` and `/download` against GitHub and confirm the selected real DMG URL after deploying.

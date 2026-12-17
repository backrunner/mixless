import { defineConfig } from 'svedocs/config';
import { en, zh } from './src/lib/messages.ts';

const url = process.env.SITE_URL ?? 'https://mixless.alkinum.com';

export default defineConfig({
  site: {
    name: 'mixless', title: 'mixless', url,
    description: 'Mix local tracks on two decks or let AutoMix play your set. Free, open-source DJ software for macOS.'
  },
  build: { mode: 'static' },
  theme: {
    defaultMode: 'dark',
    readingStyle: 'plain',
    palette: { accent: '#ffb224', neutral: '#0c0c0e' },
    fonts: {
      sans: '-apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans SC", sans-serif',
      display: '-apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
      mono: '"SFMono-Regular", Consolas, monospace'
    },
    radius: '10px',
    brand: { label: 'mixless', href: '/', logo: '/brand/icon.png', mark: false },
    nav: [
      { label: 'Demo', labelKey: 'site.workspace', href: '/#demo' },
      { label: 'AutoMix', href: '/#automix' },
      { label: 'Guide', labelKey: 'site.guide', href: '/docs' },
      { label: 'GitHub', href: 'https://github.com/backrunner/mixless' }
    ],
    footer: { text: 'mixless', links: [] }
  },
  images: false,
  search: { provider: 'local', scope: 'current' },
  ai: false,
  agent: { negotiation: false },
  source: { editBaseUrl: 'https://github.com/backrunner/mixless/edit/main/apps/site' },
  checks: { translations: true },
  i18n: {
    defaultLocale: 'en', prefixDefaultLocale: false,
    locales: [
      { code: 'en', label: 'English', path: 'en', hreflang: 'en', dir: 'ltr' },
      { code: 'zh', label: '中文', path: 'zh', hreflang: 'zh-CN', dir: 'ltr' }
    ],
    messages: { en, zh }
  },
  seo: {
    // The framework already includes WebSite under each page's isPartOf.
    sitemap: true, robots: true, defaultAuthor: 'Alkinum', defaultAuthorType: 'Organization', ogImage: false
  }
});

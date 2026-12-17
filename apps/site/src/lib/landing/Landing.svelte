<script lang="ts">
  import { onMount } from 'svelte';
  import type { SvedocsThemeContext } from 'svedocs/theme/types';
  import { resolveLocalizedHref } from 'svedocs/theme/headless';
  import Tracklist from './Tracklist.svelte';
  import Session from './Session.svelte';
  import Wordmark from '../brand/Wordmark.svelte';
  import Demo from './Demo.svelte';
  import './landing.css';
  let { context }: { context: SvedocsThemeContext } = $props();
  const releases = 'https://github.com/backrunner/mixless/releases';
  const features = [
    { key: 'order', href: '/docs/automix' },
    { key: 'stems', href: '/docs/storage' },
    { key: 'manual', href: '/docs/decks' }
  ];
  const guides = [
    { key: 'start', href: '/docs' },
    { key: 'audio', href: '/docs/audio' },
    { key: 'midi', href: '/docs/midi' }
  ];
  type Release = {
    version: string;
    channel: 'stable' | 'beta';
    size: number;
    notes: string;
    checksum: string | null;
    bundled?: { url: string; size: number } | null;
  };
  function sizeLabel(bytes: number) {
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  }

  let release = $state<Release | null>(null);
  let beta = $state<Release | null>(null);
  let status = $state<'loading' | 'ready' | 'unavailable'>('loading');
  let session: Session;
  const listen = (index: number) => session.open(index);
  let motion = $state(true);
  onMount(() => {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 10000);
    fetch('/api/releases', { signal: controller.signal })
      .then((response) => {
        if (!response.ok) throw new Error('Unavailable');
        return response.json();
      })
      .then((data) => {
        release = data.recommended;
        beta = data.beta;
        status = release ? 'ready' : 'unavailable';
      })
      .catch(() => {
        status = 'unavailable';
      })
      .finally(() => clearTimeout(timeout));
    return () => {
      controller.abort();
      clearTimeout(timeout);
    };
  });
</script>

<div class="mx-landing" data-motion={motion ? 'playing' : 'paused'}>
  <section class="mx-hero" id="workspace" aria-label={context.t('site.workspace')}>
    <div class="mx-container mx-hero-content">
      <div class="mx-intro">
        <div class="mx-kicker">
          <span class="mx-signal" aria-hidden="true">
            {#each [0, 1, 2, 3, 4] as i}<i style={`--i:${i}`}></i>{/each}
          </span>
          {context.t('hero.kicker')}
        </div>
        <h1>{context.t('hero.first')}<br /><span>{context.t('hero.second')}</span></h1>
        <p class="mx-hero-description">{context.t('hero.description')}</p>
        <div class="mx-actions">
          <a class="mx-button mx-primary" href="/download" data-sveltekit-reload>
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v12m-5-5 5 5 5-5M5 16v4h14v-4" /></svg>
            {context.t('site.releases')}
          </a>
          <a class="mx-text-link" href={resolveLocalizedHref('/docs', context)}>
            {context.t('hero.guide')} <span aria-hidden="true">→</span>
          </a>
        </div>
        <div class="mx-download-caption">
          <span>
            {release
              ? `${release.version} ${context.t(`download.${release.channel}`)}`
              : context.t('download.platform')}
          </span>
          <a href="#downloads">{context.t('download.other')}</a>
        </div>
      </div>
      <Demo {context} {listen} />
    </div>
    <div class="mx-container mx-motion">
      <button class="mx-motion-toggle" type="button" aria-pressed={!motion} onclick={() => (motion = !motion)}>
        <svg viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
          <path d={motion ? 'M4 3h3v10H4zm5 0h3v10H9z' : 'M4 2l10 6-10 6z'} />
        </svg>
        {context.t(motion ? 'motion.pause' : 'motion.play')}
      </button>
    </div>
  </section>

  <Session {context} bind:this={session} />

  <section class="mx-feature-row mx-container" aria-label={context.t('site.workspace')}>
    {#each features as feature}
      <a class="mx-feature" href={resolveLocalizedHref(feature.href, context)}>
        <svg viewBox="0 0 32 32" aria-hidden="true">
          {#if feature.key === 'order'}
            <path d="M3 8h5c7 0 8 16 15 16h6m-5-5 5 5-5 5M3 24h5c2 0 3-1 5-4m5-8c2-3 3-4 6-4h5m-5-5 5 5-5 5" />
          {:else if feature.key === 'stems'}
            <path d="M3 14v5M8 7v18M13 11v10M18 3v26M23 9v14M28 13v6" />
          {:else}
            <path d="M6 4v6m0 5v13M16 4v16m0 5v3M26 4v8m0 5v11M3 10h6v5H3zM13 20h6v5h-6zM23 12h6v5h-6z" />
          {/if}
        </svg>
        <h2>{context.t(`workspace.${feature.key}`)}<span aria-hidden="true">→</span></h2>
        <p>{context.t(`workspace.${feature.key}Text`)}</p>
      </a>
    {/each}
  </section>

  <section id="automix" class="mx-automix mx-container">
    <div class="mx-automix-copy">
      <p class="mx-eyebrow">AutoMix</p>
      <h2>{context.t('automix.first')}<br />{context.t('automix.second')}</h2>
      <p>{context.t('automix.description')}</p>
      <a class="mx-text-link" href={resolveLocalizedHref('/docs/automix', context)}>
        {context.t('automix.link')} <span aria-hidden="true">↗</span>
      </a>
    </div>
    <Tracklist {context} {listen} />
  </section>

  <section class="mx-guide mx-container">
    <div>
      <p class="mx-eyebrow">{context.t('guide.eyebrow')}</p>
      <h2>{context.t('guide.title')}</h2>
      <p class="mx-guide-description">{context.t('guide.description')}</p>
    </div>
    <div class="mx-guide-links">
      {#each guides as guide, i}<a href={resolveLocalizedHref(guide.href, context)}>
          <span class="mx-guide-number" aria-hidden="true">0{i + 1}</span>
          <div>
            <h3>{context.t(`guide.${guide.key}`)}</h3>
            <p>{context.t(`guide.${guide.key}Text`)}</p>
          </div>
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12h14m-6-6 6 6-6 6" /></svg>
        </a>{/each}
    </div>
  </section>

  <section id="downloads" class="mx-download-section mx-container" aria-labelledby="download-title">
    <div class="mx-download-intro">
      <img src="/brand/icon.png" width="80" height="80" alt="" loading="lazy" />
      <div>
        <p class="mx-eyebrow">{context.t('download.eyebrow')}</p>
        <h2 id="download-title">{context.t('closing.title')}</h2>
      </div>
    </div>
    <div class="mx-download-grid">
      <div class="mx-download-main">
        <div class="mx-download-heading">
          <Wordmark /><span class="mx-release-badge">
            {release ? context.t(`download.${release.channel}`) : 'macOS'}
          </span>
        </div>
        <p class="mx-system">{context.t('download.platform')}<br />{context.t('download.arch')}</p>
        <a class="mx-button mx-primary" href="/download" data-sveltekit-reload>
          {context.t('download.standard')} <span aria-hidden="true">↓</span>
        </a>
        <p class="mx-release-policy">{context.t('download.standardDetail')}</p>
        <p class="mx-release-status" aria-live="polite">
          {#if release}
            {release.version} {sizeLabel(release.size)} (DMG)
          {:else}
            {context.t(status === 'loading' ? 'download.loading' : 'download.unavailable')}
          {/if}
        </p>
        {#if release?.channel === 'beta'}
          <p class="mx-release-policy">{context.t('download.betaNotice')}</p>
        {/if}
      </div>
      <div class="mx-download-options">
        <h3>{context.t('download.other')}</h3>
        {#if release?.bundled}
          <a href="/download?variant=bundled" data-sveltekit-reload>
            <span>
              {context.t('download.bundled')}
              <small>{sizeLabel(release.bundled.size)}<br />{context.t('download.bundledDetail')}</small>
            </span>
            <span aria-hidden="true">↓</span>
          </a>
        {/if}
        {#if beta}
          <a href="/download?channel=beta" data-sveltekit-reload>
            <span>{context.t('download.latestBeta')}<small>{beta.version}</small></span>
            <span aria-hidden="true">↓</span>
          </a>
        {/if}
        {#if beta?.bundled && release?.channel === 'stable'}
          <a href="/download?channel=beta&variant=bundled" data-sveltekit-reload>
            <span>
              {context.t('download.betaBundled')}
              <small>{beta.version} {sizeLabel(beta.bundled.size)}</small>
            </span>
            <span aria-hidden="true">↓</span>
          </a>
        {/if}
        <a href={release?.notes ?? releases}>
          <span>{context.t('download.notes')}</span><span aria-hidden="true">↗</span>
        </a>
        <a href={releases}>
          <span>{context.t('download.history')}</span><span aria-hidden="true">↗</span>
        </a>
        {#if release?.checksum}
          <a href="/download?asset=checksum" data-sveltekit-reload>
            <span>{context.t('download.checksum')}<small>SHA-256</small></span>
            <span aria-hidden="true">↓</span>
          </a>
        {/if}
        <a href="https://github.com/backrunner/mixless/archive/refs/heads/main.zip">
          <span>{context.t('download.source')}<small>ZIP (MPL 2.0)</small></span>
          <span aria-hidden="true">↓</span>
        </a>
      </div>
    </div>
    <p class="mx-download-footnote">
      {context.t('download.macOnly')}
      <a href={resolveLocalizedHref('/docs/development', context)}>{context.t('download.build')}</a>
    </p>
  </section>
</div>

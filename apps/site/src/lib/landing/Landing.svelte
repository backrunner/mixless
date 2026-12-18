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
    bundled?: { url: string; size: number } | null;
  };
  function sizeLabel(bytes: number) {
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  }

  // Release tags use vX.Y.Z and vX.Y.Z-beta.N. A beta of the same version precedes stable.
  function newerBeta(primary: Release | null, candidate: Release | null) {
    if (primary?.channel !== 'stable' || candidate?.channel !== 'beta') return null;
    const stable = /^v?(\d+)\.(\d+)\.(\d+)$/.exec(primary.version);
    const beta = /^v?(\d+)\.(\d+)\.(\d+)-beta(?:\.[a-z0-9-]+)*$/i.exec(candidate.version);
    if (!stable || !beta) return null;
    for (let i = 1; i <= 3; i++) {
      const diff = Number(beta[i]) - Number(stable[i]);
      if (diff !== 0) return diff > 0 ? candidate : null;
    }
    return null;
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
        beta = newerBeta(release, data.beta);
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

{#snippet downloadIcon()}
  <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v12m-5-5 5 5 5-5M5 16v4h14v-4" /></svg>
{/snippet}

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
            {@render downloadIcon()}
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
    <div class="mx-download-grid">
      <div class="mx-download-intro">
        <div class="mx-download-heading">
          <img src="/brand/icon.png" width="72" height="72" alt="" loading="lazy" />
          <div>
            <div class="mx-release-status" aria-live="polite">
              <Wordmark />
              {#if release}
                <span class="mx-release-badge">{context.t(`download.${release.channel}`)}</span>
                <span>{release.version}</span>
              {/if}
            </div>
            <h2 id="download-title">{context.t('closing.title')}</h2>
          </div>
        </div>
        <p class="mx-system">{context.t('download.requirements')}</p>
        {#if !release}
          <p class="mx-release-policy" role="status">
            {context.t(status === 'loading' ? 'download.loading' : 'download.unavailable')}
          </p>
        {/if}
      </div>
      <div class="mx-download-options">
        <div>
          <a class="mx-button mx-primary" href="/download" data-sveltekit-reload aria-describedby="standard-detail">
            {@render downloadIcon()}
            {context.t('download.standard')}
            {#if release}<small>{sizeLabel(release.size)}</small>{/if}
          </a>
          <p id="standard-detail">{context.t('download.standardDetail')}</p>
        </div>
        {#if release?.bundled}
          <div>
            <a class="mx-button mx-secondary" href="/download?variant=bundled" data-sveltekit-reload aria-describedby="bundled-detail">
              {@render downloadIcon()}
              {context.t('download.bundled')}
              <small>{sizeLabel(release.bundled.size)}</small>
            </a>
            <p id="bundled-detail">{context.t('download.bundledDetail')}</p>
          </div>
        {/if}
      </div>
    </div>
    {#if beta}
      <div class="mx-download-row mx-beta">
        <span>{context.t('download.latestBeta')} <span>{beta.version}</span></span>
        <div class="mx-download-links">
          <a href="/download?channel=beta" data-sveltekit-reload>
            {context.t('download.betaStandard')} <span aria-hidden="true">↓</span>
          </a>
          {#if beta.bundled}
            <a href="/download?channel=beta&variant=bundled" data-sveltekit-reload>
              {context.t('download.betaBundled')} <span aria-hidden="true">↓</span>
            </a>
          {/if}
        </div>
      </div>
    {/if}
    <div class="mx-download-row">
      <p>{context.t('download.macOnly')}</p>
      <div class="mx-download-links">
        {#if release?.notes && release.notes !== releases}
          <a href={release.notes}>{context.t('download.notes')} <span aria-hidden="true">↗</span></a>
        {/if}
        <a href={releases}>{context.t('download.history')} <span aria-hidden="true">↗</span></a>
      </div>
    </div>
  </section>
</div>

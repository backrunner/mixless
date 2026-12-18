<script lang="ts">
  import { MobileNav, SearchDialog } from 'svedocs/theme';
  import { resolveLocalizedHref } from 'svedocs/theme/headless';
  import type { SvedocsNavbarProps, SvedocsRecordLoader } from 'svedocs/theme/types';
  import GuideViewer from './GuideViewer.svelte';
  import Wordmark from '../brand/Wordmark.svelte';

  let {
    context,
    mobileTree = [],
    mobileCurrentPath = '',
    mobileMenuId = 'mixless-menu',
    mobileMenuOpen = false,
    onToggleMobileMenu,
    onCloseMobileMenu
  }: SvedocsNavbarProps = $props();
  let header: HTMLElement;
  let toggle: HTMLButtonElement;

  function dismiss(event: PointerEvent) {
    if (mobileMenuOpen && !event.composedPath().includes(header)) onCloseMobileMenu?.();
  }

  function escape(event: KeyboardEvent) {
    if (mobileMenuOpen && event.key === 'Escape') {
      onCloseMobileMenu?.();
      toggle.focus();
    }
  }

  // Show the first guide chapters in reading order before the full index is needed.
  const loadSearch: SvedocsRecordLoader = (locale) => context.loadSearch?.(locale) ?? Promise.resolve(context.search);
  loadSearch.preview = async (locale) => context.pages
    .filter(page => page.kind === 'doc' && !page.hidden && page.locale === (locale ?? context.localeCode))
    .sort((a, b) => (a.order ?? Infinity) - (b.order ?? Infinity))
    .map(page => ({
      id: page.id, pageId: page.id, url: page.routePath, title: page.title,
      content: '', metadata: { kind: page.kind, locale: page.locale ?? context.localeCode }
    }));

  let otherLanguage = $derived(context.localeCode === 'zh' ? 'en' : 'zh');
  let alternate = $derived(
    context.pages.find((p) => p.scopePath === context.page?.scopePath && p.locale === otherLanguage)
  );
</script>

<svelte:window onpointerdown={dismiss} onkeydown={escape} />

<header bind:this={header} class="mx-header" class:mx-menu-open={mobileMenuOpen}>
  <div class="mx-header-inner">
    <a class="mx-brand" href={resolveLocalizedHref('/', context)} aria-label="mixless">
      <img src="/brand/icon.png" width="34" height="34" alt="" />
      <Wordmark />
    </a>
    <nav class="mx-nav" aria-label={context.t('nav.primary')}>
      {#each context.config.theme.nav as item}
        <a
          href={resolveLocalizedHref(item.href, context)}
          aria-current={item.href === '/docs' && context.isDocsPage ? 'page' : undefined}
        >
          {item.labelKey ? context.t(item.labelKey) : item.label}
        </a>
      {/each}
    </nav>
    <div class="mx-header-tools">
      <SearchDialog
        records={context.search}
        loadRecords={loadSearch}
        smoothResize={false}
        scope={context.searchScope}
        provider="local"
        buildMode={context.config.build.mode}
        {context}
      >
        <svelte:fragment slot="result" let:result let:index let:active let:activate let:select>
          <a
            id={`svedocs-search-option-${index}`}
            class:sd-active={active}
            href={result.url}
            role="option"
            aria-selected={active}
            onmouseenter={activate}
            onclick={(event) => {
              if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
              event.preventDefault();
              select();
            }}
          >
            <svg viewBox="0 0 20 20" aria-hidden="true">
              {#if result.section}
                <path d="M8 3 6 17m8-14-2 14M3 8h14M2 13h14" />
              {:else}
                <path d="M4 3a1 1 0 0 1 1-1h6l5 5v10a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1zM11 2v5h5M7 10h6m-6 3h4" />
              {/if}
            </svg>
            <span>{result.section ?? result.title}</span>
            {#if result.section}<small>{result.title}</small>{/if}
          </a>
        </svelte:fragment>
      </SearchDialog>
      {#if alternate}
        <a
          class="mx-language"
          href={alternate.routePath}
          aria-label={context.t('site.language')}
          lang={otherLanguage === 'zh' ? 'zh-CN' : 'en'}
        >
          {otherLanguage === 'zh' ? '中' : 'EN'}
        </a>
      {/if}
      <a class="mx-header-download" href="/download" data-sveltekit-reload>
        {context.t('site.download')} <span aria-hidden="true">↓</span>
      </a>
      <button
        bind:this={toggle}
        class="mx-menu-button"
        type="button"
        onclick={onToggleMobileMenu}
        aria-expanded={mobileMenuOpen}
        aria-controls={mobileMenuId}
        aria-label={context.t(mobileMenuOpen ? 'nav.mobile.close' : 'nav.mobile.open')}
      >
        {#if mobileMenuOpen}<span aria-hidden="true">×</span>{:else}<svg aria-hidden="true" viewBox="0 0 24 24">
            <path d="M4 8h16M4 16h16" />
          </svg>{/if}
      </button>
    </div>
  </div>
  <div class="mx-mobile-menu" id={mobileMenuId} hidden={!mobileMenuOpen}>
    <nav aria-label={context.t('nav.primary')}>
      {#each context.config.theme.nav as item}
        <a href={resolveLocalizedHref(item.href, context)} onclick={onCloseMobileMenu}>
          {item.labelKey ? context.t(item.labelKey) : item.label}
        </a>
      {/each}
      <a href="/download" data-sveltekit-reload>{context.t('site.download')}</a>
      <a href={resolveLocalizedHref('/#downloads', context)} onclick={onCloseMobileMenu}>
        {context.t('download.other')}
      </a>
    </nav>
    <MobileNav items={mobileTree} currentPath={mobileCurrentPath} {context} />
  </div>
</header>

{#if context.isDocsPage}<GuideViewer {context} />{/if}

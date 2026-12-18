<script lang="ts">
  import type { SvedocsThemeContext } from 'svedocs/theme/types';
  import { tick } from 'svelte';

  let { context }: { context: SvedocsThemeContext } = $props();
  let dialog: HTMLDialogElement;
  let image = $state<{ src: string; alt: string }>();
  let expanded = $state(false);
  let viewport = $state<HTMLDivElement>();

  async function toggleSize(event: MouseEvent) {
    const frame = (event.currentTarget as HTMLElement).getBoundingClientRect();
    const x = event.detail ? (event.clientX - frame.left) / frame.width : 0.5;
    const y = event.detail ? (event.clientY - frame.top) / frame.height : 0.5;
    expanded = !expanded;
    if (expanded) {
      await tick();
      if (!viewport) return;
      viewport.scrollLeft = x * viewport.scrollWidth - viewport.clientWidth / 2;
      viewport.scrollTop = y * viewport.scrollHeight - viewport.clientHeight / 2;
    }
  }

  // Markdown links still open the full-size capture without JavaScript.
  async function open(event: MouseEvent) {
    if (event.target === dialog) {
      dialog.close();
      return;
    }
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target instanceof Element && event.target.closest<HTMLAnchorElement>('.sd-prose figure a');
    if (!link || !link.pathname.startsWith('/images/')) return;
    const preview = link.querySelector('img');
    if (!preview) return;
    event.preventDefault();
    link.focus({ preventScroll: true });
    image = { src: link.href, alt: preview.alt };
    expanded = false;
    await tick();
    dialog.showModal();
  }
</script>

<svelte:window onclick={open} />

<dialog bind:this={dialog} class="mx-guide-viewer" aria-label={image?.alt} onclose={() => image = undefined}>
  {#if image}
    <div class="bar">
      <button type="button" aria-label={context.t('guide.closeImage')} onclick={() => dialog.close()}>
        <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6 6 18"/></svg>
      </button>
    </div>
    <div class="viewport" bind:this={viewport}>
      <button type="button" class="zoom" class:expanded aria-label={context.t(expanded ? 'guide.fitImage' : 'guide.zoomImage')} onclick={toggleSize}>
        <img src={image.src} alt={image.alt} />
      </button>
    </div>
  {/if}
</dialog>

<style>
  :global(html:has(.mx-guide-viewer[open])) { overflow: hidden; }
  dialog { position: fixed; margin: auto; padding: 0; border: 0; background: transparent; color: #f0ede6; max-width: 96vw; max-height: 96dvh; }
  dialog::backdrop { background: #070708e8; }
  .bar { display: flex; justify-content: end; }
  .bar button { display: grid; place-items: center; width: 44px; height: 44px; border-radius: 50%; }
  .bar button:hover { color: #ffca81; }
  button:focus-visible { outline-offset: -3px; }
  svg { width: 24px; stroke: currentColor; stroke-width: 1.6; }
  .viewport { overflow: auto; max-height: calc(96dvh - 48px); overscroll-behavior: contain; }
  .zoom { display: block; cursor: zoom-in; }
  img { display: block; max-width: 96vw; max-height: calc(96dvh - 48px); width: auto; height: auto; border-radius: 8px; }
  .expanded { cursor: zoom-out; }
  .expanded img { max-width: none; max-height: none; }
</style>

<script lang="ts">
  import type { SvedocsThemeContext } from 'svedocs/theme/types';
  import { audioPath, clock, duration } from './session';
  import screenshot from './screenshot.json';

  let { context, listen }: { context: SvedocsThemeContext; listen: (index: number) => void } = $props();
  const movie = '/media/automix-020.mp4';
  const chapters = [
    { start: 0, title: "Summer Endpoint → Don't trust me" },
    { start: 57, title: "Don't trust me → Neon" }
  ];
  let active = $state(0);
  let player: HTMLDialogElement;
  let video: HTMLVideoElement;
  let failed = $state(false);
  let ready = $state(false);

  function play(event: MouseEvent) {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    ready = false;
    active = 0;
    failed = false;
    player.showModal();
    // Keep play() in the same gesture for Safari. No media request on page load.
    video.src = movie;
    resume();
  }

  function resume() {
    video.play().catch(error => {
      // Native controls remain usable when the browser requires a second tap.
      if (error.name === 'NotSupportedError' && player.open) failed = true;
    });
  }

  function jump(start: number) {
    video.currentTime = start;
    resume();
  }

  function stop() {
    if (player.open) return;
    video.pause();
    video.removeAttribute('src');
    video.load();
  }
</script>

<figure class="mx-product" id="demo">
  <a class="preview" href={audioPath + 'performance.mp4'} data-sveltekit-reload onclick={(event) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || !window.AudioContext) return;
    event.preventDefault();
    listen(0);
  }} aria-haspopup="dialog" aria-label={context.t('demo.play')}>
    <img src="/images/workspace.webp"
      srcset={`/images/workspace-small.webp 840w, /images/workspace.webp 1680w, /images/workspace-full.webp ${screenshot.width}w`}
      sizes="(max-width: 900px) 94vw, (max-width: 1480px) 56vw, 810px"
      width={screenshot.displayWidth} height={screenshot.displayHeight} alt={context.t('workspace.alt')} fetchpriority="high" />
    <span class="play">
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 4.7a1.5 1.5 0 0 1 2.3-1.26l12 7.3a1.47 1.47 0 0 1 0 2.52l-12 7.3A1.5 1.5 0 0 1 6 19.3z"/></svg>
      {context.t('demo.play')}
      <span class="duration">{clock(duration)}</span>
    </span>
  </a>
  <figcaption>
    <span>Night Shift <strong>Best order</strong></span>
    <a class="recording" href={movie} data-sveltekit-reload onclick={play} aria-haspopup="dialog">
      <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2" y="5" width="20" height="14" rx="3" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M10 8.5 15.5 12 10 15.5Z" fill="currentColor"/></svg>
      {context.t('demo.watch')} <span class="duration">1:32</span>
    </a>
    <a href="/images/workspace-full.webp" target="_blank" rel="noreferrer">{context.t('workspace.expand')} ↗</a>
  </figcaption>
</figure>

<dialog bind:this={player} onclose={stop} aria-label={context.t('demo.title')} closedby="any">
  <div class="bar">
    <span>{context.t('demo.title')}</span>
    <button type="button" aria-label={context.t('demo.close')} onclick={() => player.close()}>
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="m5 5 14 14M19 5 5 19"/></svg>
    </button>
  </div>
  <video bind:this={video} hidden={failed} controls playsinline preload="none"
    onloadedmetadata={() => ready = true}
    ontimeupdate={() => active = video.currentTime >= chapters[1].start ? 1 : 0}
    aria-label={context.t('demo.title')} onerror={() => { if (player.open) failed = true; }}>
    <track kind="captions" src={`/media/automix-020.${context.localeCode}.vtt`} srclang={context.languageTag} label={context.localeCode === 'zh' ? '中文' : 'English'} />
  </video>
  {#if failed}
    <div class="failure" role="alert">
      <p>{context.t('demo.error')}</p>
      <a href={movie} data-sveltekit-reload target="_blank" rel="noreferrer">{context.t('demo.open')} ↗</a>
    </div>
  {:else}
    <div class="chapters" role="group" aria-label={context.t('demo.chapters')}>
      {#each chapters as chapter, i}
        <button type="button" disabled={!ready} aria-pressed={active === i} onclick={() => jump(chapter.start)}>
          <span class="duration">{clock(chapter.start)}</span>
          {chapter.title}
        </button>
      {/each}
    </div>
  {/if}
</dialog>

<style>
  figure { min-width: 0; margin: 0; }
  .preview { position: relative; isolation: isolate; display: grid; place-items: center; color: #fff;
    background: #151517; border-radius: 13px; box-shadow: 0 38px 82px -20px #000b, 0 0 0 1px #ffffff30, 0 0 70px #ff941414; }
  .preview img { display: block; width: 100%; height: auto; border-radius: inherit; }
  .play { position: absolute; display: flex; align-items: center; gap: 12px; padding: 9px 19px 9px 9px;
    border: 1px solid #ffffff45; background: #111114ed; border-radius: 40px; font-size: 15px; font-weight: 550;
    backdrop-filter: blur(14px); box-shadow: 0 6px 24px #0008, 0 0 0 6px #0002; transition: transform .2s, border-color .2s; }
  .play svg { width: 42px; height: 42px; padding: 11px; border-radius: 50%; fill: #271904; background: var(--sd-accent); }
  .duration { font: 12px var(--font-mono); color: #ccc6c0; }
  .preview:is(:hover,:focus-visible) .play { border-color: var(--sd-accent); transform: scale(1.04); }
  figcaption, .bar { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
  figcaption { margin-top: 16px; position: relative; color: #bdb7ae; font-size: 12px; }
  figcaption strong { margin-left: 9px; padding-left: 12px; border-left: 1px solid #ffffff38; font-weight: 500; }
  figcaption a { display: inline-flex; align-items: center; min-height: 32px; text-decoration: none; }
  .recording { margin-left: auto; gap: 6px; padding-inline: 5px; }
  .recording svg { width: 17px; }
  .recording .duration { color: inherit; font-size: inherit; }
  @media (max-width: 1140px) and (min-width: 901px), (max-width: 485px) {
    figcaption strong { display: none; }
  }
  @media (max-width: 370px) {
    figcaption > span { display: none; }
    .recording { margin-left: 0; }
  }
  figcaption a:hover, .failure a { color: #ffbf65; }
  dialog { background: #141416; padding: 0; margin: auto; width: min(1440px,96vw,calc((100dvh - 142px) * 1.6));
    color: #f0ede6; border: 1px solid #ffffff24; border-radius: 12px; }
  dialog::backdrop { background: #040406ed; }
  :global(html:has(dialog[open])) { overflow: hidden; }
  .bar { height: 50px; padding: 0 6px 0 16px; font-size: 14px; }
  .bar button { display: grid; place-items: center; width: 38px; height: 38px; border-radius: 7px; }
  .bar button:focus-visible { outline-offset: -2px; }
  .bar button:hover { background: #ffffff12; }
  .bar svg { width: 20px; }
  video:not([hidden]) { display: block; }
  .chapters { display: flex; gap: 6px; padding: 8px; }
  .chapters button { display: flex; align-items: center; gap: 12px; min-height: 40px; padding: 8px 14px;
    font-size: 14px; text-align: left; color: #d1cec7; border-radius: 6px; }
  .chapters button:hover { background: #ffffff0a; }
  .chapters button[aria-pressed=true] { color: #ffc16a; background: #ffb22414; }
  .chapters button[aria-pressed=true] .duration { color: inherit; }
  video { width: 100%; aspect-ratio: 16 / 10; background: black; }
  .failure { padding: 36px 16px 60px; text-align: center; }
  .failure p { margin: 0 0 16px; }
  @media (max-width: 675px), (max-height: 570px) {
    .chapters { display: grid; gap: 2px; padding: 5px; }
    .chapters button { font-size: 13px; padding: 6px 10px; }
    dialog { width: min(96vw, max(310px, calc((100dvh - 170px) * 1.6))); }
  }
  @media (max-height: 450px) and (orientation: landscape) {
    dialog { width: min(96vw, calc((100dvh - 70px) * 1.6)); }
    .chapters { display: none; }
    .bar { height: 40px; }
  }
  @media (max-width: 600px) {
    .preview { border-radius: 8px; }
    .play { padding: 6px 14px 6px 6px; font-size: 13px; gap: 9px; }
    .play svg { width: 34px; height: 34px; padding: 9px; }
    figcaption { font-size: 11px; margin-top: 12px; }
    .bar { font-size: 12px; }
  }
</style>

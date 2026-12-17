<script lang="ts">
  import type { SvedocsThemeContext } from 'svedocs/theme/types';
  import { audioPath, clock, cues, tracks } from './session';

  let { context, listen }: { context: SvedocsThemeContext; listen: (index: number) => void } = $props();
</script>

<div class="setlist">
  <div class="heading"><h3>Night Shift</h3><span>AutoMix</span><strong>Best order</strong></div>
  {#each cues as cue, i}
    <a href={audioPath + 'performance.mp4#t=' + cue.start} aria-haspopup="dialog" data-sveltekit-reload
       onclick={(event) => {
         if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || !window.AudioContext) return;
         event.preventDefault();
         listen(i);
       }}>
      <span class="art">
        {#each cue.decks as deck}
          {@const track = tracks[deck]}
          <img src={audioPath + track.art} alt="" width="52" height="52" loading="lazy" />
        {/each}
      </span>
      <span class="pair">
        {#each cue.decks as deck, j}
          {#if j > 0}<span aria-hidden="true">→</span>{/if}
          <span>{tracks[deck].name}</span>
        {/each}
        <small>{context.t('session.' + cue.label)}</small>
      </span>
      <time datetime={'PT' + cue.start + 'S'}>{clock(cue.start)}</time>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 4.7a1.5 1.5 0 0 1 2.3-1.26l12 7.3a1.47 1.47 0 0 1 0 2.52l-12 7.3A1.5 1.5 0 0 1 6 19.3z"/></svg>
    </a>
  {/each}
</div>

<style>
  .setlist { min-width: 0; }
  .heading, a { display: flex; align-items: center; gap: 16px; }
  .heading { padding: 0 8px 19px; font-size: 13px; color: #bdb7ae; }
  h3 { font-size: 23px; letter-spacing: -.04em; margin: 0 auto 0 0; color: var(--sd-ink); }
  strong { color: #ffbe68; font-weight: 500; }
  a { position: relative; min-height: 100px; padding: 14px 8px; text-decoration: none; border-top: 1px solid #ffffff1c; }
  .art { display: flex; align-items: center; justify-content: center; isolation: isolate; width: 84px; min-height: 62px; flex: none; }
  img:first-child:not(:only-child) { margin-top: -10px; }
  img { border-radius: 6px; box-shadow: 0 0 0 2px #121214, 0 4px 9px #0004; transition: transform .22s; }
  img + img { margin: 10px 0 0 -24px; }
  .pair { font-size: 17px; font-weight: 550; letter-spacing: -.02em; text-wrap: balance; }
  .pair [aria-hidden] { padding: 0 4px; color: #a3988d; }
  .pair span { white-space: nowrap; }
  small { display: block; font-size: 13px; font-weight: 400; letter-spacing: 0; color: #bdb7ae; margin-top: 5px; }
  time { flex: none; margin-left: auto; color: #bdb7ae; font: 13px var(--font-mono); }
  svg { border-radius: 50%; width: 40px; padding: 12px; background: #ffffff0e; fill: #ffbe68; flex-shrink: 0; }
  a:is(:hover,:focus-visible) svg { background: #ffb224; fill: #141416; }
  a:is(:hover,:focus-visible) img:first-child { transform: translate(-3px,-2px) rotate(-6deg); }
  a:is(:hover,:focus-visible) img + img { transform: translate(3px,2px) rotate(6deg); }
  @media (max-width: 1100px) {
    .pair { font-size: 15px; }
    .heading, a { gap: 10px; padding-inline: 3px; }
    img { width: 42px; height: 42px; }
    .art { width: 66px; min-height: 52px; }
    img + img { margin-left: -18px; }
    svg { width: 34px; padding: 10px; }
    a { min-height: 86px; }
  }
  @media (max-width: 480px) {
    .pair { font-size: 14px; }
    .pair [aria-hidden] { padding: 0; }
    time { font-size: 11px; }
    h3 { font-size: 20px; }
  }
  @media (max-width: 460px) {
    .pair { font-size: 13px; }
  }
  @media (max-width: 360px) {
    img { width: 34px; height: 34px; }
    .art { width: 50px; min-height: 44px; }
    .heading, a { gap: 6px; }
  }
  @media (prefers-reduced-motion: reduce) {
    a:is(:hover,:focus-visible) .art img { transition: none; transform: none; }
  }
</style>

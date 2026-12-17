<script lang="ts">
  import { onMount } from 'svelte';
  import type { SvedocsThemeContext } from 'svedocs/theme/types';
  import Wordmark from '../brand/Wordmark.svelte';
  import { SessionAudio, audioPath, clock, cues, duration, entrance, fader, levels, parts, tracks, type Part } from './session';

  let { context }: { context: SvedocsThemeContext } = $props();
  let dialog: HTMLDialogElement;
  let audio: SessionAudio | undefined;
  let frame = 0;
  let request = 0;
  let position = $state(0);
  let playing = $state(false);
  let part = $state<Part>('mix');
  let pending = $state<Part | null>(null);
  let failed = $state<Part | null>(null);
  let visible = $state(false);
  let index = $derived(cues.findLastIndex(cue => cue.start <= position));
  let progress = $derived(position / duration);
  let crossfade = $derived(fader[Math.round(progress * (fader.length - 1))]);

  // Each column represents the source position recorded on that deck at this point in the render.
  function waveform(samples: number[]) {
    return samples.map((v, i) => 'M' + i + ',' + (100 - v) + 'v' + (v * 2)).join('');
  }

  function update() {
    if (!audio || !playing) return;
    position = audio.time;
    frame = requestAnimationFrame(update);
  }

  function start(offset: number) {
    cancelAnimationFrame(frame);
    audio!.start(part, offset, () => {
      playing = false;
      position = duration;
      cancelAnimationFrame(frame);
    });
    playing = true;
    update();
  }

  async function select(next: Part, autoplay = false, jump: number | null = null) {
    const id = ++request;
    pending = next;
    failed = null;
    try {
      const player = audio ??= new SessionAudio();
      await player.load(next);
      if (id !== request || !dialog.open) return;
      part = next;
      if (playing || autoplay) {
        const time = jump ?? (playing ? player.time : position);
        start(time >= duration ? 0 : time);
      }
    } catch {
      if (id === request) failed = next;
    } finally {
      if (id === request) pending = null;
    }
  }

  function choose(stem: Part) {
    const next = part === stem ? 'mix' : stem;
    const jump = playing ? entrance(next, position) : null;
    void select(next, !playing && pending === 'mix', jump);
  }

  function toggle() {
    if (playing) {
      position = audio!.time;
      playing = false;
      audio!.stop();
      cancelAnimationFrame(frame);
    } else {
      void select(part, true);
    }
  }

  function seek(time: number, play = playing) {
    position = time;
    if (time === duration) {
      playing = false;
      audio?.stop();
      cancelAnimationFrame(frame);
    } else if (play) {
      if (playing) start(time);
      else void select(part, true);
    }
  }

  export function open(i: number) {
    // A native close event can be queued until after the next click.
    if (visible) dispose();
    visible = true;
    dialog.showModal();
    position = cues[i].start;
    part = 'mix';
    void select('mix', true);
  }

  function dispose() {
    request++;
    cancelAnimationFrame(frame);
    audio?.close();
    audio = undefined;
    visible = playing = false;
    failed = pending = null;
  }
  function closed() {
    if (!dialog.open) dispose();
  }
  onMount(() => dispose);
</script>

<dialog class="mx-session" bind:this={dialog} closedby="any" onclose={closed} aria-label={context.t('session.title')}>
  {#if visible}
    <header>
      <Wordmark />
      <h2>Night Shift</h2>
      <button class="close" type="button" aria-label={context.t('session.close')} onclick={() => dialog.close()}>
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="m5 5 14 14M19 5 5 19"/></svg>
      </button>
    </header>

    <div class="stage" style:--fader={crossfade + '%'}>
      {#each tracks as track, side}
        <div class="deck" class:right={side === 1}>
          <div class="record" aria-hidden="true">
            <img src={audioPath + track.art} alt="" width="180" height="180" />
            <span class="needle" hidden={!track.wave[Math.floor(progress * track.wave.length)]} style:transform={'rotate(' + position * 58 + 'deg)'}></span>
          </div>
          <h3><b>{side ? 'B' : 'A'}</b> {track.name}</h3>
          <div class="wave" aria-hidden="true">
            <svg viewBox="0 0 400 200" preserveAspectRatio="none">
              <path d={waveform(track.wave)} stroke="currentColor" stroke-width=".8" />
            </svg>
            <span style:width={progress * 100 + '%'}></span>
          </div>
        </div>
      {/each}
      <div class="mixer">
        <strong>AutoMix</strong>
        <span>Best order</span>
        <div class="rail" aria-hidden="true"><i></i></div>
      </div>
    </div>

    <div class="controls">
      <div class="transport">
        <button class="toggle" type="button" onclick={toggle} aria-label={context.t(playing ? 'session.pause' : 'session.play')}>
          <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
            <path d={playing ? 'M5 4h5v16H5zm9 0h5v16h-5z' : 'M6 4.7a1.5 1.5 0 0 1 2.3-1.26l12 7.3a1.47 1.47 0 0 1 0 2.52l-12 7.3A1.5 1.5 0 0 1 6 19.3z'} />
          </svg>
        </button>
        <span>{clock(position)}</span>
        <input type="range" aria-label={context.t('session.seek')} aria-valuetext={clock(position)} min="0" max={duration}
          step="0.1" value={position} oninput={(event) => seek(event.currentTarget.valueAsNumber)} />
        <span>{clock(duration)}</span>
      </div>
      <div class="parts" role="group" aria-label={context.t('session.parts')}>
        {#each parts as stem}
          {@const jump = playing && part !== stem ? entrance(stem, position) : null}
          {@const level = Number(levels[stem][Math.floor(position * 10)] ?? 0)}
          <button type="button" aria-pressed={part === stem} aria-busy={pending === stem}
            onclick={() => choose(stem)}>
            {context.t('session.' + stem)}
            {#if jump !== null}
              <small>→ {clock(jump)}</small>
            {:else}
              <span class="level" aria-hidden="true" style:--level={(playing ? level / 9 : 0) * 100 + '%'}></span>
            {/if}
          </button>
        {/each}
      </div>
      <div class="chapters" role="group" aria-label={context.t('session.cues')}>
        {#each cues as chapter, i}
          <button type="button" aria-pressed={i === index} onclick={() => seek(chapter.start, true)}>
            <span>{clock(chapter.start)}</span>
            {chapter.decks.length === 2 ? context.t('session.' + chapter.label) : tracks[chapter.decks[0]].name}
          </button>
        {/each}
      </div>
      <div class="status" role="status">
        {#if failed}
          {context.t('session.error')}
          <button type="button" onclick={() => failed && select(failed, failed === 'mix')}>{context.t('session.retry')}</button>
          <a href={audioPath + 'mix.mp3'} data-sveltekit-reload>{context.t('session.open')} ↗</a>
        {:else if pending}
          {context.t('session.loading')}
        {:else if entrance(part, position) !== null}
          <button type="button" onclick={() => seek(entrance(part, position) ?? position, true)}>
            {context.t('session.' + part)} → {clock(entrance(part, position) ?? position)}
          </button>
        {:else}
          {context.t('session.note')}
          <a href={audioPath + 'performance.mp4'} data-sveltekit-reload target="_blank" rel="noreferrer"
            onclick={() => { if (playing) toggle(); }}>{context.t('session.video')} ↗</a>
        {/if}
      </div>
    </div>
  {/if}
</dialog>

<style>
  dialog { padding: 0; margin: auto; width: min(900px, 95vw); max-width: 100%; max-height: 95dvh; overscroll-behavior: contain; border: 1px solid #ffffff29; border-radius: 18px; background: #141416; color: #f0ede6; box-shadow: 0 28px 100px #000a; }
  dialog::backdrop { background: #050506dc; backdrop-filter: blur(12px); }
  header, .transport, .parts, .chapters { display: flex; align-items: center; }
  header { display: grid; grid-template-columns: 1fr auto 1fr; padding: 0 12px 0 26px; min-height: 60px; border-bottom: 1px solid #ffffff10; background: #111113; }
  header :global(.mx-wordmark) { font-size: 22px; }
  h2, h3 { margin: 0; letter-spacing: -.035em; font-weight: 600; }
  dialog header h2 { font-size: 23px; }
  button { color: inherit; border: 0; background: none; padding: 0; }
  .close, .toggle { display: grid; place-items: center; border-radius: 50%; width: 42px; height: 42px; }
  button svg { width: 22px; }
  .close { justify-self: end; }
  .close:hover, .parts button:hover, .chapters button:hover { background: #ffffff10; color: white; }
  .stage { display: grid; grid-template-columns: 1fr 1fr; position: relative; padding: 26px 32px 10px; gap: 32px; background: radial-gradient(ellipse 45% 95% at 24% 24%,#f392271c,transparent), radial-gradient(ellipse 45% 95% at 76% 24%,#ff3f271c,transparent); }
  .deck { --deck: #ffb224; min-width: 0; text-align: center; }
  .deck.right { --deck: #ff674b; }
  .record { width: clamp(142px, min(25vw, 27vh), 225px); aspect-ratio: 1; border-radius: 50%; display: grid; place-items: center; position: relative; margin: auto; background: repeating-radial-gradient(#fff1 0 0.5px,transparent .8px 3px), conic-gradient(from 12deg,#101011,#363439 12%,#0b0b0e 26%,#191819 45%,#101011 50%,#373636 62%,#0b0b0e 78%,#101011); box-shadow: 0 10px 26px #0008,inset 0 0 0 1px #ffffff26,inset 0 0 0 6px #0c0c0e; }
  .record img { width: 70%; height: 70%; object-fit: cover; border-radius: 50%; box-shadow: 0 0 0 4px #111; }
  .needle { position: absolute; inset: 3%; border-radius: 50%; }
  .needle::before { content: ''; position: absolute; background: var(--deck); width: 3px; height: 11%; border-radius: 4px; }
  h3 { display: flex; justify-content: center; align-items: center; gap: 9px; font-size: 23px; margin: 18px auto 12px; }
  b { display: grid; place-items: center; background: var(--deck); color: #161416; width: 23px; height: 23px; border-radius: 5px; font-size: 14px; }
  .wave { height: 62px; position: relative; background: linear-gradient(transparent 49%,#ffffff1f 49% 51%,transparent 51%); overflow: hidden; color: var(--deck); }
  .wave svg { width: 100%; height: 100%; }
  .wave span { position: absolute; inset: 0 auto 0 0; background: #1414169c; border-right: 2px solid #f0ede6; }
  .mixer { position: absolute; display: grid; justify-items: center; left: 50%; top: 30%; width: 18%; transform: translate(-50%,-50%); }
  .mixer strong { font-size: 17px; font-weight: 550; }
  .mixer span { color: #c4bcb6; font-size: 13px; }
  .rail { margin-top: 25px; width: 88%; background: #060608; height: 6px; border-radius: 5px; box-shadow: 0 1px 0 #fff3; position: relative; }
  .rail::before { content: ''; position: absolute; inset: -11px -1px 11px; background: repeating-linear-gradient(90deg,#fff4 0 2px,transparent 2px calc((100% - 2px) / 8)); }
  i { position: absolute; left: var(--fader); transform: translate(-50%,-50%); top: 50%; background: linear-gradient(90deg,#37373a 44%,#fff 44% 56%,#37373a 56%); width: 20px; height: 34px; border: 1px solid #ffffff48; border-radius: 4px; box-shadow: 0 2px 6px #0008; }
  .controls { padding: 0 32px 16px; }
  .transport { gap: 14px; font: 13px var(--font-mono); color: #d1cac2; }
  input { min-width: 0; flex: 1; accent-color: #ffb224; cursor: pointer; height: 40px; }
  .toggle { background: #ffb224; color: #211404; height: 46px; width: 46px; }
  .toggle:hover { background: #ffcb6a; }
  .parts { margin: 20px 0; padding: 4px; border-radius: 10px; gap: 4px; background: #0a0a0c; }
  .parts button, .chapters button { flex: 1; border-radius: 7px; min-height: 42px; color: #c6c1bd; font-size: 14px; font-weight: 500; }
  .parts button { display: grid; min-width: 0; justify-items: center; align-content: center; gap: 4px; min-height: 52px; }
  .level, small { display: flex; align-items: center; height: 11px; color: #ffca75; font: 11px var(--font-mono); }
  .level { width: 72%; max-width: 74px; }
  .level::before { content: ''; display: block; width: 100%; height: 3px; background: linear-gradient(90deg,#ffb224 var(--level),#ffffff20 var(--level)); mask: repeating-linear-gradient(90deg,black 0 8%,transparent 8% 11%); }
  .parts button[aria-pressed=true] { color: #ffcb77; background: #33291f; }
  .chapters { align-items: stretch; gap: 10px; }
  .chapters button { display: grid; justify-items: start; align-content: start; gap: 6px; padding: 12px; text-align: left; border: 1px solid #ffffff17; }
  .chapters span { color: #a6a09a; font: 12px var(--font-mono); }
  .chapters button[aria-pressed=true] { color: #fff5e5; border-color: #ffb22480; }
  .chapters button[aria-pressed=true] span { color: #ffbe68; }
  .status { min-height: 18px; text-align: center; margin: 14px 0 0; color: #a6a09a; font-size: 12px; }
  .status button, .status a { white-space: nowrap; color: #ffbe68; margin-left: 10px; text-decoration: underline; }
  @media (max-width: 700px) {
    header { min-height: 50px; padding: 0 5px 0 14px; }
    header :global(.mx-wordmark), dialog header h2 { font-size: 17px; }
    .stage { padding: 18px 14px 4px; gap: 16px; }
    .record { width: 33vw; max-width: 165px; }
    h3 { font-size: clamp(14px, 3.9vw, 20px); margin: 12px 0 6px; gap: 6px; }
    b { width: 18px; height: 18px; font-size: 12px; border-radius: 4px; }
    .mixer { width: 16%; top: 34%; }
    .mixer strong, .mixer span { display: none; }
    .rail { width: 85%; height: 4px; }
    i { width: 12px; height: 23px; border-radius: 2px; }
    .controls { padding: 0 14px 14px; }
    .transport { gap: 8px; font-size: 11px; }
    .toggle { width: 38px; height: 38px; }
    .wave { height: 44px; }
    .parts { gap: 1px; margin: 10px 0; }
    .parts button { flex: 1 1 auto; font-size: 12px; min-height: 40px; padding-inline: 3px; }
    .chapters { display: grid; gap: 5px; }
    .chapters button { display: flex; align-items: center; gap: 12px; padding: 6px 12px; font-size: 13px; }
    .status a { display: inline-block; }
    .parts button { min-height: 48px; }
    small { font-size: 10px; }
    .status { font-size: 11px; margin-top: 10px; }
  }
  @media (max-height: 680px) and (min-width: 701px) {
    .record { width: 19vh; }
    .stage { padding: 12px 32px 0; }
    .parts { margin: 8px 0; }
    h3 { font-size: 17px; margin: 7px 0; }
    .wave { height: 40px; }
    header { min-height: 44px; }
  }
  @media (max-height: 500px) and (orientation: landscape) {
    .record, .status:not(:has(button)) { display: none; }
    .rail { margin-top: 15px; }
    i { height: 22px; }
    .mixer { top: 3px; transform: translateX(-50%); width: 16%; }
    .mixer strong, .mixer span { display: none; }
    .chapters { display: flex; }
    .chapters button { font-size: 12px; padding: 6px; min-height: 32px; display: block; text-align: center; }
    .chapters span { display: none; }
    .parts button { min-height: 40px; }
    .stage { padding-top: 3px; }
    .wave { height: 30px; }
    h3 { margin: 6px auto; }
  }
  @media (prefers-reduced-motion: reduce) {
    .needle { display: none; }
    .level::before { background: #ffffff24; }
  }
  :global(.mx-landing[data-motion=paused]) .level::before { background: #ffffff24; }
  :global(.mx-landing[data-motion=paused]) .needle { display: none; }
</style>

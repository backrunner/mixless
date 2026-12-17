import set from './night-shift.json';

export const { tracks, duration, levels, fader } = set;
// Physical deck A carries the incoming track. All three links seek within the same take.
export const cues = [
  { start: 0, decks: [1], label: 'opening' },
  { start: 8, decks: [1, 0], label: 'overlap' },
  { start: 16, decks: [0], label: 'arrival' }
] as const;
export const audioPath = '/media/night-shift/';
export const parts = ['mix', 'vocals', 'drums', 'bass', 'instruments'] as const;
export type Part = (typeof parts)[number];

export function clock(seconds: number) {
  return Math.floor(seconds / 60) + ':' + String(Math.floor(seconds % 60)).padStart(2, '0');
}

// The first sung line follows the chopped vocal hits.
export function entrance(part: Part, time: number) {
  if (part === 'vocals' && (time < 19.5 || (time >= 22.5 && time < 27.5))) return 28;
  return null;
}

// The master and the stems share one playback clock.
export class SessionAudio {
  private context = new AudioContext();
  private controller = new AbortController();
  private buffers = new Map<Part, AudioBuffer>();
  private active?: { source: AudioBufferSourceNode; gain: GainNode; origin: number };

  async load(part: Part) {
    await this.context.resume();
    if (!this.buffers.has(part)) {
      const response = await fetch(audioPath + part + '.mp3', { signal: this.controller.signal });
      if (!response.ok) throw new Error('Audio unavailable');
      this.buffers.set(part, await this.context.decodeAudioData(await response.arrayBuffer()));
    }
  }

  get time() {
    return this.active ? Math.min(duration, this.context.currentTime - this.active.origin) : 0;
  }

  start(part: Part, offset: number, ended: () => void) {
    const ctx = this.context;
    const source = ctx.createBufferSource();
    const gain = ctx.createGain();
    const now = ctx.currentTime;
    source.buffer = this.buffers.get(part)!;
    source.connect(gain).connect(ctx.destination);
    gain.gain.setValueAtTime(0, now).linearRampToValueAtTime(1, now + 0.045);
    source.onended = ended;
    this.stop();
    this.active = { source, gain, origin: now - offset };
    source.start(now, offset, duration - offset);
  }

  stop() {
    if (!this.active) return;
    const { source, gain } = this.active;
    this.active = undefined;
    source.onended = null;
    const now = this.context.currentTime;
    gain.gain
      .cancelScheduledValues(now)
      .setValueAtTime(gain.gain.value, now)
      .linearRampToValueAtTime(0, now + 0.045);
    source.stop(now + 0.05);
  }

  close() {
    this.controller.abort();
    this.stop();
    void this.context.close();
  }
}

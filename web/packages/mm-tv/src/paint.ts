/**
 * Draws the pictures of a live connection itself.
 *
 * Left to the browser, a TV whose screen beats as often as the host sends pictures skips about one
 * in six: each that comes a moment late misses its beat. Here a small reserve evens that out, and
 * each picture is drawn on the beat it is due.
 */

/** A picture, with the time it was made in microseconds. */
export interface Picture {
  readonly timestamp: number;
  close(): void;
}

/** So many pictures are waited for before the first is drawn. */
const RESERVE = 3;
/** Or so long: a shared screen that does not change sends one picture and no more. */
const RESERVE_LIMIT_MS = 120;
/** More never have to wait. Either nobody fetches them, because the page is hidden, or their times
 *  have jumped ahead. */
const MOST = 20;
/** How much of the distance between "due" and "drawn" is taken over each time, so that pictures are
 *  due on a beat and not between two. */
const FOLLOW = 0.1;
/** So many beats in a row with nothing left over, before the delay grows. */
const PATIENCE_BEATS = 30;
/** What is left over at any time for so long was not needed: the delay shrinks by a beat. */
const SPARE_MS = 80;
const SPARE_FOR_MS = 10_000;
/** The first time it is looked at sooner, and all of it goes at once: a TV that has just opened the
 *  page is busy, and its first picture comes late. */
const FIRST_SPARE_FOR_MS = 2_000;
/** Pictures whose times are so far apart are not of one piece: the host was away. */
const BREAK_MS = 2_000;

/** How fast {@link Pacer.held} follows. */
const HELD_FOLLOWS = 0.03;

/** Decides which picture belongs on which beat. Times in milliseconds. */
export class Pacer<P extends Picture> {
  /** How long a picture has waited here lately, in the middle. */
  held = 0;
  private readonly waiting: P[] = [];
  private readonly cameAt = new WeakMap<P, number>();
  /** A picture is due at its own time plus this, and plus the shift. */
  private delay: number | null = null;
  /** Never more than half a beat. Hosts send unevenly, and then what is taken over adds up: without
   *  a limit a real TV was after forty seconds not 0.1 but 0.4 seconds behind. */
  private shift = 0;
  private firstCame = 0;
  private short = 0;
  /** The least that was left over since then. */
  private spare = Infinity;
  private spareSince = 0;
  private isFirstSpare = true;
  private last: number | null = null;

  came(picture: P, now: number): void {
    const time = picture.timestamp / 1000;
    const before = this.waiting.length > 0 ? this.waiting[this.waiting.length - 1]!.timestamp / 1000 : this.last;
    if (before !== null && Math.abs(time - before) > BREAK_MS) this.startOver();
    if (this.waiting.length === 0 && this.delay === null) this.firstCame = now;
    this.waiting.push(picture);
    this.cameAt.set(picture, now);
    if (this.waiting.length > MOST) {
      const newest = this.waiting.splice(-RESERVE);
      this.startOver();
      this.waiting.push(...newest);
      this.firstCame = now;
    }
  }

  /** The picture for the beat at `now`, or null: the last one stays. Whoever asks closes it. */
  next(now: number, beat: number): P | null {
    if (this.delay === null) {
      const first = this.waiting[0];
      if (!first) return null;
      if (this.waiting.length < RESERVE && now - this.firstCame < RESERVE_LIMIT_MS) return null;
      this.delay = now - first.timestamp / 1000;
      this.spareSince = now;
    }
    let due: P | null = null;
    const isDue = (picture: P) => picture.timestamp / 1000 + this.delay! + this.shift <= now + beat / 2;
    while (this.waiting[0] && isDue(this.waiting[0])) {
      // Of two at once the second waits for the next beat: often none is due then.
      if (due && !(this.waiting[1] && isDue(this.waiting[1]))) break;
      due?.close();
      due = this.waiting.shift()!;
    }
    if (due) {
      const held = now - this.cameAt.get(due)!;
      this.held += (this.last === null ? 1 : HELD_FOLLOWS) * (held - this.held);
      this.last = due.timestamp / 1000;
      this.shift += FOLLOW * (now - this.last - this.delay - this.shift);
      if (Math.abs(this.shift) > beat / 2) this.shift -= Math.sign(this.shift) * beat;
    }
    this.keepReserve(now, beat, due !== null);
    return due;
  }

  private keepReserve(now: number, beat: number, drew: boolean): void {
    this.short = drew && this.waiting.length === 0 ? this.short + 1 : this.waiting.length > 0 ? 0 : this.short;
    if (this.short >= PATIENCE_BEATS) {
      this.delay! += beat;
      this.short = 0;
    }
    const newest = this.waiting[this.waiting.length - 1];
    this.spare = Math.min(this.spare, newest ? newest.timestamp / 1000 + this.delay! + this.shift - now : 0);
    if (now - this.spareSince < (this.isFirstSpare ? FIRST_SPARE_FOR_MS : SPARE_FOR_MS)) return;
    if (this.spare > SPARE_MS) this.delay! -= this.isFirstSpare ? beat * Math.ceil((this.spare - SPARE_MS) / beat) : beat;
    this.spare = Infinity;
    this.spareSince = now;
    this.isFirstSpare = false;
  }

  /** Nothing of what was goes on: another connection, or a break. */
  startOver(): void {
    this.waiting.splice(0).forEach((picture) => picture.close());
    this.delay = null;
    this.last = null;
    this.short = 0;
    this.shift = 0;
    this.spare = Infinity;
    this.isFirstSpare = true;
  }
}

/** Chrome's way to the pictures of a track. Old Cast devices do not have it. */
interface Processor {
  readable: ReadableStream<VideoFrame>;
}
declare global {
  interface Window {
    MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack; maxBufferSize?: number }) => Processor;
  }
}

export const canPaint = (): boolean => typeof window.MediaStreamTrackProcessor === 'function';

/** Draws `track` into `canvas` until it is told to stop. `drew` is called after each picture, with
 *  the time that pictures wait here. */
export function paint(track: MediaStreamTrack, canvas: HTMLCanvasElement, drew: (held: number) => void): () => void {
  const pacer = new Pacer<VideoFrame>();
  const context = canvas.getContext('2d', { alpha: false, desynchronized: true })!;
  const reader = new window.MediaStreamTrackProcessor!({ track, maxBufferSize: 6 }).readable.getReader();
  let isOn = true;
  let before = 0;
  let beat = 1000 / 60;

  const read = async () => {
    for (;;) {
      const { done, value } = await reader.read();
      if (!isOn || done) {
        value?.close();
        return;
      }
      pacer.came(value, performance.now());
    }
  };
  const draw = (now: number) => {
    if (!isOn) return;
    requestAnimationFrame(draw);
    // One long gap, when the page was hidden, is no beat.
    if (before && now - before < 100) beat += 0.1 * (now - before - beat);
    before = now;
    const picture = pacer.next(now, beat);
    if (!picture) return;
    if (canvas.width !== picture.displayWidth || canvas.height !== picture.displayHeight) {
      canvas.width = picture.displayWidth;
      canvas.height = picture.displayHeight;
    }
    context.drawImage(picture, 0, 0, canvas.width, canvas.height);
    picture.close();
    drew(pacer.held);
  };
  read().catch(() => {});
  requestAnimationFrame(draw);

  return () => {
    isOn = false;
    pacer.startOver();
    reader.cancel().catch(() => {});
  };
}

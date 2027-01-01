/** Shows what comes over a connection: the page draws the pictures, the browser plays the sound. */
import type { Live } from './live';
import { canPaint, paint } from './paint';

/** How often the sound is tried again when the browser does not let it play. */
const SOUND_AGAIN_MS = 5_000;
/** The browser does not know that the page holds pictures back, so the sound has to be told to wait.
 *  A little less: it has a small reserve of its own. Measured on a VIZIO and in Chrome on a Mac. */
const SOUND_HAS_MS = 30;
/** Smaller differences are not worth the change. */
const SOUND_STEP_MS = 15;

/** And when something else has stopped it. */
const SOUND_BACK_MS = 1_000;

export class Player {
  private stopPainting: (() => void) | null = null;
  private soundTimer: ReturnType<typeof setTimeout> | undefined;
  private frame: number | null = null;

  constructor(
    private readonly video: HTMLVideoElement,
    private readonly canvas: HTMLCanvasElement,
  ) {
    // Some TVs stop what plays when something of their own wants to be heard, and leave it so.
    video.addEventListener('pause', () => {
      clearTimeout(this.soundTimer);
      if (video.srcObject) this.soundTimer = setTimeout(() => void this.sounds(), SOUND_BACK_MS);
    });
  }

  /** `drew` is called with every picture that reaches the screen. */
  play(live: Live, drew: () => void): void {
    this.stop();
    const [track] = live.stream.getVideoTracks();
    let waits = 0;
    const isPainted = track !== undefined && canPaint() && this.paints(track, (held) => {
      const wanted = Math.round(held - SOUND_HAS_MS);
      if (Math.abs(wanted - waits) >= SOUND_STEP_MS) live.holdSound((waits = Math.max(0, wanted)));
      drew();
    });
    // The video element plays the sound in any case, and shows the pictures where the page cannot.
    this.video.style.visibility = isPainted ? 'hidden' : 'visible';
    this.canvas.hidden = !isPainted;
    // Not "loadeddata": that comes with the sound alone, too.
    if (!isPainted) this.watches(drew);
    this.video.srcObject = live.stream;
    void this.sounds();
  }

  /** Nothing of it is left on the screen. */
  quiet(): void {
    this.stop();
    this.video.srcObject = null;
    this.video.style.visibility = 'hidden';
    this.canvas.hidden = true;
  }

  private watches(drew: () => void): void {
    const next = () => {
      this.frame = this.video.requestVideoFrameCallback(() => {
        next();
        drew();
      });
    };
    next();
  }

  private paints(track: MediaStreamTrack, drew: (held: number) => void): boolean {
    try {
      this.stopPainting = paint(track, this.canvas, drew);
      return true;
    } catch {
      return false;
    }
  }

  private async sounds(): Promise<void> {
    clearTimeout(this.soundTimer);
    const playing = this.video.srcObject;
    this.video.muted = false;
    try {
      await this.video.play();
    } catch (e) {
      // Another connection came in between: that one plays.
      if (playing !== this.video.srcObject || !playing) return;
      if ((e as DOMException).name !== 'NotAllowedError') return;
      this.video.muted = true;
      await this.video.play().catch(() => {});
      this.soundTimer = setTimeout(() => void this.sounds(), SOUND_AGAIN_MS);
    }
  }

  private stop(): void {
    clearTimeout(this.soundTimer);
    if (this.frame !== null) this.video.cancelVideoFrameCallback(this.frame);
    this.frame = null;
    this.stopPainting?.();
    this.stopPainting = null;
  }
}

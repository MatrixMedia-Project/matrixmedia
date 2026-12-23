import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { act, render, screen, cleanup, fireEvent, waitFor } from '@testing-library/react';
import { RecordingPlayer } from './RecordingPlayer';
import { LiveCaptions } from './LiveCaptions';
import type { RecordingInfo } from '../types';

function recording(overrides: Partial<RecordingInfo> = {}): RecordingInfo {
  return {
    id: 'rec1',
    stream_id: 's1',
    host_user_id: '@host:example.com',
    media_type: 'video',
    duration_ms: 60_000,
    status: 'ready',
    created_at: '2026-11-09T00:00:00Z',
    ...overrides,
  };
}

describe('RecordingPlayer captions', () => {
  afterEach(cleanup);

  it('renders a subtitle track per caption url', () => {
    const { container } = render(
      <RecordingPlayer
        recording={recording({
          caption_urls: { en: 'https://cdn/r.en.vtt', de: 'https://cdn/r.de.vtt' },
        })}
        recordingUrl="https://cdn/r.mp4"
      />,
    );
    const tracks = container.querySelectorAll('video > track');
    expect(tracks).toHaveLength(2);
    expect(tracks[0]?.getAttribute('kind')).toBe('subtitles');
    expect(tracks[0]?.getAttribute('srclang')).toBe('de');
    expect(tracks[0]?.getAttribute('src')).toBe('https://cdn/r.de.vtt');
  });

  it('offers a language picker defaulting to English and switching off', () => {
    render(
      <RecordingPlayer
        recording={recording({
          caption_urls: { en: 'https://cdn/r.en.vtt', de: 'https://cdn/r.de.vtt' },
        })}
        recordingUrl="https://cdn/r.mp4"
      />,
    );
    const picker = screen.getByLabelText('Subtitle language') as HTMLSelectElement;
    expect(picker.value).toBe('en');
    expect(screen.getByRole('option', { name: 'German' })).toBeDefined();
    fireEvent.change(picker, { target: { value: '' } });
    expect(picker.value).toBe('');
  });

  it('renders no picker when there are no caption urls', () => {
    render(<RecordingPlayer recording={recording()} recordingUrl="https://cdn/r.mp4" />);
    expect(screen.queryByLabelText('Subtitle language')).toBeNull();
  });
});

/** hls.js, which jsdom cannot run: what was asked of each instance. */
const hls = vi.hoisted(() => {
  type Handler = (event: string, data: { fatal?: boolean; type?: string }) => void;
  const made: { url: string; destroyed: boolean; fail: (fatal: boolean) => void }[] = [];
  /** The <track> elements that have lost their captions, as in a browser. */
  const emptied = new Set<Element>();
  class Hls {
    static isSupported = () => true;
    static Events = { ERROR: 'hlsError', MEDIA_ATTACHED: 'hlsMediaAttached' };
    media: HTMLVideoElement | null = null;
    handlers = new Map<string, Handler>();
    me = { url: '', destroyed: false, fail: (fatal: boolean) => this.emit('hlsError', { fatal, type: 'networkError' }) };
    constructor() {
      made.push(this.me);
    }
    loadSource(url: string) {
      this.me.url = url;
    }
    attachMedia(media: HTMLVideoElement) {
      this.media = media;
      this.emptyCaptions();
      setTimeout(() => this.emit('hlsMediaAttached', {}));
    }
    on(event: string, handler: Handler) {
      this.handlers.set(event, handler);
    }
    emit(event: string, data: Parameters<Handler>[1]) {
      if (!this.me.destroyed) this.handlers.get(event)?.(event, data);
    }
    /** Taking the element and letting go of it both do this, to every track. */
    emptyCaptions() {
      this.media?.querySelectorAll('track').forEach((track) => emptied.add(track));
    }
    destroy() {
      this.me.destroyed = true;
      this.emptyCaptions();
      // Letting go of the element makes it forget its place.
      if (this.media) this.media.currentTime = 0;
    }
  }
  return { made, emptied, Hls };
});
vi.mock('hls.js', () => ({ default: hls.Hls }));

describe('RecordingPlayer when it cannot play', () => {
  const LINK = 'https://cdn/r.m3u8?exp=1&sig=a';
  const renewLinks = vi.fn(async () => {});
  const play = vi.fn(async () => {});

  beforeEach(() => {
    hls.made.length = 0;
    hls.emptied.clear();
    renewLinks.mockClear();
    play.mockReset().mockResolvedValue(undefined);
    HTMLMediaElement.prototype.play = play;
    HTMLMediaElement.prototype.pause = vi.fn();
    HTMLMediaElement.prototype.load = vi.fn();
  });
  afterEach(cleanup);

  function open(url: string, captions?: Record<string, string>) {
    const { container } = render(
      <RecordingPlayer
        recording={recording({ caption_urls: captions })}
        recordingUrl={url}
        renewLinks={renewLinks}
      />,
    );
    const video = container.querySelector('video')!;
    Object.defineProperty(video, 'currentTime', { value: 0, writable: true });
    return video;
  }
  const playButton = () => screen.getByRole('button', { name: /Play|Pause/ }) as HTMLButtonElement;

  it('starts an HLS stream again with fresh links, at the same place', async () => {
    const video = open(LINK);
    await waitFor(() => expect(hls.made).toHaveLength(1));
    fireEvent.loadedMetadata(video);
    video.currentTime = 42;

    act(() => hls.made[0]!.fail(false));
    expect(renewLinks).not.toHaveBeenCalled();

    act(() => hls.made[0]!.fail(true));
    // The element reports the same failure: it counts once.
    fireEvent.error(video);
    await waitFor(() => expect(hls.made).toHaveLength(2));
    expect(renewLinks).toHaveBeenCalledTimes(1);
    expect(hls.made[0]!.destroyed).toBe(true);
    expect(hls.made[1]!.url).toBe(LINK);
    fireEvent.loadedMetadata(video);
    expect(video.currentTime).toBe(42);
    expect(playButton().disabled).toBe(false);
  });

  describe('and has captions', () => {
    const VTT = 'https://cdn/r.en.vtt?exp=1&sig=a';

    /** jsdom has no text tracks: one for each <track>, switched off at first. */
    const modes = new WeakMap<Element, { language: string; mode: string }>();
    const own = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'textTracks')!;
    beforeEach(() => {
      Object.defineProperty(HTMLMediaElement.prototype, 'textTracks', {
        configurable: true,
        get(this: HTMLMediaElement) {
          return [...this.querySelectorAll('track')].map((track) => {
            if (!modes.has(track)) modes.set(track, { language: track.srclang, mode: 'disabled' });
            return modes.get(track)!;
          });
        },
      });
    });
    afterEach(() => {
      Object.defineProperty(HTMLMediaElement.prototype, 'textTracks', own);
    });

    it('fetches them again each time hls.js has emptied them', async () => {
      const video = open(LINK, { en: VTT });
      /** The captions on the page have been fetched since, and are shown. */
      const shown = () =>
        waitFor(() => {
          const track = video.querySelector('track')!;
          expect(hls.emptied.has(track)).toBe(false);
          expect(track.getAttribute('src')).toBe(VTT);
          expect(modes.get(track)?.mode).toBe('showing');
        });
      await waitFor(() => expect(hls.made).toHaveLength(1));
      await shown();
      fireEvent.loadedMetadata(video);
      act(() => hls.made[0]!.fail(true));
      await waitFor(() => expect(hls.made).toHaveLength(2));
      await shown();
      expect(video.querySelectorAll('track')).toHaveLength(1);
    });

    it('leaves those of a plain file alone', async () => {
      const video = open('https://cdn/r.mp4?exp=1&sig=a', { en: VTT });
      const track = video.querySelector('track');
      fireEvent.loadedMetadata(video);
      fireEvent.error(video);
      await waitFor(() => expect(video.load).toHaveBeenCalled());
      fireEvent.loadedMetadata(video);
      expect(video.querySelector('track')).toBe(track);
    });
  });

  it('goes on playing if it was playing', async () => {
    const video = open('https://cdn/r.mp4?exp=1&sig=a');
    fireEvent.loadedMetadata(video);
    fireEvent.click(playButton());
    await screen.findByRole('button', { name: 'Pause' });
    Object.defineProperty(video, 'paused', { value: false, configurable: true });

    fireEvent.error(video);
    Object.defineProperty(video, 'paused', { value: true, configurable: true });
    expect(await screen.findByRole('button', { name: 'Play' })).toBeDefined();
    await waitFor(() => expect(video.load).toHaveBeenCalled());
    expect(play).toHaveBeenCalledTimes(1);
    fireEvent.loadedMetadata(video);
    await screen.findByRole('button', { name: 'Pause' });
    expect(play).toHaveBeenCalledTimes(2);
  });

  it('stays usable when the start was only interrupted', async () => {
    const video = open('https://cdn/r.mp4?exp=1&sig=a');
    fireEvent.loadedMetadata(video);
    play.mockRejectedValueOnce(new DOMException('interrupted by a new load request', 'AbortError'));
    fireEvent.click(playButton());
    await act(async () => {});
    expect(screen.queryByRole('alert')).toBeNull();
    expect(playButton().disabled).toBe(false);
  });

  it('leaves it to the file to say that it cannot be played', async () => {
    const video = open('https://cdn/r.mp4?exp=1&sig=a');
    fireEvent.loadedMetadata(video);
    // The start fails first, then the element reports the reason.
    Object.defineProperty(video, 'error', { value: { code: 4 }, configurable: true });
    play.mockRejectedValueOnce(new DOMException('no supported source was found', 'NotSupportedError'));
    fireEvent.click(playButton());
    await act(async () => {});
    expect(screen.queryByRole('alert')).toBeNull();
    fireEvent.error(video);
    await waitFor(() => expect(video.load).toHaveBeenCalled());
    expect(renewLinks).toHaveBeenCalledTimes(1);
  });

  it('says why when the browser does not let it start', async () => {
    const video = open('https://cdn/r.mp4?exp=1&sig=a');
    fireEvent.loadedMetadata(video);
    play.mockRejectedValueOnce(new Error('not allowed here'));
    fireEvent.click(playButton());
    expect((await screen.findByRole('alert')).textContent).toContain('not allowed here');
  });
});

describe('LiveCaptions', () => {
  afterEach(cleanup);

  it('renders nothing without segments', () => {
    const { container } = render(<LiveCaptions segments={[]} />);
    expect(container.firstChild).toBeNull();
  });

  it('renders final segments solid and interim lighter', () => {
    render(
      <LiveCaptions
        segments={[
          { id: 'f1', text: 'hello world', final: true },
          { id: 'i1', text: 'and more', final: false },
        ]}
      />,
    );
    expect(screen.getByText('hello world').className).toContain('mm-live-captions__final');
    expect(screen.getByText('and more').className).toContain('mm-live-captions__interim');
  });
});

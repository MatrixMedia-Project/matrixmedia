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
  type Media = { currentTime: number };
  type OnError = (event: string, data: { fatal: boolean; type: string }) => void;
  const made: { url: string; destroyed: boolean; fail: (fatal: boolean) => void }[] = [];
  class Hls {
    static isSupported = () => true;
    static Events = { ERROR: 'hlsError' };
    media: Media | null = null;
    onError: OnError = () => {};
    me = { url: '', destroyed: false, fail: (fatal: boolean) => this.onError('hlsError', { fatal, type: 'networkError' }) };
    constructor() {
      made.push(this.me);
    }
    loadSource(url: string) {
      this.me.url = url;
    }
    attachMedia(media: Media) {
      this.media = media;
    }
    on(_: string, handler: OnError) {
      this.onError = handler;
    }
    destroy() {
      this.me.destroyed = true;
      // Letting go of the element makes it forget its place.
      if (this.media) this.media.currentTime = 0;
    }
  }
  return { made, Hls };
});
vi.mock('hls.js', () => ({ default: hls.Hls }));

describe('RecordingPlayer when it cannot play', () => {
  const LINK = 'https://cdn/r.m3u8?exp=1&sig=a';
  const renewLinks = vi.fn(async () => {});
  const play = vi.fn(async () => {});

  beforeEach(() => {
    hls.made.length = 0;
    renewLinks.mockClear();
    play.mockReset().mockResolvedValue(undefined);
    HTMLMediaElement.prototype.play = play;
    HTMLMediaElement.prototype.pause = vi.fn();
    HTMLMediaElement.prototype.load = vi.fn();
  });
  afterEach(cleanup);

  function open(url: string) {
    const { container } = render(
      <RecordingPlayer recording={recording()} recordingUrl={url} renewLinks={renewLinks} />,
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

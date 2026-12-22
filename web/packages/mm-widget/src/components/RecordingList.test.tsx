import { afterEach, describe, expect, it, vi } from 'vitest';
import { render } from 'solid-js/web';
import { RecordingList } from './RecordingList';
import type { RecordingInfo } from '../types';

const Q = '?exp=1798000000&sig=0a1b2c';
const WEBM = `https://mm.example/_mm/recordings/r1.webm${Q}`;
const MP4 = `https://mm.example/_mm/recordings/r1.mp4${Q}`;

/** A row as mm-core sends it (`RecordingResponse` in the API contract). */
function recording(links: Partial<RecordingInfo>): RecordingInfo {
  return {
    id: 'r1',
    stream_id: 's1',
    host_user_id: '@host:example.org',
    media_type: 'video',
    title: 'Launch',
    status: 'ready',
    duration_ms: 2000,
    size_bytes: 4096,
    playback_url: null,
    mxc_url: null,
    thumbnail_url: null,
    mp4_url: null,
    created_at: '2026-12-01T10:00:00+00:00',
    min_tier_level: null,
    ...links,
  };
}

let dispose: (() => void) | undefined;
afterEach(() => {
  dispose?.();
  document.body.innerHTML = '';
});

function show(row: RecordingInfo): HTMLElement {
  const root = document.createElement('div');
  document.body.append(root);
  dispose = render(
    () => <RecordingList recordings={[row]} loading={false} error={null} hasMore={false} onLoadMore={() => {}} />,
    root,
  );
  return root;
}
const playButton = (root: HTMLElement) =>
  root.querySelector<HTMLButtonElement>('.mm-recording-item__play');

describe('RecordingList', () => {
  it.each([
    ['the MP4 copy first', { playback_url: WEBM, mp4_url: MP4 }, MP4],
    ['playback_url without an MP4 copy', { playback_url: WEBM }, WEBM],
    [
      'an mxc address through the download endpoint',
      { playback_url: 'mxc://example.org/abc' },
      '/_matrix/client/v1/media/download/example.org/abc',
    ],
  ])('plays %s', async (_name, links, src) => {
    const root = show(recording(links));
    playButton(root)!.click();
    await vi.waitFor(() =>
      expect(root.querySelector('video')?.getAttribute('src')).toBe(src),
    );
  });

  it('offers no play button for a recording without a link', () => {
    expect(playButton(show(recording({ min_tier_level: 1 })))).toBeNull();
  });
});

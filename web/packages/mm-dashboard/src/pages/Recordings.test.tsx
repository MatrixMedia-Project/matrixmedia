import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../api/AdminApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/AdminApiClient')>();
  return { ...actual, listRecordings: vi.fn(), deleteRecording: vi.fn(), rerunRecordingCaptions: vi.fn(), cleanupRecordings: vi.fn() };
});

import * as api from '../api/AdminApiClient';
import type { Recording } from '../types';
import { Recordings } from './Recordings';

const m = vi.mocked(api);

const recording = (o: Partial<Recording> = {}): Recording => ({
  id: 'rec-0001-abcdef',
  stream_id: 'stream-1',
  host_user_id: '@alice:example.org',
  media_type: 'video',
  title: 'Friday jam',
  status: 'ready',
  duration_ms: 33_000,
  size_bytes: 1024,
  playback_url: '/_mm/recordings/rec.webm?exp=1&sig=a',
  mp4_url: '/_mm/recordings/rec.mp4?exp=1&sig=b',
  mxc_url: null,
  created_at: '2026-12-22T21:30:00Z',
  ...o,
});

const button = (name: string) => screen.queryByRole('button', { name });
/** Opens the page and waits for the recording's row. */
async function open(...recordings: Recording[]) {
  m.listRecordings.mockResolvedValue(recordings);
  render(<Recordings />);
  await screen.findByTitle(recordings[0]!.id);
}

beforeEach(() => {
  vi.resetAllMocks();
  sessionStorage.setItem('mm_admin_role', 'admin');
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  sessionStorage.clear();
});

describe('Recordings: preview', () => {
  it('plays the MP4, and the original where there is none', async () => {
    await open(recording());
    fireEvent.click(button('Preview')!);
    const sources = [...document.querySelectorAll('video source')].map((s) => s.getAttribute('src'));
    expect(sources).toEqual([recording().mp4_url, recording().playback_url]);
  });

  it('says so when neither file can be played', async () => {
    await open(recording());
    fireEvent.click(button('Preview')!);
    expect(screen.queryByRole('alert')).toBeNull();
    fireEvent.error(document.querySelector('video source:last-child')!);
    expect(screen.getByRole('alert').textContent).toMatch(/empty or can’t be played/);
  });

  it('turns an mxc address, which no browser can open, into a download link', async () => {
    await open(recording({ mp4_url: null, playback_url: 'mxc://example.org/abc' }));
    fireEvent.click(button('Preview')!);
    const link = '/_matrix/client/v1/media/download/example.org/abc';
    expect(document.querySelector('video source')?.getAttribute('src')).toBe(link);
    expect(screen.getByRole('link', { name: 'Open in new tab' }).getAttribute('href')).toBe(link);
  });

  it('is not offered for an encrypted recording, which can still be deleted', async () => {
    await open(recording({ encrypted: true }));
    expect(screen.getByText('Encrypted')).toBeDefined();
    expect(button('Preview')).toBeNull();
    expect(button('Re-run captions')).toBeNull();
    expect(button('Delete')).not.toBeNull();
  });
});

describe('Recordings: a deleted one', () => {
  it('says that its files are gone, and cannot be selected', async () => {
    await open(recording(), recording({ id: 'rec-0002', status: 'deleted', playback_url: null, mp4_url: null }));
    fireEvent.click(screen.getByRole('button', { name: 'all' }));
    const row = (await screen.findByText('Files deleted')).closest('tr') as HTMLElement;
    expect(within(row).queryAllByRole('button')).toHaveLength(0);
    expect(within(row).queryByRole('checkbox')).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Select all' }));
    expect(button('Delete 1 selected')).not.toBeNull();
  });
});

describe('Recordings: one that is not finished', () => {
  const REFUSED = 'the recording is still running: end the stream first';
  const refusal = (message?: string) =>
    new api.AdminApiError(409, message ? { error: 'MM_STREAM_ACTIVE', message, retry_after_ms: null } : null);

  it.each(['recording', 'paused'] as const)('cannot be selected while it is %s, and says why', async (status) => {
    await open(recording(), recording({ id: 'rec-0002', title: 'On air', status }));
    const row = screen.getByTitle('rec-0002').closest('tr') as HTMLElement;
    expect((within(row).getByRole('checkbox') as HTMLInputElement).disabled).toBe(true);
    expect(within(row).getByText('Not finished').getAttribute('title')).toMatch(/cannot be selected.*once its stream has ended/i);

    fireEvent.click(screen.getByRole('checkbox', { name: 'Select all' }));
    expect(button('Delete 1 selected')).not.toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Select all' }) as HTMLInputElement).checked).toBe(true);
  });

  it('is no longer selected once it goes on recording', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    await open(recording({ status: 'processing' }));
    fireEvent.click(screen.getByRole('checkbox', { name: 'Select recording rec-0001-abcdef' }));
    expect(button('Delete 1 selected')).not.toBeNull();
    m.listRecordings.mockResolvedValue([recording({ status: 'recording' })]);
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(button('Delete 1 selected')).toBeNull();
  });

  // The list does not tell a live stream from one that ended and left its recording open: the
  // server knows, and its answer is shown.
  it('can be deleted when its stream has ended', async () => {
    m.deleteRecording.mockResolvedValue({ ok: true });
    await open(recording({ status: 'recording' }));
    fireEvent.click(button('Delete')!);
    const dialog = screen.getByRole('dialog');
    expect(dialog.textContent).toMatch(/not finished.*end the stream first/i);
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(m.deleteRecording.mock.calls).toEqual([['rec-0001-abcdef']]);
  });

  it.each([
    ['in the words of the server', REFUSED, REFUSED],
    ['in our own when the server sends none', undefined, /still running.*end the stream/i],
  ])('says %s that it is really running, and keeps the dialog open', async (_, message, shown) => {
    m.deleteRecording.mockRejectedValue(refusal(message));
    await open(recording({ status: 'recording' }));
    fireEvent.click(button('Delete')!);
    const dialog = screen.getByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    expect((await within(dialog).findByRole('alert')).textContent).toMatch(shown);
    expect(screen.queryByRole('dialog')).not.toBeNull();
  });
});

describe('Recordings: delete', () => {
  it('names the recording, and shows a failure in the dialog', async () => {
    m.deleteRecording.mockRejectedValueOnce(new Error('the media server is down')).mockResolvedValueOnce({ ok: true });
    await open(recording());
    fireEvent.click(button('Delete')!);
    const dialog = screen.getByRole('dialog', { name: 'Delete “Friday jam” by @alice:example.org?' });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    expect((await within(dialog).findByRole('alert')).textContent).toBe('the media server is down');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(m.deleteRecording.mock.calls).toEqual([['rec-0001-abcdef'], ['rec-0001-abcdef']]);
  });
});

describe('Recordings: delete many', () => {
  const three = [
    recording({ id: 'rec-1', title: 'One' }),
    recording({ id: 'rec-2', title: null }),
    recording({ id: 'rec-3', title: 'Three' }),
  ];

  it('says which ones failed and why, and keeps those selected', async () => {
    m.deleteRecording.mockImplementation(async (id) => {
      if (id === 'rec-1') return { ok: true };
      if (id === 'rec-2') throw new api.AdminApiError(409, null);
      throw new Error('the media server is down');
    });
    await open(...three);
    fireEvent.click(screen.getByRole('checkbox', { name: 'Select all' }));
    fireEvent.click(button('Delete 3 selected')!);
    m.listRecordings.mockResolvedValue(three.slice(1));
    fireEvent.click(button('Delete 3')!);

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('2 of 3 recordings could not be deleted');
    expect(within(alert).getAllByRole('listitem').map((li) => li.textContent)).toEqual([
      'recording rec-2 by @alice:example.org: This recording is still running. End the stream first, then delete it.',
      '“Three” by @alice:example.org: the media server is down',
    ]);
    expect(screen.getByText('Deleted 1 recording(s)')).toBeDefined();
    expect(await screen.findByRole('button', { name: 'Delete 2 selected' })).toBeDefined();
  });

  it('claims no success when none was deleted', async () => {
    m.deleteRecording.mockRejectedValue(new Error('the media server is down'));
    await open(recording());
    fireEvent.click(screen.getByRole('checkbox', { name: 'Select all' }));
    fireEvent.click(button('Delete 1 selected')!);
    fireEvent.click(button('Delete 1')!);
    expect((await screen.findByRole('alert')).textContent).toContain('1 of 1 recordings could not be deleted');
    expect(screen.queryByText(/^Deleted/)).toBeNull();
  });
});

describe('Recordings: the message of an action', () => {
  /** A failed re-run of the captions has left its error on the page. */
  async function openWithOldError() {
    m.rerunRecordingCaptions.mockRejectedValueOnce(new Error('captions are off'));
    await open(recording());
    fireEvent.click(button('Re-run captions')!);
    await screen.findByText('captions are off');
  }

  it('goes when a recording is deleted', async () => {
    await openWithOldError();
    m.deleteRecording.mockResolvedValue({ ok: true });
    fireEvent.click(button('Delete')!);
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Delete' }));
    expect(await screen.findByText(/^Deleted recording/)).toBeDefined();
    expect(screen.queryByText('captions are off')).toBeNull();
  });

  it('goes as soon as many are being deleted', async () => {
    await openWithOldError();
    m.deleteRecording.mockReturnValue(new Promise(() => {}));
    fireEvent.click(screen.getByRole('checkbox', { name: 'Select all' }));
    fireEvent.click(button('Delete 1 selected')!);
    fireEvent.click(button('Delete 1')!);
    await waitFor(() => expect(m.deleteRecording).toHaveBeenCalled());
    expect(screen.queryByText('captions are off')).toBeNull();
  });

  it('does not stay beside the error of the next action', async () => {
    m.deleteRecording.mockResolvedValue({ ok: true });
    m.rerunRecordingCaptions.mockRejectedValue(new Error('captions are off'));
    await open(recording());
    fireEvent.click(button('Delete')!);
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Delete' }));
    await screen.findByText(/^Deleted recording/);
    m.cleanupRecordings.mockRejectedValue(new Error('no retention'));
    await waitFor(() => expect((button('Cleanup old recordings') as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(button('Cleanup old recordings')!);
    fireEvent.click(button('Run Cleanup')!);
    await screen.findByText('no retention');
    expect(screen.queryByText(/^Deleted recording/)).toBeNull();
  });
});

describe('Recordings: captions', () => {
  it.each([
    ['ready', true],
    ['recording', false],
    ['paused', false],
    ['processing', false],
    ['failed', false],
  ] as const)('of a recording that is %s: re-run offered is %s', async (status, offered) => {
    await open(recording({ status }));
    expect(button('Re-run captions') !== null).toBe(offered);
    expect(button('Delete')).not.toBeNull();
  });

  it('shows a failed caption job and why', async () => {
    await open(recording({ caption_status: 'failed', caption_error: 'no usable audio' }));
    expect(screen.getByText('failed', { selector: '.mm-pill' }).closest('[title]')?.getAttribute('title')).toBe(
      'no usable audio',
    );
  });

  it('says why the server refuses to re-run them', async () => {
    m.rerunRecordingCaptions.mockRejectedValue(new api.AdminApiError(409, null));
    await open(recording());
    fireEvent.click(button('Re-run captions')!);
    expect((await screen.findByRole('alert')).textContent).toMatch(/ready, not encrypted, and stored on this server/);
  });

  it('keeps the reason of a failed re-run on screen when the list refreshes', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    m.rerunRecordingCaptions.mockRejectedValue(new Error('captions are off'));
    await open(recording());
    fireEvent.click(button('Re-run captions')!);
    await screen.findByText('captions are off');
    const before = m.listRecordings.mock.calls.length;
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(m.listRecordings.mock.calls.length).toBeGreaterThan(before);
    expect(screen.getByText('captions are off')).toBeDefined();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { updateMyTierBadge, uploadMyTierBadgeImage } from './CreatorApiClient';

// Tier badge calls: path, method and body shape.

let fetchMock: ReturnType<typeof vi.fn>;

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
}

function lastCall() {
  expect(fetchMock).toHaveBeenCalledTimes(1);
  const call = fetchMock.mock.calls[0];
  if (!call) throw new Error('fetch was not called');
  return call as [string, RequestInit];
}

beforeEach(() => {
  sessionStorage.setItem('mm_admin_token', 'tok-1');
  fetchMock = vi.fn();
  vi.stubGlobal('fetch', fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
  sessionStorage.clear();
});

describe('tier badge client calls', () => {
  it('uploadMyTierBadgeImage posts the file as multipart field "file"', async () => {
    fetchMock.mockResolvedValue(
      json({ badge_url: 'https://mm.example/_mm/client/v1/media/badges/ab.png' }),
    );
    const file = new File([new Uint8Array([0x89, 0x50, 0x4e, 0x47])], 'b.png', { type: 'image/png' });
    const r = await uploadMyTierBadgeImage('t 1', file);
    const [url, init] = lastCall();
    expect(url).toBe('/_mm/client/v1/creator/tiers/t%201/badge');
    expect(init.method).toBe('POST');
    expect(init.body instanceof FormData).toBe(true);
    expect(((init.body as FormData).get('file') as File).name).toBe('b.png');
    const headers = init.headers as Record<string, string>;
    expect(headers['Content-Type']).toBeUndefined();
    expect(headers['Authorization']).toBe('Bearer tok-1');
    expect(r.badge_url).toBe('https://mm.example/_mm/client/v1/media/badges/ab.png');
  });

  it('updateMyTierBadge sends "" to clear', async () => {
    fetchMock.mockResolvedValue(json({}));
    await updateMyTierBadge('t1', '');
    const [, init] = lastCall();
    expect(JSON.parse(init.body as string)).toEqual({ badge_url: '' });
  });
});

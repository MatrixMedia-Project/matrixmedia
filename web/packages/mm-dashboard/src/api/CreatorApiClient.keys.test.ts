import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { CreatorApiError, createMyKey, getMyKeys, revokeMyKey, rotateMyKey, type CreatorKeyView } from './CreatorApiClient';

// The four labelled-key calls: path, method and body shape against the pinned contract.

const VIEW: CreatorKeyView = {
  id: 'k1',
  label: 'OBS bridge',
  masked_key: 'mm_live_ab12…cd34',
  scopes: ['ingest.publish'],
  default_room_id: '!room:example.org',
  plugin_id: null,
  created_at: '2026-12-11T10:00:00Z',
  last_used_at: null,
  expires_at: null,
  revoked: false,
  state: 'active',
};

let fetchMock: ReturnType<typeof vi.fn>;

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
}

/** The single fetch call: url, method, parsed body (undefined when none), headers. */
function sent() {
  expect(fetchMock).toHaveBeenCalledTimes(1);
  const call = fetchMock.mock.calls[0];
  if (!call) throw new Error('fetch was not called');
  const [url, init] = call as [string, RequestInit];
  return {
    url,
    method: init.method ?? 'GET',
    body: typeof init.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined,
    headers: init.headers as Record<string, string>,
  };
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

describe('labelled key client', () => {
  it('getMyKeys GETs /keys with the session token and returns {keys}', async () => {
    fetchMock.mockResolvedValue(json({ keys: [VIEW] }));
    const r = await getMyKeys();
    const s = sent();
    expect(s.url).toBe('/_mm/client/v1/creator/me/keys');
    expect(s.method).toBe('GET');
    expect(s.body).toBeUndefined();
    expect(s.headers['Authorization']).toBe('Bearer tok-1');
    expect(r).toEqual({ keys: [VIEW] });
  });

  it('createMyKey POSTs exactly the given body to /keys and returns the reveal', async () => {
    fetchMock.mockResolvedValue(json({ ...VIEW, key: `mm_live_${'a'.repeat(64)}` }, 201));
    const body = {
      label: 'OBS bridge',
      scopes: ['ingest.publish'],
      default_room_id: '!room:example.org',
      expires_at: '2030-01-01T00:00:00.000Z',
    };
    const r = await createMyKey(body);
    const s = sent();
    expect(s.url).toBe('/_mm/client/v1/creator/me/keys');
    expect(s.method).toBe('POST');
    expect(s.body).toEqual(body);
    expect(s.headers['Content-Type']).toBe('application/json');
    expect(r.key).toBe(`mm_live_${'a'.repeat(64)}`);
  });

  it('createMyKey sends a null room for a non-ingest key as given', async () => {
    fetchMock.mockResolvedValue(json({ ...VIEW, scopes: ['analytics.read'], default_room_id: null }, 201));
    await createMyKey({ label: 'Stats', scopes: ['analytics.read'], default_room_id: null, expires_at: null });
    expect(sent().body).toEqual({ label: 'Stats', scopes: ['analytics.read'], default_room_id: null, expires_at: null });
  });

  it('rotateMyKey POSTs {} to /keys/{id}/rotate, id URL-encoded', async () => {
    fetchMock.mockResolvedValue(json({ ...VIEW, key: `mm_live_${'b'.repeat(64)}` }));
    const r = await rotateMyKey('k 1/x');
    const s = sent();
    expect(s.url).toBe('/_mm/client/v1/creator/me/keys/k%201%2Fx/rotate');
    expect(s.method).toBe('POST');
    expect(s.body).toEqual({});
    expect(r.key).toBe(`mm_live_${'b'.repeat(64)}`);
  });

  it('revokeMyKey POSTs {} to /keys/{id}/revoke', async () => {
    fetchMock.mockResolvedValue(json({ revoked: true }));
    const r = await revokeMyKey('k1');
    const s = sent();
    expect(s.url).toBe('/_mm/client/v1/creator/me/keys/k1/revoke');
    expect(s.method).toBe('POST');
    expect(s.body).toEqual({});
    expect(r).toEqual({ revoked: true });
  });

  it('surfaces the server {error, message} as a CreatorApiError', async () => {
    fetchMock.mockResolvedValue(
      json({ error: 'MM_INVALID_REQUEST', message: 'at most 25 active keys per creator' }, 400),
    );
    const err = await createMyKey({ label: 'x', scopes: ['analytics.read'], default_room_id: null }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(CreatorApiError);
    expect((err as CreatorApiError).message).toBe('at most 25 active keys per creator');
    expect((err as CreatorApiError).status).toBe(400);
    expect((err as CreatorApiError).code).toBe('MM_INVALID_REQUEST');
  });

  it('offers no delete call (revoked keys are retained)', async () => {
    const mod: Record<string, unknown> = await import('./CreatorApiClient');
    expect(mod['deleteMyKey']).toBeUndefined();
  });
});

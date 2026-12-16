import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import * as api from './AdminApiClient';

const BASE = '/_mm/admin/v1/streamer-accounts';
const ALICE = '%40alice%3Aexample.org';

type FetchMock = ReturnType<typeof vi.fn>;
const fetchMock = () => fetch as unknown as FetchMock;
const lastCall = () => fetchMock().mock.calls[0] as [string, RequestInit];
const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

describe('streamer account calls', () => {
  beforeEach(() => {
    sessionStorage.setItem('mm_admin_token', 't0k');
    vi.stubGlobal('fetch', vi.fn());
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    sessionStorage.clear();
  });

  it('lists the accounts', async () => {
    fetchMock().mockResolvedValue(json([]));
    expect(await api.getStreamerAccounts()).toEqual([]);
    const [url, init] = lastCall();
    expect(url).toBe(BASE);
    expect(init.method).toBeUndefined();
    expect((init.headers as Record<string, string>)['Authorization']).toBe('Bearer t0k');
  });

  it('reads one account with the user id encoded', async () => {
    fetchMock().mockResolvedValue(json({ account: { user_id: '@alice:example.org' }, entries: [] }));
    const detail = await api.getStreamerAccount('@alice:example.org');
    expect(detail.entries).toEqual([]);
    expect(lastCall()[0]).toBe(`${BASE}/${ALICE}`);
  });

  it('posts an entry and reads the 201 answer', async () => {
    fetchMock().mockResolvedValue(json({ user_id: '@alice:example.org', balance_minor: 1250 }, 201));
    const body = { kind: 'deposit' as const, amount_minor: 1250, note: 'bank transfer', request_id: 'r-1' };
    const account = await api.postAccountEntry('@alice:example.org', body);
    expect(account.balance_minor).toBe(1250);
    const [url, init] = lastCall();
    expect(url).toBe(`${BASE}/${ALICE}/entries`);
    expect(init.method).toBe('POST');
    expect(init.body).toBe('{"kind":"deposit","amount_minor":1250,"note":"bank transfer","request_id":"r-1"}');
  });

  it('patches the settings with only the fields given', async () => {
    fetchMock().mockResolvedValue(json({ user_id: '@alice:example.org' }));
    await api.patchStreamerAccount('@alice:example.org', { minus_allowance_minor: null });
    const [url, init] = lastCall();
    expect(url).toBe(`${BASE}/${ALICE}`);
    expect(init.method).toBe('PATCH');
    expect(init.body).toBe('{"minus_allowance_minor":null}');
  });

  it('surfaces the 409 code for a reused request id', async () => {
    fetchMock().mockResolvedValue(json({ error: 'MM_REQUEST_ID_REUSED', message: 'x' }, 409));
    await expect(
      api.postAccountEntry('@alice:example.org', { kind: 'deposit', amount_minor: 1, note: 'abc', request_id: 'r' }),
    ).rejects.toMatchObject({ status: 409, code: 'MM_REQUEST_ID_REUSED' });
  });
});

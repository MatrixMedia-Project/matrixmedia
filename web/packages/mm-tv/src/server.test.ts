import { afterEach, expect, test, vi } from 'vitest';
import { Final, Server } from './server';

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

function answers(status: number, body: unknown) {
  const fetch = vi.fn(async (_url: string, _init: RequestInit) => new Response(JSON.stringify(body), { status }));
  vi.stubGlobal('fetch', fetch);
  return fetch;
}

test('the secret goes in a header, never in the address', async () => {
  const fetch = answers(200, { stream_id: 's' });
  await new Server('abc').now('playing', 's');
  const [url, init] = fetch.mock.calls[0]!;
  expect(url).toBe('/_mm/client/v1/tv/now');
  expect(init.headers).toMatchObject({ Authorization: 'TV abc' });
  expect((init.headers as Record<string, string>)['X-MM-Client']).toMatch(/^matrixmedia-tv\/\d+\.\d+\.\d+ \(tv; build 0\)$/);
  expect(JSON.parse(init.body as string)).toEqual({ shows: 'playing', stream_id: 's' });
});

test.each([
  ['MM_TV_STOPPED', 'stopped'],
  ['MM_TV_NO_ACCESS', 'no_access'],
  ['MM_TV_ENDED', 'ended'],
])('%s is final', async (error, why) => {
  answers(403, { error });
  await expect(new Server('abc').offer({ type: 'offer' })).rejects.toEqual(new Final(why as 'stopped'));
});

test.each([
  [403, { error: 'MM_PERMISSION_DENIED' }],
  [403, 'a page of some proxy'],
  [404, { error: 'MM_TV_STOPPED' }],
  [429, { error: 'MM_RATE_LIMITED' }],
  [503, { error: 'MM_SFU_UNAVAILABLE' }],
  [200, null],
])('%s %j means: ask again', async (status, body) => {
  answers(status, body);
  const error = await new Server('abc').now('playing').catch((e: unknown) => e);
  expect(error).toBeInstanceOf(Error);
  expect(error).not.toBeInstanceOf(Final);
});

test('a server that does not answer is given up, and that is not final', async () => {
  vi.useFakeTimers();
  vi.stubGlobal('fetch', (_url: string, init: RequestInit) =>
    new Promise((_, fail) => init.signal!.addEventListener('abort', () => fail(new Error('aborted')))));
  const asked = new Server('abc').now('playing').catch((e: unknown) => e);
  await vi.advanceTimersByTimeAsync(8_000);
  expect(await asked).not.toBeInstanceOf(Final);
});

test('closing bothers nobody, whatever the answer', async () => {
  const fetch = answers(403, { error: 'MM_TV_STOPPED' });
  await new Server('abc').closes();
  expect(fetch.mock.calls[0]![1].keepalive).toBe(true);
});

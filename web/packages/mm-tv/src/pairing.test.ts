// @vitest-environment node
// jsdom has no crypto.subtle.
import { beforeEach, expect, test, vi } from 'vitest';
import { Pairing, fingerprint, type Listener } from './pairing';

let sent: [string, Record<string, unknown>][];
let listener: { [K in keyof Listener]: ReturnType<typeof vi.fn> };
let pairing: Pairing;

beforeEach(() => {
  sent = [];
  listener = { paired: vi.fn(), approved: vi.fn(), bye: vi.fn() };
  pairing = new Pairing((to, message) => sent.push([to, message as Record<string, unknown>]), listener as unknown as Listener);
});

const last = () => sent[sent.length - 1]!;

test('the first phone gets a word and the fingerprint of the secret, never the secret', async () => {
  await pairing.heard('a', { type: 'hello', name: ' Artem ' });
  const [to, message] = last();
  const secret = listener.paired.mock.calls[0]![0] as string;
  expect(listener.paired.mock.calls[0]![1]).toBe('Artem');
  expect(secret).toMatch(/^[0-9a-f]{64}$/);
  expect(to).toBe('a');
  expect(message).toEqual({ type: 'paired', word: expect.stringMatching(/^[0-9a-f]{32}$/), hash: await fingerprint(secret) });
  expect(JSON.stringify(sent)).not.toContain(secret);
});

test('everybody else is told that the TV is in use, and hears nothing more', async () => {
  await pairing.heard('a', { type: 'hello' });
  await pairing.heard('b', { type: 'hello', name: 'Bob' });
  await pairing.heard('b', { type: 'hello', word: 'guessed' });
  expect(sent.slice(1)).toEqual([['b', { type: 'busy' }], ['b', { type: 'busy' }]]);
  expect(listener.paired).toHaveBeenCalledTimes(1);
});

test('without the word nothing counts', async () => {
  await pairing.heard('a', { type: 'hello' });
  for (const message of [{ type: 'bye' }, { type: 'approved', word: '' }, { type: 'bye', word: 'x' }, '{', 'null', 7, null, []]) {
    await pairing.heard('b', message);
  }
  expect(listener.approved).not.toHaveBeenCalled();
  expect(listener.bye).not.toHaveBeenCalled();
});

test('before the first hello an empty word is no word', async () => {
  await pairing.heard('a', { type: 'bye', word: '' });
  expect(listener.bye).not.toHaveBeenCalled();
});

test('the same phone is known by its word, also as text and from another connection', async () => {
  await pairing.heard('a', { type: 'hello' });
  const word = last()[1].word as string;
  await pairing.heard('a', JSON.stringify({ type: 'approved', word }));
  expect(listener.approved).toHaveBeenCalledTimes(1);
  pairing.settle();
  pairing.gone('a');
  await pairing.heard('a2', { type: 'hello', word });
  expect(last()).toEqual(['a2', { type: 'paired', word, hash: undefined }]);
  expect(listener.paired).toHaveBeenCalledTimes(1);
  await pairing.heard('a2', { type: 'bye', word });
  expect(listener.bye).toHaveBeenCalledTimes(1);
});

test('a phone that left before anybody approved blocks nobody', async () => {
  await pairing.heard('a', { type: 'hello' });
  const first = last()[1];
  pairing.gone('a');
  await pairing.heard('b', { type: 'hello', name: 'Bob' });
  const second = last()[1];
  expect(second.type).toBe('paired');
  expect(second.word).not.toBe(first.word);
  expect(second.hash).not.toBe(first.hash);
  await pairing.heard('a', { type: 'bye', word: first.word });
  expect(listener.bye).not.toHaveBeenCalled();
});

test('once approved, the TV stays with its phone although that has left', async () => {
  await pairing.heard('a', { type: 'hello' });
  pairing.settle();
  pairing.gone('a');
  await pairing.heard('b', { type: 'hello' });
  expect(last()).toEqual(['b', { type: 'busy' }]);
});

test('a name of 300 characters is cut between characters', async () => {
  await pairing.heard('a', { type: 'hello', name: '📺'.repeat(300) });
  expect(listener.paired.mock.calls[0]![1]).toBe('📺'.repeat(80));
});

/** The same pair stands in the server's tests (`tv/screen.rs`): what is hashed is the text. */
test('the fingerprint is that of the text', async () => {
  expect(await fingerprint('abc')).toBe('ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad');
});

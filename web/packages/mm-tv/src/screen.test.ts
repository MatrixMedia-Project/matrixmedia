import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { Screen } from './screen';
import type { Now } from './server';
import type { View } from './session';

const now: Now = { stream_id: 's', state: 'live', way: 'live', sound_only: false, title: 'Evening show', host_name: 'Nova', ask_again_ms: 1 };
let root: HTMLElement;
let screen: Screen;

beforeEach(() => {
  vi.useFakeTimers();
  root = document.createElement('div');
  screen = new Screen(root, 'Artem');
});
afterEach(() => vi.useRealTimers());

const says = () => Array.from(root.querySelectorAll('.headline, .line'), (e) => e.textContent);

test.each<[View, string[]]>([
  [{ kind: 'loading' }, ['For Artem', 'Evening show']],
  [{ kind: 'picture' }, ['Evening show', 'Nova']],
  [{ kind: 'sound' }, ['Evening show', 'Nova']],
  [{ kind: 'again' }, ['Connecting again…', '']],
  [{ kind: 'paused' }, ['Nova has paused', 'Evening show']],
  [{ kind: 'cannot' }, ['This TV cannot show this broadcast', 'Evening show']],
  [{ kind: 'away' }, ['', '']],
  [{ kind: 'over', why: 'stopped' }, ['Stopped', 'Evening show']],
  [{ kind: 'over', why: 'no_access' }, ['You can no longer watch this broadcast', 'Evening show']],
  [{ kind: 'over', why: 'ended' }, ['The broadcast is over', 'Evening show']],
])('%j', (view, words) => {
  screen.show(view, now);
  expect(says()).toEqual(words);
  expect(root.dataset.view).toBe(view.kind);
});

test('without a title or a name nothing is made up', () => {
  const bare = { ...now, title: '  ', host_name: 'Nova' };
  screen.show({ kind: 'picture' }, bare);
  expect(says()).toEqual(['Nova', '']);
  screen.person = '';
  screen.show({ kind: 'loading' }, null);
  expect(says()).toEqual(['', '']);
});

test('the title goes after six seconds, and a short cut does not bring it back', () => {
  screen.show({ kind: 'picture' }, now);
  expect(root.classList.contains('begins')).toBe(true);
  vi.advanceTimersByTime(6_000);
  expect(root.classList.contains('begins')).toBe(false);
  screen.show({ kind: 'again' }, now);
  screen.show({ kind: 'picture' }, now);
  expect(root.classList.contains('begins')).toBe(false);
  screen.show({ kind: 'paused' }, now);
  screen.show({ kind: 'picture' }, now);
  expect(root.classList.contains('begins')).toBe(true);
});

test('words on a dark screen move on', () => {
  const places = new Set<string>();
  for (let n = 0; n < 4; n++) {
    places.add(root.dataset.place!);
    vi.advanceTimersByTime(30_000);
  }
  expect(places.size).toBe(4);
});

test('a title is text, whatever is in it', () => {
  screen.show({ kind: 'picture' }, { ...now, title: '<img src=x onerror=alert(1)>' });
  expect(root.querySelector('img')).toBeNull();
  expect(says()[0]).toBe('<img src=x onerror=alert(1)>');
});

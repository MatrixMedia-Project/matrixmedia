// @vitest-environment node
/** What is built. CI builds the package before it tests it; without a build this fails. */
import { expect, test } from 'vitest';

const files = import.meta.glob('../dist/**/*.{js,css,html}', { query: '?raw', import: 'default', eager: true }) as Record<string, string>;
const built = Object.values(files).join('\n');

test('there is a build', () => {
  expect(Object.keys(files).length, 'run "npm run build" first').toBeGreaterThan(2);
});

test('the page talks to its own server and to Google, and keeps nothing', () => {
  const addresses = built.match(/https?:\/\/[^\s"'`)]+/g) ?? [];
  const known = ['https://www.gstatic.com/cast/sdk/libs/caf_receiver/v3/cast_receiver_framework.js', 'http://www.w3.org/2000/svg'];
  expect(addresses.filter((a) => !known.includes(a))).toEqual([]);
  expect(built).not.toMatch(/localStorage|sessionStorage|indexedDB|document\.cookie|console\./);
});

/** An old Cast device has an old browser, and the type check knows only new ones. */
test('nothing is used that Chromium 90 does not have', () => {
  for (const missing of ['AbortSignal.timeout', 'AbortSignal.any', 'structuredClone', 'randomUUID', '.hasOwn(', '.at(', '.findLast', '.toSorted', '.replaceAll', 'Array.fromAsync', ':has(', 'inset:', 'dvh', 'aspect-ratio']) {
    expect(built.includes(missing), missing).toBe(false);
  }
});

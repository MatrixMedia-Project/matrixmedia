import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { waitFor } from '@testing-library/react';

const asked: string[] = [];

beforeEach(() => {
  asked.length = 0;
  vi.resetModules();
  document.body.innerHTML = '<div id="root"></div>';
  vi.stubGlobal('fetch', async (url: string) => {
    asked.push(url);
    return new Response('{"message":"x"}', { status: 404 });
  });
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.history.replaceState(null, '', '/');
});

async function open(path: string) {
  window.history.replaceState(null, '', path);
  await import('./main');
}
const NOTHING_HERE = 'There is nothing to see here at the moment.';

describe('what an address opens', () => {
  // Other sites can show all of these: the proxy takes them for the frame.
  for (const path of ['/_mm/viewer/frame/nova?light', '/_mm/viewer/%66rame/nova', '/_mm/viewer/frame//nova']) {
    it(`${path}: the frame, without the other pages`, async () => {
      await open(path);
      await waitFor(() => expect(document.body.textContent).toBe(NOTHING_HERE));
      // More than once in strict mode, and nothing else.
      expect([...new Set(asked)]).toEqual(['/_mm/client/v1/creators/nova/page']);
      // No router listens: a change of the address shows nothing else.
      window.history.pushState(null, '', '/_mm/viewer/creator/nova');
      window.dispatchEvent(new PopStateEvent('popstate'));
      await new Promise((r) => setTimeout(r, 20));
      expect(document.body.textContent).toBe(NOTHING_HERE);
    });
  }

  it('the page of a creator, as before', async () => {
    await open('/_mm/viewer/creator/nova');
    await waitFor(() => expect(document.body.textContent).toContain('There is no such page'));
  });

  it('inside another site: the frame, and no other page whatever the proxy says', async () => {
    vi.spyOn(window, 'parent', 'get').mockReturnValue({} as Window);
    // Traefik 3.7 takes this one for the frame.
    await open('/_mm/viewer/;/frame/nova');
    await waitFor(() => expect(document.body.textContent).toBe('This page does not open inside another site.'));
    expect(asked).toEqual([]);

    vi.resetModules();
    document.body.innerHTML = '<div id="root"></div>';
    await open('/_mm/viewer/frame/nova');
    await waitFor(() => expect(document.body.textContent).toBe(NOTHING_HERE));
  });
});

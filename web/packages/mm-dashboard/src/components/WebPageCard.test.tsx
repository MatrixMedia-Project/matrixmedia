import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, getMyWebPage: vi.fn(), putMyWebPage: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { CreatorApiError } from '../api/CreatorApiClient';
import { WEB_PAGE_COPY, WebPageCard } from './WebPageCard';

const m = vi.mocked(api);
const NOVA = { url: 'https://nova.example/', site: 'nova.example' };

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

const field = () => screen.getByRole('textbox', { name: WEB_PAGE_COPY.title }) as HTMLInputElement;
const press = (name: string) => fireEvent.click(screen.getByRole('button', { name }));

/** The card with `page` loaded. */
async function loaded(page: typeof NOVA | null) {
  m.getMyWebPage.mockResolvedValue(page);
  render(<WebPageCard />);
  await waitFor(() => expect(field().value).toBe(page?.url ?? ''));
}

describe('WebPageCard', () => {
  it('saves an address, and shows it as the server keeps it', async () => {
    await loaded(null);
    m.putMyWebPage.mockResolvedValue(NOVA);
    fireEvent.change(field(), { target: { value: ' https://Nova.example ' } });
    press('Save');
    await waitFor(() => expect(screen.getByText(/The link reads nova\.example/)).toBeTruthy());
    expect(m.putMyWebPage).toHaveBeenCalledWith('https://Nova.example');
    expect(field().value).toBe(NOVA.url);
  });

  it.each([
    ['nova.example', 'https://nova.example'],
    ['nova.example:8443/a', 'https://nova.example:8443/a'],
    ['http://nova.example', 'http://nova.example'],
  ])('puts https:// before an address without a beginning: %s', async (typed, sent) => {
    await loaded(null);
    m.putMyWebPage.mockResolvedValue(NOVA);
    fireEvent.change(field(), { target: { value: typed } });
    press('Save');
    await waitFor(() => expect(m.putMyWebPage).toHaveBeenCalledWith(sent));
  });

  it('removes it, and only offers that when there is one', async () => {
    await loaded(NOVA);
    m.putMyWebPage.mockResolvedValue(null);
    press('Remove');
    await waitFor(() => expect(screen.getByText('Removed.')).toBeTruthy());
    expect(m.putMyWebPage).toHaveBeenCalledWith('');
    expect(field().value).toBe('');
    expect(screen.queryByRole('button', { name: 'Remove' })).toBeNull();
  });

  it('says what the server finds wrong, and leaves what was typed', async () => {
    await loaded(NOVA);
    m.putMyWebPage.mockRejectedValue(
      new CreatorApiError(400, 'the address must not contain spaces', 'MM_INVALID_REQUEST', true),
    );
    fireEvent.change(field(), { target: { value: 'https://no va.example' } });
    press('Save');
    await waitFor(() =>
      expect(screen.getByRole('alert').textContent).toBe('Not saved: the address must not contain spaces.'),
    );
    expect(field().value).toBe('https://no va.example');
  });

  it('does not show what only a machine would say', async () => {
    await loaded(NOVA);
    m.putMyWebPage.mockRejectedValue(new CreatorApiError(502, 'HTTP 502'));
    press('Save');
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe(WEB_PAGE_COPY.saveFailed));
  });

  it('says that an older server has no such field', async () => {
    m.getMyWebPage.mockRejectedValue(new CreatorApiError(404, 'HTTP 404', 'HTTP_404'));
    render(<WebPageCard />);
    await waitFor(() => expect(screen.getByText(WEB_PAGE_COPY.unavailable)).toBeTruthy());
    expect(screen.queryByRole('textbox')).toBeNull();
  });

  it('offers to try again when it did not load', async () => {
    m.getMyWebPage.mockRejectedValueOnce(new TypeError('Failed to fetch')).mockResolvedValueOnce(NOVA);
    render(<WebPageCard />);
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe(WEB_PAGE_COPY.loadFailed));
    press('Retry');
    await waitFor(() => expect(field().value).toBe(NOVA.url));
  });
});

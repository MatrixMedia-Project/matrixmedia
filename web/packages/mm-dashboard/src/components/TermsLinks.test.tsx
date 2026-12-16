import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, getLegalLinks: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { TermsLinks, safeTermsUrl } from './TermsLinks';

const m = vi.mocked(api);
const CREATOR = 'https://steegler.com/creator-terms.html';
const SUBSCRIBER = 'https://steegler.com/subscriber-terms.html';

describe('TermsLinks', () => {
  beforeEach(() => vi.clearAllMocks());
  afterEach(cleanup);

  it('links both terms when the operator set them', async () => {
    m.getLegalLinks.mockResolvedValue({ creator_terms_url: CREATOR, subscriber_terms_url: SUBSCRIBER });
    render(<TermsLinks show={['creator', 'subscriber']} />);
    expect((await screen.findByRole('link', { name: 'Creator terms' })).getAttribute('href')).toBe(CREATOR);
    expect(screen.getByRole('link', { name: 'Subscriber terms' }).getAttribute('href')).toBe(SUBSCRIBER);
  });

  it('shows only the kinds asked for', async () => {
    m.getLegalLinks.mockResolvedValue({ creator_terms_url: CREATOR, subscriber_terms_url: SUBSCRIBER });
    render(<TermsLinks show={['creator']} />);
    await screen.findByRole('link', { name: 'Creator terms' });
    expect(screen.queryByRole('link', { name: 'Subscriber terms' })).toBeNull();
  });

  it('renders nothing when neither URL is set', async () => {
    m.getLegalLinks.mockResolvedValue({ creator_terms_url: null, subscriber_terms_url: null });
    const { container } = render(<TermsLinks show={['creator', 'subscriber']} />);
    await waitFor(() => expect(m.getLegalLinks).toHaveBeenCalledTimes(1));
    await m.getLegalLinks.mock.results[0]?.value;
    await act(async () => {});
    expect(m.getLegalLinks).toHaveBeenCalledTimes(1);
    expect(container.innerHTML).toBe('');
  });

  it('renders no link for a hostile URL', async () => {
    m.getLegalLinks.mockResolvedValue({ creator_terms_url: 'javascript:alert(1)', subscriber_terms_url: null });
    const { container } = render(<TermsLinks show={['creator', 'subscriber']} />);
    await waitFor(() => expect(m.getLegalLinks).toHaveBeenCalledTimes(1));
    await m.getLegalLinks.mock.results[0]?.value;
    await act(async () => {});
    expect(m.getLegalLinks).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('link')).toBeNull();
    expect(container.innerHTML).toBe('');
  });

  it('renders nothing when the request fails', async () => {
    m.getLegalLinks.mockRejectedValue(new api.CreatorApiError(404, 'HTTP 404'));
    const { container } = render(<TermsLinks show={['creator', 'subscriber']} />);
    await waitFor(() => expect(m.getLegalLinks).toHaveBeenCalledTimes(1));
    await (m.getLegalLinks.mock.results[0]?.value as Promise<unknown>).catch(() => undefined);
    await act(async () => {});
    expect(m.getLegalLinks).toHaveBeenCalledTimes(1);
    expect(container.innerHTML).toBe('');
  });
});

describe('safeTermsUrl', () => {
  it('safeTermsUrl rejects non-http input', () => {
    for (const bad of ['javascript:alert(1)', 'data:text/html,x', '  ', '', null, undefined, 42, 'not a url']) {
      expect(safeTermsUrl(bad)).toBeNull();
    }
    expect(safeTermsUrl(' https://steegler.com/t.html ')).toBe('https://steegler.com/t.html');
  });
});

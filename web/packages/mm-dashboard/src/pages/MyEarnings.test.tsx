import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, getMyEarnings: vi.fn(), getLegalLinks: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { MyEarnings } from './MyEarnings';

const m = vi.mocked(api);

beforeEach(() => {
  vi.clearAllMocks();
  m.getMyEarnings.mockResolvedValue({ donations_total_cents: 0, donations_count: 0, subscribers_active: 0, mrr_cents: 0 });
  m.getLegalLinks.mockResolvedValue({
    creator_terms_url: 'https://steegler.com/creator-terms.html',
    subscriber_terms_url: 'https://steegler.com/subscriber-terms.html',
  });
});
afterEach(cleanup);

describe('MyEarnings terms link', () => {
  it('links the creator terms', async () => {
    render(<MyEarnings />);
    expect((await screen.findByRole('link', { name: 'Creator terms' })).getAttribute('href'))
      .toBe('https://steegler.com/creator-terms.html');
  });

  it('does not link the subscriber terms', async () => {
    render(<MyEarnings />);
    await screen.findByRole('link', { name: 'Creator terms' });
    expect(screen.queryByRole('link', { name: 'Subscriber terms' })).toBeNull();
  });
});

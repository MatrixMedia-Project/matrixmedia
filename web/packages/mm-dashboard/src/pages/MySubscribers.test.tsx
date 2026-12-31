import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, listMySubscribers: vi.fn(), removeFreeSubscriber: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import type { CreatorSubscriber } from '../api/CreatorApiClient';
import { MySubscribers } from './MySubscribers';

const m = vi.mocked(api);
const sub = (o: Partial<CreatorSubscriber>): CreatorSubscriber => ({
  id: 's1', subscriber_user_id: '@tom:example.org', tier_name: 'Family', tier_level: 3, price_cents: 0,
  currency: 'usd', status: 'active', current_period_end: '2027-01-30T00:00:00Z', created_at: '2026-12-31T00:00:00Z', ...o,
});

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

describe('MySubscribers', () => {
  it('takes somebody out of a free tier, and nobody who pays', async () => {
    m.listMySubscribers.mockResolvedValue([
      sub({}),
      sub({ id: 's2', subscriber_user_id: '@payer:example.org', price_cents: 500 }),
      sub({ id: 's3', subscriber_user_id: '@gone:example.org', status: 'cancelled' }),
    ]);
    m.removeFreeSubscriber.mockResolvedValue(undefined);
    render(<MySubscribers />);
    fireEvent.click(await screen.findByRole('button', { name: 'Take @tom:example.org out' }));
    expect(screen.getAllByRole('button', { name: /^Take @/ })).toHaveLength(1);
    expect(m.removeFreeSubscriber).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Take out' }));
    await waitFor(() => expect(m.listMySubscribers).toHaveBeenCalledTimes(2));
    expect(m.removeFreeSubscriber).toHaveBeenCalledWith('s1');
  });
});

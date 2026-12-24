import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';

vi.mock('../api/AdminApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/AdminApiClient')>();
  return { ...actual, getSubscriptions: vi.fn(), getReconcileRuns: vi.fn() };
});

import * as api from '../api/AdminApiClient';
import type { SubscriptionInfo } from '../types';
import { Subscriptions } from './Subscriptions';

const m = vi.mocked(api);

const subscription = (o: Partial<SubscriptionInfo> = {}): SubscriptionInfo => ({
  id: 's-1',
  subscriber_user_id: '@fan:example.org',
  creator_user_id: '@alice:example.org',
  tier_name: 'Regular',
  tier_level: 2,
  status: 'active',
  price_cents: 500,
  currency: 'USD',
  current_period_end: '2027-01-15T10:00:00Z',
  created_at: '2026-12-15T10:00:00Z',
  ...o,
});

/** The value on the card with this label. */
const kpi = (label: string) => screen.getByText(label).parentElement?.textContent?.replace(label, '');

beforeEach(() => {
  vi.resetAllMocks();
  m.getReconcileRuns.mockResolvedValue([]);
});
afterEach(cleanup);

describe('Subscriptions', () => {
  it('leaves sandbox subscriptions out of the income, and counts what the list shows', async () => {
    m.getSubscriptions.mockResolvedValue([
      subscription(),
      subscription({ id: 's-2', subscriber_user_id: '@tester:example.org', price_cents: 900, is_mock: true }),
    ]);
    render(<Subscriptions />);
    expect(await screen.findByText('@tester:example.org')).toBeDefined();
    expect(kpi('Estimated MRR')).toBe('$5.00');
    expect(kpi('Active Subscriptions')).toBe('2');
  });
});

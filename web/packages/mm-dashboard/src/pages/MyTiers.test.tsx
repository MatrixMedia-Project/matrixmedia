import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return {
    ...actual,
    listMyTiers: vi.fn(),
    adoptPlatformTier: vi.fn(),
    updateMyTierBadge: vi.fn(),
  };
});

import * as api from '../api/CreatorApiClient';
import type { CreatorTier } from '../api/CreatorApiClient';
import { MyTiers } from './MyTiers';

const m = vi.mocked(api);

const own = (o: Partial<CreatorTier> = {}): CreatorTier => ({
  id: 't1',
  creator_user_id: '@me:example.org',
  is_platform_default: false,
  name: 'Gold',
  description: null,
  tier_level: 3,
  price_cents: 999,
  currency: 'usd',
  perks: [],
  badge_url: null,
  active: true,
  ...o,
});

describe('MyTiers badge editor', () => {
  beforeEach(() => vi.clearAllMocks());
  afterEach(cleanup);

  it('previews an existing badge and saves a new URL', async () => {
    m.listMyTiers.mockResolvedValue([own({ badge_url: 'https://x/old.png' })]);
    m.updateMyTierBadge.mockResolvedValue({});
    render(<MyTiers />);
    const img = await screen.findByAltText('Gold badge');
    expect((img as HTMLImageElement).src).toBe('https://x/old.png');
    const input = screen.getByLabelText('Badge URL for Gold') as HTMLInputElement;
    fireEvent.change(input, { target: { value: 'https://x/new.png' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByText('Badge saved.')).toBeTruthy();
    expect(m.updateMyTierBadge).toHaveBeenCalledWith('t1', 'https://x/new.png');
  });

  it('shows no editor for platform default tiers', async () => {
    m.listMyTiers.mockResolvedValue([
      own({ id: 'p1', is_platform_default: true, creator_user_id: null }),
    ]);
    render(<MyTiers />);
    expect(await screen.findByRole('button', { name: 'Adopt' })).toBeTruthy();
    expect(screen.queryByLabelText('Badge URL for Gold')).toBeNull();
  });
});

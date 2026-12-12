import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return {
    ...actual,
    listMyTiers: vi.fn(),
    adoptPlatformTier: vi.fn(),
    updateMyTierBadge: vi.fn(),
    getCreatorProfile: vi.fn(),
    getLegalLinks: vi.fn(),
  };
});

import * as api from '../api/CreatorApiClient';
import type { CreatorProfile, CreatorTier } from '../api/CreatorApiClient';
import { MyTiers, platformFeeLabel } from './MyTiers';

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

const profile = (fee: number): CreatorProfile => ({
  id: 'c1', user_id: '@me:example.org', display_name: 'Me',
  onboarding_complete: true, platform_fee_pct: fee, created_at: '2026-12-01T00:00:00Z',
});

beforeEach(() => {
  vi.clearAllMocks();
  m.getCreatorProfile.mockResolvedValue(profile(0));
  m.getLegalLinks.mockResolvedValue({ creator_terms_url: null, subscriber_terms_url: null });
});
afterEach(cleanup);

describe('MyTiers badge editor', () => {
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

describe('MyTiers fee and terms', () => {
  it('platformFeeLabel formats the stored fraction', () => {
    expect(platformFeeLabel(0)).toBe('No platform fee');
    expect(platformFeeLabel(0.07)).toBe('Platform fee: 7% of each payment');
    expect(platformFeeLabel(0.125)).toBe('Platform fee: 12.5% of each payment');
  });

  it('says there is no platform fee when the fee is 0', async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    render(<MyTiers />);
    expect(await screen.findByText('No platform fee')).toBeTruthy();
  });

  it('shows a configured fee before a tier is adopted', async () => {
    m.listMyTiers.mockResolvedValue([own({ id: 'p1', is_platform_default: true, creator_user_id: null })]);
    m.getCreatorProfile.mockResolvedValue(profile(0.07));
    render(<MyTiers />);
    expect(await screen.findByText('Platform fee: 7% of each payment')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Adopt' })).toBeTruthy();
  });

  it('keeps the tiers when the profile cannot be read', async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    m.getCreatorProfile.mockRejectedValue(new api.CreatorApiError(404, 'Creator profile not found'));
    render(<MyTiers />);
    expect(await screen.findByText('Gold')).toBeTruthy();
    await act(async () => {});
    expect(screen.queryByTestId('platform-fee')).toBeNull();
    expect(screen.queryByText('Creator profile not found')).toBeNull();
  });

  it('links the creator and subscriber terms', async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    m.getLegalLinks.mockResolvedValue({
      creator_terms_url: 'https://steegler.com/creator-terms.html',
      subscriber_terms_url: 'https://steegler.com/subscriber-terms.html',
    });
    render(<MyTiers />);
    expect((await screen.findByRole('link', { name: 'Creator terms' })).getAttribute('href'))
      .toBe('https://steegler.com/creator-terms.html');
    expect(screen.getByRole('link', { name: 'Subscriber terms' })).toBeTruthy();
  });
});

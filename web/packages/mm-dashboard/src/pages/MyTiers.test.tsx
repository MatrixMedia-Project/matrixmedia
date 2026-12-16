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
    uploadMyTierBadgeImage: vi.fn(),
  };
});

import * as api from '../api/CreatorApiClient';
import {
  CreatorApiError,
  BADGE_IMAGE_MAX_BYTES,
  type CreatorProfile,
  type CreatorTier,
} from '../api/CreatorApiClient';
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

  it('states the upload limits and that only uploaded images show in the apps', async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    render(<MyTiers />);
    expect(
      await screen.findByText('PNG, JPEG, WebP or GIF, up to 256 KiB and 512×512 pixels.'),
    ).toBeTruthy();
    expect(screen.getByText('Only images uploaded here show in the apps.')).toBeTruthy();
  });

  it('shows no editor for platform default tiers', async () => {
    m.listMyTiers.mockResolvedValue([
      own({ id: 'p1', is_platform_default: true, creator_user_id: null }),
    ]);
    render(<MyTiers />);
    expect(await screen.findByRole('button', { name: 'Adopt' })).toBeTruthy();
    expect(screen.queryByLabelText('Badge URL for Gold')).toBeNull();
  });

  const chooseFile = (file: File) =>
    fireEvent.change(screen.getByLabelText('Badge image for Gold'), { target: { files: [file] } });
  const png = () => new File([new Uint8Array([0x89, 0x50])], 'b.png', { type: 'image/png' });

  it('uploads a chosen image and shows the new badge', async () => {
    const url = 'https://mm.example/_mm/client/v1/media/badges/ab.png';
    m.listMyTiers.mockResolvedValueOnce([own()]).mockResolvedValueOnce([own({ badge_url: url })]);
    m.uploadMyTierBadgeImage.mockResolvedValue({ badge_url: url });
    render(<MyTiers />);
    await screen.findByLabelText('Badge image for Gold');
    const file = png();
    chooseFile(file);
    expect(await screen.findByText('Badge image uploaded.')).toBeTruthy();
    expect(m.uploadMyTierBadgeImage).toHaveBeenCalledWith('t1', file);
    const img = await screen.findByAltText('Gold badge');
    expect((img as HTMLImageElement).src).toBe(url);
  });

  it('refuses an image over 256 KiB without uploading', async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    render(<MyTiers />);
    await screen.findByLabelText('Badge image for Gold');
    expect(BADGE_IMAGE_MAX_BYTES).toBe(262_144);
    chooseFile(new File([new Uint8Array(262_145)], 'big.png', { type: 'image/png' }));
    expect(await screen.findByText('The image is larger than 256 KiB.')).toBeTruthy();
    expect(m.uploadMyTierBadgeImage).not.toHaveBeenCalled();
  });

  it("shows the server's message when the upload is refused", async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    m.uploadMyTierBadgeImage.mockRejectedValue(
      new CreatorApiError(400, 'The badge image must be a PNG, JPEG, WebP or GIF file.', 'MM_INVALID_REQUEST'),
    );
    render(<MyTiers />);
    await screen.findByLabelText('Badge image for Gold');
    chooseFile(png());
    expect(
      await screen.findByText('The badge image must be a PNG, JPEG, WebP or GIF file.'),
    ).toBeTruthy();
  });

  it("shows the server's message when a badge URL is refused", async () => {
    m.listMyTiers.mockResolvedValue([own()]);
    m.updateMyTierBadge.mockRejectedValue(
      new CreatorApiError(
        400,
        'badge_url must be an https:// URL, or empty to clear the badge',
        'MM_INVALID_REQUEST',
      ),
    );
    render(<MyTiers />);
    const input = await screen.findByLabelText('Badge URL for Gold');
    fireEvent.change(input, { target: { value: 'http://x/a.png' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(
      await screen.findByText('badge_url must be an https:// URL, or empty to clear the badge'),
    ).toBeTruthy();
  });
});

describe('MyTiers fee and terms', () => {
  it('platformFeeLabel formats the stored fraction', () => {
    expect(platformFeeLabel(0)).toBe('No platform fee');
    expect(platformFeeLabel(0.07)).toBe('Platform fee: 7%');
    expect(platformFeeLabel(0.125)).toBe('Platform fee: 12.5%');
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
    expect(await screen.findByText('Platform fee: 7%')).toBeTruthy();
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

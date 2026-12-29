import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor } from '@testing-library/react';
import { TipButton } from './TipButton';
import { viewerApi } from '../api/ViewerApiClient';
import { mapStreamInfo, type StreamResponseWire } from '../types';

vi.mock('../api/ViewerApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/ViewerApiClient')>();
  return {
    ...actual,
    viewerApi: {
      createDonation: vi.fn(),
      getLightningRate: vi.fn(async () => ({ sats_per_usd: 2037, as_of: '', valid_secs: 600 })),
    },
  };
});

const wire: StreamResponseWire = {
  id: 's1',
  room_id: 7,
  host_user_id: '@host:example.org',
  media_type: 'video',
  status: 'active',
  participant_count: 1,
  started_at: '2026-12-11T10:00:00Z',
};

function openTip(allowLightning?: boolean) {
  render(<TipButton streamId="s1" allowLightning={allowLightning} />);
  fireEvent.click(screen.getByRole('button', { name: 'Tip the host' }));
}

describe("the host's \"Allow Lightning tips\" switch", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('is read from the stream, and an older server that omits it means allowed', () => {
    expect(mapStreamInfo({ ...wire, allow_lightning_tips: false }).allowLightningTips).toBe(false);
    expect(mapStreamInfo(wire).allowLightningTips).toBe(true);
  });

  it('leaves Lightning offered and preselected when the host allows it', async () => {
    openTip();
    expect(await screen.findByText('$5.00 = 10,185 sats')).toBeTruthy();
    expect(screen.getByRole<HTMLInputElement>('radio', { name: /Lightning/ }).checked).toBe(true);
  });

  it('offers card only, and sends a card tip, when the host turned it off', async () => {
    vi.mocked(viewerApi.createDonation).mockResolvedValue({
      donation_id: 'd1',
      checkout_url: 'https://checkout.stripe.com/c/pay/cs_test',
      tier: 'small',
      pin_duration_secs: 0,
    });
    vi.spyOn(window, 'open').mockReturnValue(null);
    vi.mocked(viewerApi.getLightningRate).mockClear();
    openTip(false);

    expect(viewerApi.getLightningRate).not.toHaveBeenCalled();
    expect(screen.queryByRole('radio', { name: /Lightning/ })).toBeNull();
    expect(screen.getByRole<HTMLInputElement>('radio', { name: /Card/ }).checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));

    await waitFor(() =>
      expect(viewerApi.createDonation).toHaveBeenCalledWith(
        expect.objectContaining({ payment_provider: 'stripe' }),
      ),
    );
  });
});

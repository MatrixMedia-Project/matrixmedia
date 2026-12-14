import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { render, screen, cleanup, fireEvent } from '@testing-library/react';
import { TipModal } from './TipModal';
import { ApiError } from '../api/ViewerApiClient';

const api = vi.hoisted(() => ({
  createDonation: vi.fn(),
  submitLightningProof: vi.fn(),
  // The server has no payment-status route any more; the fake keeps one so a
  // regression that polls for it shows up as a call.
  pollLightningPayment: vi.fn(),
}));

vi.mock('../api/ViewerApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/ViewerApiClient')>();
  return { ...actual, viewerApi: api };
});

const invoice = {
  bolt11: 'lntb75u1pexample',
  payment_hash: 'ab'.repeat(32),
};

function submitTip() {
  render(<TipModal streamId="s1" onClose={() => {}} />);
  fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
}

describe('the Lightning tip flow', () => {
  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    Object.values(api).forEach((fn) => fn.mockReset());
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    delete window.webln;
  });

  it('does_not_poll_payment_status_without_webln', async () => {
    api.createDonation.mockResolvedValue({
      donation_id: 'd1',
      checkout_url: invoice.bolt11,
      invoice,
      tier: 'small',
      pin_duration_secs: 0,
    });
    delete window.webln;
    submitTip();

    await screen.findByText('Pay with Lightning');
    await vi.advanceTimersByTimeAsync(10_000);

    expect(api.createDonation).toHaveBeenCalledWith(
      expect.objectContaining({ payment_provider: 'lightning' }),
    );
    expect(api.pollLightningPayment).not.toHaveBeenCalled();
    expect(screen.getByPlaceholderText('64-character hex preimage')).toBeTruthy();
  });

  it('settles through WebLN with the wallet preimage', async () => {
    api.createDonation.mockResolvedValue({
      donation_id: 'd1',
      checkout_url: invoice.bolt11,
      invoice,
      tier: 'small',
      pin_duration_secs: 0,
    });
    api.submitLightningProof.mockResolvedValue({});
    window.webln = {
      enable: vi.fn().mockResolvedValue(undefined),
      sendPayment: vi.fn().mockResolvedValue({ preimage: 'cd'.repeat(32) }),
    };
    submitTip();

    await screen.findByText(/Tip sent/);
    expect(api.submitLightningProof).toHaveBeenCalledWith('d1', 'cd'.repeat(32));
    expect(api.pollLightningPayment).not.toHaveBeenCalled();
  });

  it("shows the server's message when the host cannot receive Lightning", async () => {
    const refusal =
      "This creator can't receive Lightning payments yet: they haven't added a Lightning Address.";
    api.createDonation.mockRejectedValue(new ApiError(refusal, 412));
    submitTip();

    expect(await screen.findByText(refusal)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeTruthy();
  });
});

import { describe, it, expect, afterEach, beforeEach, vi } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor } from '@testing-library/react';
import { TipModal } from './TipModal';
import { ApiError } from '../api/ViewerApiClient';

const api = vi.hoisted(() => ({
  createDonation: vi.fn(),
  getLightningRate: vi.fn(),
  submitLightningProof: vi.fn(),
  // The server has no payment-status route any more; the fake keeps one so a
  // regression that polls for it shows up as a call.
  pollLightningPayment: vi.fn(),
}));

vi.mock('../api/ViewerApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/ViewerApiClient')>();
  return { ...actual, viewerApi: api };
});

/** $5.00, the preselected amount, at this rate is 10,185 sats. */
const rate = { sats_per_usd: 2037, as_of: '2026-12-28T19:50:00Z', valid_secs: 600 };

const invoice = {
  bolt11: 'lntb101850n1pexample',
  payment_hash: 'ab'.repeat(32),
  amount_sats: 10185,
};

/** The server's answer to a Lightning tip, with `changed` in its invoice. */
function answer(changed: Partial<typeof invoice> = {}) {
  return {
    donation_id: 'd1',
    checkout_url: invoice.bolt11,
    invoice: { ...invoice, ...changed },
    tier: 'small',
    pin_duration_secs: 0,
  };
}

const rateUnknown = () => new ApiError('no rate', 503, { code: 'MM_RATE_UNAVAILABLE' });

const continueButton = () => screen.getByRole<HTMLButtonElement>('button', { name: 'Continue' });

function open() {
  render(<TipModal streamId="s1" onClose={() => {}} />);
}

async function submitTip() {
  open();
  await waitFor(() => expect(continueButton().disabled).toBe(false));
  fireEvent.click(continueButton());
}

describe('the Lightning tip flow', () => {
  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    Object.values(api).forEach((fn) => fn.mockReset());
    api.getLightningRate.mockResolvedValue(rate);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    delete window.webln;
  });

  it('does_not_poll_payment_status_without_webln', async () => {
    api.createDonation.mockResolvedValue(answer());
    delete window.webln;
    await submitTip();

    await screen.findByText('Pay with Lightning');
    await vi.advanceTimersByTimeAsync(10_000);

    expect(api.createDonation).toHaveBeenCalledWith(
      expect.objectContaining({ payment_provider: 'lightning' }),
    );
    expect(api.pollLightningPayment).not.toHaveBeenCalled();
    expect(screen.getByPlaceholderText('64-character hex preimage')).toBeTruthy();
  });

  it('settles through WebLN with the wallet preimage', async () => {
    api.createDonation.mockResolvedValue(answer());
    api.submitLightningProof.mockResolvedValue({});
    window.webln = {
      enable: vi.fn().mockResolvedValue(undefined),
      sendPayment: vi.fn().mockResolvedValue({ preimage: 'cd'.repeat(32) }),
    };
    await submitTip();

    await screen.findByText(/Tip sent/);
    expect(api.submitLightningProof).toHaveBeenCalledWith('d1', 'cd'.repeat(32));
    expect(api.pollLightningPayment).not.toHaveBeenCalled();
  });

  it("shows the server's message when the host cannot receive Lightning", async () => {
    const refusal =
      "This creator can't receive Lightning payments yet: they haven't added a Lightning Address.";
    api.createDonation.mockRejectedValue(new ApiError(refusal, 412));
    await submitTip();

    expect(await screen.findByText(refusal)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeTruthy();
  });

  it('shows the sats and sends the same number', async () => {
    api.createDonation.mockResolvedValue(answer());
    open();
    expect(await screen.findByText('$5.00 = 10,185 sats')).toBeTruthy();
    fireEvent.click(screen.getByRole('radio', { name: '$1.00' }));
    expect(screen.getByText('$1.00 = 2,037 sats')).toBeTruthy();
    fireEvent.click(screen.getByRole('radio', { name: '$5.00' }));
    fireEvent.click(continueButton());

    expect(await screen.findByText('This invoice asks for 10,185 sats ($5.00).')).toBeTruthy();
    expect(api.createDonation).toHaveBeenCalledWith(
      expect.objectContaining({
        amount_cents: 500,
        amount_sats: 10185,
        payment_provider: 'lightning',
      }),
    );
  });

  it.each([
    ['asks for more', { bolt11: 'lntb101860n1pexample' }],
    ['asks for the sats of an old server', { bolt11: 'lntb75u1pexample', amount_sats: undefined }],
    ['names no amount', { bolt11: 'lntb1pexample' }],
  ])('neither shows nor pays an invoice that %s', async (_, changed) => {
    api.createDonation.mockResolvedValue(answer(changed));
    window.webln = { enable: vi.fn().mockResolvedValue(undefined), sendPayment: vi.fn() };
    await submitTip();

    expect(await screen.findByText(/asks for another number of sats/)).toBeTruthy();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(window.webln.enable).not.toHaveBeenCalled();
    expect(screen.queryByText('Pay with Lightning')).toBeNull();
  });

  it('takes the invoice of a test account, which no wallet can read', async () => {
    api.createDonation.mockResolvedValue({
      ...answer({ bolt11: 'lnmock1sandbox500s10185h0123456789abcdefpp' }),
      is_mock: true,
    });
    await submitTip();
    expect(await screen.findByText('This invoice asks for 10,185 sats ($5.00).')).toBeTruthy();
  });

  it('shows the new number when the rate has changed, and waits for another click', async () => {
    api.createDonation.mockRejectedValueOnce(
      new ApiError('moved', 409, { code: 'MM_RATE_CHANGED', satsPerUsd: 2200 }),
    );
    api.createDonation.mockResolvedValueOnce(answer({ bolt11: 'lntb110u1pexample' }));
    await submitTip();

    expect(await screen.findByText('$5.00 = 11,000 sats')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toMatch(/rate has changed/i);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(api.createDonation).toHaveBeenCalledTimes(1);

    fireEvent.click(continueButton());
    expect(await screen.findByText('This invoice asks for 11,000 sats ($5.00).')).toBeTruthy();
    expect(api.createDonation).toHaveBeenLastCalledWith(
      expect.objectContaining({ amount_cents: 500, amount_sats: 11000 }),
    );
  });

  it('leaves the card when the price is not known', async () => {
    api.getLightningRate.mockRejectedValue(rateUnknown());
    api.createDonation.mockResolvedValue({
      ...answer(),
      invoice: undefined,
      checkout_url: 'https://checkout.stripe.com/c/pay/cs_test',
    });
    vi.spyOn(window, 'open').mockReturnValue(null);
    open();

    expect(await screen.findByText(/price for Lightning is not known at the moment/)).toBeTruthy();
    expect(screen.queryByText(/ sats$/)).toBeNull();
    expect(continueButton().disabled).toBe(true);
    fireEvent.click(screen.getByRole('radio', { name: /Card/ }));
    expect(screen.queryByText(/price for Lightning/)).toBeNull();
    fireEvent.click(continueButton());

    await screen.findByText('Complete on Stripe');
    const sent = api.createDonation.mock.calls[0]?.[0] as Record<string, unknown>;
    expect(sent.payment_provider).toBe('stripe');
    expect(sent.amount_sats).toBeUndefined();
  });

  it('says so when the price is lost between the two requests', async () => {
    api.createDonation.mockRejectedValue(rateUnknown());
    await submitTip();
    expect(await screen.findByText(/price for Lightning is not known at the moment/)).toBeTruthy();
    expect(continueButton().disabled).toBe(true);
  });

  describe('with a server that does not know the rate route', () => {
    beforeEach(() => {
      api.getLightningRate.mockResolvedValue(null);
    });

    it('shows no sats before the invoice, and then what it asks for', async () => {
      api.createDonation.mockResolvedValue(
        answer({ bolt11: 'lntb75u1pexample', amount_sats: undefined }),
      );
      open();
      await waitFor(() => expect(continueButton().disabled).toBe(false));
      expect(screen.queryByText(/ sats$/)).toBeNull();
      fireEvent.click(continueButton());

      expect(await screen.findByText('This invoice asks for 7,500 sats ($5.00).')).toBeTruthy();
      expect(api.createDonation.mock.calls[0]?.[0]).not.toHaveProperty('amount_sats');
    });

    it('takes no other invoice', async () => {
      api.createDonation.mockResolvedValue(answer());
      await submitTip();
      expect(await screen.findByText(/asks for another number of sats/)).toBeTruthy();
    });
  });
});

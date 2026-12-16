import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, connectStripe: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import type { CreatorStripeStatus } from '../api/CreatorApiClient';
import { StripeConnectCard } from './StripeConnectCard';

const m = vi.mocked(api);

const status = (over: Partial<CreatorStripeStatus> = {}): CreatorStripeStatus => ({
  connected: true,
  mode: 'direct',
  charges_enabled: true,
  tax_collection_active: false,
  reconnect_pending: false,
  disconnected: false,
  ...over,
});

beforeEach(() => vi.clearAllMocks());
afterEach(cleanup);

describe('StripeConnectCard', () => {
  it('shows_reconnect_for_destination_on_direct_server', () => {
    render(<StripeConnectCard stripe={status({ mode: 'destination' })} serverMode="direct" />);
    expect(screen.getByText('Payments')).toBeTruthy();
    expect(screen.getByText("Payments pass through this server's Stripe account.")).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Reconnect Stripe' })).toBeTruthy();
  });

  it('shows the direct line and no button for a direct creator', () => {
    render(<StripeConnectCard stripe={status()} serverMode="direct" />);
    expect(screen.getByText('Payments go straight to your Stripe account.')).toBeTruthy();
    expect(screen.queryByRole('button')).toBeNull();
    expect(screen.getByText(/If you disconnect MatrixMedia in your Stripe dashboard/)).toBeTruthy();
  });

  it('shows Connect Stripe when not connected, including after a disconnect', () => {
    render(
      <StripeConnectCard
        stripe={status({ connected: false, mode: null, disconnected: true })}
        serverMode="direct"
      />,
    );
    expect(screen.getByRole('button', { name: 'Connect Stripe' })).toBeTruthy();
    expect(screen.queryByText(/If you disconnect MatrixMedia/)).toBeNull();
  });

  it('after connecting, shows Continue to Stripe with the returned URL and opens no window', async () => {
    m.connectStripe.mockResolvedValue({ onboarding_url: 'https://connect.stripe.com/setup/x' });
    const open = vi.spyOn(window, 'open').mockReturnValue(null);
    render(
      <StripeConnectCard
        stripe={status({ connected: false, mode: null })}
        serverMode="direct"
      />,
    );
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Connect Stripe' }));
    });
    expect(m.connectStripe).toHaveBeenCalledWith(false);
    const link = screen.getByRole('link', { name: 'Continue to Stripe' });
    expect(link.getAttribute('href')).toBe('https://connect.stripe.com/setup/x');
    expect(link.getAttribute('target')).toBe('_blank');
    expect(link.getAttribute('rel')).toBe('noopener noreferrer');
    // The link replaces the button, so a second click cannot start another account.
    expect(screen.queryByRole('button')).toBeNull();
    expect(open).not.toHaveBeenCalled();
    open.mockRestore();
  });

  it('reconnect passes reconnect=true', async () => {
    m.connectStripe.mockResolvedValue({ onboarding_url: 'https://connect.stripe.com/setup/y' });
    render(<StripeConnectCard stripe={status({ mode: 'destination' })} serverMode="direct" />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reconnect Stripe' }));
    });
    expect(m.connectStripe).toHaveBeenCalledWith(true);
    expect(
      screen.getByRole('link', { name: 'Continue to Stripe' }).getAttribute('href'),
    ).toBe('https://connect.stripe.com/setup/y');
  });

  it('keeps the button disabled while the onboard call runs', async () => {
    let finish: (v: { onboarding_url: string }) => void = () => {};
    m.connectStripe.mockReturnValue(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    render(
      <StripeConnectCard stripe={status({ connected: false, mode: null })} serverMode="direct" />,
    );
    const button = screen.getByRole('button', { name: 'Connect Stripe' });
    await act(async () => {
      fireEvent.click(button);
    });
    expect((button as HTMLButtonElement).disabled).toBe(true);
    await act(async () => {
      fireEvent.click(button);
    });
    expect(m.connectStripe).toHaveBeenCalledTimes(1);
    await act(async () => {
      finish({ onboarding_url: 'https://connect.stripe.com/setup/z' });
    });
    expect(screen.getByRole('link', { name: 'Continue to Stripe' })).toBeTruthy();
  });

  it('with a reconnect pending, Finish Stripe setup links the pending account', async () => {
    m.connectStripe.mockResolvedValue({ onboarding_url: 'https://connect.stripe.com/setup/p' });
    render(
      <StripeConnectCard
        stripe={status({ mode: 'destination', reconnect_pending: true })}
        serverMode="direct"
      />,
    );
    expect(screen.queryByRole('button', { name: 'Reconnect Stripe' })).toBeNull();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Finish Stripe setup' }));
    });
    expect(m.connectStripe).toHaveBeenCalledWith(false);
  });

  it('when Stripe has not enabled payments, says so and offers Finish Stripe setup', async () => {
    m.connectStripe.mockResolvedValue({ onboarding_url: 'https://connect.stripe.com/setup/f' });
    render(
      <StripeConnectCard
        stripe={status({ mode: 'destination', charges_enabled: false })}
        serverMode="direct"
      />,
    );
    expect(screen.getByText("Stripe hasn't enabled payments on your account yet.")).toBeTruthy();
    // Finish wins over Reconnect: one button only.
    expect(screen.getAllByRole('button')).toHaveLength(1);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Finish Stripe setup' }));
    });
    expect(m.connectStripe).toHaveBeenCalledWith(false);
  });

  it('a disconnected creator with a pending account finishes that one', () => {
    render(
      <StripeConnectCard
        stripe={status({ connected: false, mode: null, disconnected: true, reconnect_pending: true })}
        serverMode="direct"
      />,
    );
    expect(screen.getAllByRole('button').map((b) => b.textContent)).toEqual([
      'Finish Stripe setup',
    ]);
    expect(screen.queryByText("Stripe hasn't enabled payments on your account yet.")).toBeNull();
  });

  it('shows an error when onboarding fails', async () => {
    m.connectStripe.mockRejectedValue(new Error('boom'));
    render(
      <StripeConnectCard stripe={status({ connected: false, mode: null })} serverMode="direct" />,
    );
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Connect Stripe' }));
    });
    expect(screen.getByText('boom')).toBeTruthy();
  });

  it('shows_pending_text', () => {
    render(
      <StripeConnectCard
        stripe={status({ mode: 'destination', reconnect_pending: true })}
        serverMode="direct"
      />,
    );
    expect(
      screen.getByText('Finish setting up your new Stripe account to switch over.'),
    ).toBeTruthy();
  });

  it('shows_tax_line', () => {
    const { rerender } = render(
      <StripeConnectCard stripe={status({ tax_collection_active: true })} serverMode="direct" />,
    );
    expect(screen.getByText('Tax at checkout: on (from your Stripe Tax settings)')).toBeTruthy();
    rerender(<StripeConnectCard stripe={status()} serverMode="direct" />);
    expect(screen.getByText('Tax at checkout: off')).toBeTruthy();
  });
});

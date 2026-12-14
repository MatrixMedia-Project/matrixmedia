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

  it('connect_calls_onboard_and_opens_url', async () => {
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
    expect(open).toHaveBeenCalledWith(
      'https://connect.stripe.com/setup/x',
      '_blank',
      'noopener,noreferrer',
    );
    open.mockRestore();
  });

  it('reconnect passes reconnect=true', async () => {
    m.connectStripe.mockResolvedValue({ onboarding_url: 'https://connect.stripe.com/setup/y' });
    const open = vi.spyOn(window, 'open').mockReturnValue(null);
    render(<StripeConnectCard stripe={status({ mode: 'destination' })} serverMode="direct" />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Reconnect Stripe' }));
    });
    expect(m.connectStripe).toHaveBeenCalledWith(true);
    open.mockRestore();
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

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return {
    ...actual,
    getMyOverlayToken: vi.fn(),
    createMyOverlayToken: vi.fn(),
    rotateMyOverlayToken: vi.fn(),
    revokeMyOverlayToken: vi.fn(),
    putMyOverlayConfig: vi.fn(),
    sendMyOverlayTestAlert: vi.fn(),
  };
});

import * as api from '../api/CreatorApiClient';
import type { OverlayTokenView } from '../api/CreatorApiClient';
import { MyOverlay } from './MyOverlay';

const m = vi.mocked(api);

const active = (o: Partial<OverlayTokenView> = {}): OverlayTokenView => ({
  has_token: true,
  masked_token: 'mm_overlay_0123abcd…',
  room_id: null,
  kinds: ['tip', 'subscription', 'test'],
  settings: {},
  created_at: '2026-12-01T00:00:00Z',
  last_used_at: null,
  revoked: false,
  ...o,
});

describe('MyOverlay', () => {
  beforeEach(() => vi.clearAllMocks());
  afterEach(cleanup);

  it('offers create when the creator has no token, and reveals the URL once', async () => {
    m.getMyOverlayToken.mockResolvedValue({ ...active(), has_token: false, masked_token: null });
    m.createMyOverlayToken.mockResolvedValue({
      ...active(),
      token: 'mm_overlay_secret',
      overlay_path: '/overlay/mm_overlay_secret',
    });
    render(<MyOverlay />);
    const btn = await screen.findByRole('button', { name: /Create overlay URL/ });
    fireEvent.click(btn);
    const input = (await screen.findByLabelText('Overlay URL')) as HTMLInputElement;
    expect(input.value).toContain('/_mm/viewer/overlay/mm_overlay_secret');
  });

  it('sends a test alert and saves settings on an active token', async () => {
    m.getMyOverlayToken.mockResolvedValue(active());
    m.sendMyOverlayTestAlert.mockResolvedValue({ queued: true, event_id: 3 });
    m.putMyOverlayConfig.mockResolvedValue(active({ settings: { min_amount_cents: 250 } }));
    render(<MyOverlay />);
    fireEvent.click(await screen.findByRole('button', { name: /Send test alert/ }));
    expect(await screen.findByText(/Test alert sent/)).toBeTruthy();
    expect(m.sendMyOverlayTestAlert).toHaveBeenCalledOnce();

    const min = screen.getByLabelText(/Minimum tip/) as HTMLInputElement;
    fireEvent.change(min, { target: { value: '250' } });
    fireEvent.click(screen.getByRole('button', { name: /Save settings/ }));
    expect(await screen.findByText(/settings saved/)).toBeTruthy();
    expect(m.putMyOverlayConfig).toHaveBeenCalledWith(
      expect.objectContaining({
        kinds: ['tip', 'subscription', 'test'],
        settings: expect.objectContaining({ min_amount_cents: 250 }),
      }),
    );
  });

  it('never shows a full token for an existing token (masked only)', async () => {
    m.getMyOverlayToken.mockResolvedValue(active());
    render(<MyOverlay />);
    expect(await screen.findByText(/mm_overlay_0123abcd…/)).toBeTruthy();
    expect(screen.queryByLabelText('Overlay URL')).toBeNull();
  });
});

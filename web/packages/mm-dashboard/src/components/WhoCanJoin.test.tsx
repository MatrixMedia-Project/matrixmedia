import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, setTierNeedsApproval: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { CreatorApiError, type CreatorTier } from '../api/CreatorApiClient';
import { WhoCanJoin } from './WhoCanJoin';

const m = vi.mocked(api);
const changed = vi.fn(async () => {});
const tier = (o: Partial<CreatorTier> = {}): CreatorTier => ({
  id: 't1', creator_user_id: '@me:example.org', is_platform_default: false, name: 'Family', description: null,
  tier_level: 3, price_cents: 0, currency: 'usd', perks: [], badge_url: null, active: true, ...o,
});

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

describe('WhoCanJoin', () => {
  it.each([
    [false, 'Anybody', 'Let people in myself', true],
    [true, 'People I let in', 'Open to anybody', false],
  ])('changes it after a question (%s)', async (now, says, confirm, then) => {
    m.setTierNeedsApproval.mockResolvedValue({});
    render(<WhoCanJoin tier={tier({ needs_approval: now })} onChanged={changed} />);
    expect(screen.getByText(says)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Change who can join Family' }));
    expect(m.setTierNeedsApproval).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: confirm }));
    await waitFor(() => expect(changed).toHaveBeenCalled());
    expect(m.setTierNeedsApproval).toHaveBeenCalledWith('t1', then);
  });

  it('says why the server refused', async () => {
    m.setTierNeedsApproval.mockRejectedValue(new CreatorApiError(400, '“Gold” is above it', 'MM_INVALID_REQUEST', true));
    render(<WhoCanJoin tier={tier()} onChanged={changed} />);
    fireEvent.click(screen.getByRole('button', { name: 'Change who can join Family' }));
    fireEvent.click(screen.getByRole('button', { name: 'Let people in myself' }));
    expect((await screen.findByRole('alert')).textContent).toContain('“Gold” is above it');
    expect(changed).not.toHaveBeenCalled();
  });

  it('has nothing to change for a tier that costs money, or for an example', () => {
    render(<WhoCanJoin tier={tier({ price_cents: 500 })} onChanged={changed} />);
    expect(screen.getByText('Whoever pays')).toBeTruthy();
    render(<WhoCanJoin tier={tier({ is_platform_default: true })} onChanged={changed} />);
    expect(screen.queryByRole('button')).toBeNull();
  });
});

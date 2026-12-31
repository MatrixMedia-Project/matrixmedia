import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, createFreeTier: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { CreatorApiError, type CreatorTier } from '../api/CreatorApiClient';
import { NewFreeTier } from './NewFreeTier';

const m = vi.mocked(api);
const added = vi.fn(async () => {});

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

const tier = (tier_level: number, is_platform_default = false): CreatorTier => ({
  id: `t${tier_level}`, creator_user_id: '@me:example.org', is_platform_default, name: 'T', description: null,
  tier_level, price_cents: 500, currency: 'usd', perks: [], badge_url: null, active: true,
});
const type = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } });
const add = () => fireEvent.click(screen.getByRole('button', { name: 'Add free tier' }));
const levels = () => [...(screen.getByLabelText('Level') as HTMLSelectElement).options].map((o) => o.value);

describe('NewFreeTier', () => {
  it('adds a tier at the lowest level that has none', async () => {
    m.createFreeTier.mockResolvedValue({});
    render(<NewFreeTier tiers={[tier(1), tier(2, true), tier(3)]} onAdded={added} />);
    expect(levels()).toEqual(['2', '4', '5']);
    type('Name', ' Night watch ');
    type('What it is for', 'For everybody who asks');
    add();
    await waitFor(() => expect(screen.getByText(/Added “Night watch”/)).toBeTruthy());
    expect(m.createFreeTier).toHaveBeenCalledWith({ level: 2, name: 'Night watch', description: 'For everybody who asks', needsApproval: false });
    expect(added).toHaveBeenCalledTimes(1);
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).toBe('');
  });

  it('takes the level that was chosen, and no tier without a name', async () => {
    m.createFreeTier.mockResolvedValue({});
    render(<NewFreeTier tiers={[]} onAdded={added} />);
    type('Name', '   ');
    expect((screen.getByRole('button', { name: 'Add free tier' }) as HTMLButtonElement).disabled).toBe(true);
    type('Name', 'Friends');
    type('Level', '4');
    add();
    await waitFor(() => expect(m.createFreeTier).toHaveBeenCalledWith({ level: 4, name: 'Friends', description: '', needsApproval: false }));
  });

  it('says why the server refused, and keeps what was typed', async () => {
    m.createFreeTier.mockRejectedValue(new CreatorApiError(409, 'This level has a tier already', 'MM_TIER_LIMIT_REACHED', true));
    render(<NewFreeTier tiers={[]} onAdded={added} />);
    type('Name', 'Friends');
    add();
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('This level has a tier already'));
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).toBe('Friends');
    expect(added).not.toHaveBeenCalled();
  });

  const closed = (level: number): CreatorTier => ({ ...tier(level), name: `Closed ${level}`, price_cents: 0, needs_approval: true });
  const letIn = () => fireEvent.click(screen.getByLabelText(/People I let in/));

  it('puts a tier people are let into above all others, and an open one below it', async () => {
    m.createFreeTier.mockResolvedValue({});
    render(<NewFreeTier tiers={[tier(2), closed(4)]} onAdded={added} />);
    expect(levels()).toEqual(['1', '3']);
    letIn();
    expect(levels()).toEqual(['3', '5']);
    expect(screen.getByText('Whoever has it gets “T” for nothing, too.')).toBeTruthy();
    type('Name', 'Family');
    add();
    await waitFor(() =>
      expect(m.createFreeTier).toHaveBeenCalledWith({ level: 5, name: 'Family', description: '', needsApproval: true }),
    );
    expect(screen.getByText('Added “Family”. Whoever wants in asks you, on this page.')).toBeTruthy();
  });

  it('says why no level is left', () => {
    render(<NewFreeTier tiers={[closed(1), tier(5)]} onAdded={added} />);
    expect(screen.getByText(/No level is left below the tiers you let people into/)).toBeTruthy();
    letIn();
    expect(screen.getByText(/No level is left above your other tiers/)).toBeTruthy();
    type('Name', 'Family');
    expect((screen.getByRole('button', { name: 'Add free tier' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('has nothing to add when every level has a tier', () => {
    render(<NewFreeTier tiers={[1, 2, 3, 4, 5].map((l) => tier(l))} onAdded={added} />);
    expect(screen.getByText('All five levels have a tier.')).toBeTruthy();
    expect(screen.queryByRole('button')).toBeNull();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';

vi.mock('../api/AdminApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/AdminApiClient')>();
  return { ...actual, listCreators: vi.fn(), listMockUsers: vi.fn() };
});

import * as api from '../api/AdminApiClient';
import type { CreatorProfile } from '../types';
import { Creators } from './Creators';

const m = vi.mocked(api);

const creator = (
  user_id: string,
  platform_fee_pct: number,
  stripe_connect_mode: CreatorProfile['stripe_connect_mode'] = null,
): CreatorProfile => ({
  user_id,
  stripe_account_id: null,
  stripe_connect_mode,
  onboarding_complete: true,
  platform_fee_pct,
  display_name: user_id,
  created_at: '2026-12-01T00:00:00Z',
});

/** The Fee cell is the sixth column of the creator's row. */
async function feeCell(userId: string): Promise<string | null> {
  const id = await screen.findByTitle(userId);
  const row = id.closest('tr') as HTMLElement;
  const cell = row.querySelectorAll('td')[5];
  if (!cell) throw new Error(`no Fee cell in the row for ${userId}`);
  return cell.textContent;
}

beforeEach(() => {
  m.listMockUsers.mockResolvedValue([]);
});
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe('Creators: platform fee column', () => {
  it('shows the stored fraction as a percent', async () => {
    m.listCreators.mockResolvedValue([
      creator('@free:example.org', 0),
      creator('@ten:example.org', 0.1),
      creator('@odd:example.org', 0.125),
      // 0.07 * 100 is 7.000000000000001 in floating point.
      creator('@float:example.org', 0.07),
    ]);
    render(<Creators />);

    expect(await feeCell('@free:example.org')).toBe('0%');
    expect(await feeCell('@ten:example.org')).toBe('10%');
    expect(await feeCell('@odd:example.org')).toBe('12.5%');
    expect(await feeCell('@float:example.org')).toBe('7%');
  });
});

describe('Creators: payments mode column', () => {
  it('shows_payments_mode_column', async () => {
    m.listCreators.mockResolvedValue([
      creator('@d:example.org', 0, 'direct'),
      creator('@x:example.org', 0, 'destination'),
      creator('@n:example.org', 0, null),
    ]);
    render(<Creators />);

    expect(await screen.findByText('Payments mode')).toBeTruthy();
    const modeOf = async (userId: string) => {
      const row = (await screen.findByTitle(userId)).closest('tr') as HTMLElement;
      return row.querySelectorAll('td')[4]?.textContent;
    };
    expect(await modeOf('@d:example.org')).toBe('direct');
    expect(await modeOf('@x:example.org')).toBe('destination');
    expect(await modeOf('@n:example.org')).toBe('—');
  });
});

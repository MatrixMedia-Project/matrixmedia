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

const creator = (user_id: string, platform_fee_pct: number): CreatorProfile => ({
  user_id,
  stripe_account_id: null,
  onboarding_complete: true,
  platform_fee_pct,
  display_name: user_id,
  created_at: '2026-12-01T00:00:00Z',
});

/** The Fee cell is the fifth column of the creator's row. */
async function feeCell(userId: string): Promise<string | null> {
  const id = await screen.findByTitle(userId);
  const row = id.closest('tr') as HTMLElement;
  const cell = row.querySelectorAll('td')[4];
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

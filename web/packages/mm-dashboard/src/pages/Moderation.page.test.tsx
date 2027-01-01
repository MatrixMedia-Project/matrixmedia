// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { ModerationReport } from '../types';

vi.mock('../api/AdminApiClient', () => {
  const report = (id: string, more: Partial<ModerationReport>): ModerationReport => ({
    id,
    source: 'matrix',
    target_type: 'room',
    target_id: `!${id}:example.org`,
    reason: 'Spam or scam',
    status: 'open',
    created_at: '2026-12-31T12:00:00Z',
    child_safety: false,
    ...more,
  });
  return {
    listReports: vi.fn(async () => [
      report('newer', {}),
      report('child', {
        reason: 'Child safety / CSAE',
        created_at: '2026-12-30T12:00:00Z',
        child_safety: true,
      }),
    ]),
    syncReports: vi.fn(async () => ({ ok: true, inserted: 3 })),
    getReport: vi.fn(),
    setReportStatus: vi.fn(),
    applyAction: vi.fn(),
  };
});

import { Moderation } from './Moderation';

afterEach(cleanup);

describe('the moderation page', () => {
  it('puts a report about the safety of a child on top, with a mark', async () => {
    render(<Moderation />);
    const first = (await screen.findByText('!child:example.org')).closest('tr');
    const second = screen.getByText('!newer:example.org').closest('tr');
    expect(first?.textContent).toContain('⚠ Child safety');
    expect(second?.textContent).not.toContain('Child safety');
    expect(first?.nextElementSibling).toBe(second);
  });

  it('says how many reports a sync brought', async () => {
    render(<Moderation />);
    fireEvent.click(screen.getByText('Sync now'));
    expect(await screen.findByText('3 new reports.')).toBeTruthy();
  });
});

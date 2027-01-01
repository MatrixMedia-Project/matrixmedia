// @vitest-environment jsdom
// Blocking and closing a reported channel: what the page offers, shows and says.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { ModerationReport, ReportedChannel } from '../types';

vi.mock('../api/AdminApiClient', () => ({
  listReports: vi.fn(),
  syncReports: vi.fn(),
  getReport: vi.fn(),
  getReportedContent: vi.fn(),
  setReportStatus: vi.fn(async () => ({ ok: true })),
  applyAction: vi.fn(async () => ({ ok: true })),
}));

import * as api from '../api/AdminApiClient';
import { Moderation, actionsForReport } from './Moderation';

const report: ModerationReport = {
  id: 'rep_1',
  source: 'matrix',
  target_type: 'room',
  target_id: '!cats:example.org',
  room_id: '!cats:example.org',
  reported_user_id: null,
  reason: 'Spam or scam',
  status: 'open',
  created_at: '2027-01-01T12:00:00Z',
  child_safety: false,
};

const channel = (more: Partial<ReportedChannel> = {}): ReportedChannel => ({
  state: 'open',
  name: 'Cats',
  topic: 'All about cats',
  creator: '@ana:example.org',
  people: 12,
  people_here: 10,
  public: true,
  encrypted: false,
  broadcasts: 1,
  recordings: 3,
  subscribers: 2,
  renewing: 0,
  silent: null,
  can_act: true,
  why_not: null,
  ...more,
});

const buttons = (c: ReportedChannel) => actionsForReport(report, c).map((a) => a.label);
const hint = (c: ReportedChannel, label: string) =>
  actionsForReport(report, c).find((a) => a.label === label)?.hint ?? '';

describe('what can be done about a reported channel', () => {
  it('follows what has become of it', () => {
    expect(buttons(channel())).toEqual(['Block channel', 'Close channel', 'Lock all its files', 'Done', 'Dismiss report']);
    expect(buttons(channel({ state: 'blocked' }))).toEqual([
      'Unblock channel', 'Close channel', 'Lock all its files', 'Done', 'Dismiss report',
    ]);
    // On its way out there is no way back, only the rest of the way.
    expect(buttons(channel({ state: 'closing' }))).toEqual(['Close channel', 'Lock all its files', 'Done', 'Dismiss report']);
    expect(buttons(channel({ silent: 'no answer' }))).toEqual(['Block channel', 'Done', 'Dismiss report']);
    expect(buttons(channel({ state: 'closed' }))).toEqual(['Lock all its files', 'Done', 'Dismiss report']);
    expect(buttons(channel({ can_act: false, why_not: 'It is one of our own.' }))).toEqual(['Done', 'Dismiss report']);
    expect(actionsForReport(report).map((a) => a.label)).toEqual(['Done', 'Dismiss report']);
  });

  it('says what it does to people and to their money', () => {
    expect(hint(channel(), 'Close channel')).toContain('FOR GOOD');
    expect(hint(channel(), 'Block channel')).toContain('can be undone');
    expect(hint(channel(), 'Block channel')).toContain('2 subscriptions to this channel will not renew');
    expect(hint(channel({ subscribers: 0 }), 'Close channel')).not.toContain('renew');
    expect(hint(channel({ state: 'blocked' }), 'Close channel')).not.toContain('renew');
  });
});

describe('the open report of a channel', () => {
  const show = async (c: ReportedChannel | Error) => {
    vi.mocked(api.listReports).mockResolvedValue([report]);
    vi.mocked(api.getReport).mockResolvedValue({ report, actions: [] });
    if (c instanceof Error) vi.mocked(api.getReportedContent).mockRejectedValue(c);
    else vi.mocked(api.getReportedContent).mockResolvedValue(c);
    render(<Moderation />);
    fireEvent.click(await screen.findByText('Spam or scam'));
  };
  beforeEach(() => vi.clearAllMocks());
  afterEach(cleanup);

  it('says what could not be ended yet, and when the Matrix server is silent', async () => {
    await show(channel({ state: 'blocked', broadcasts: 0, renewing: 2 }));
    expect((await screen.findByRole('alert')).textContent).toContain('2 subscriptions could not be ended yet');
    cleanup();
    await show(channel({ state: 'closed', broadcasts: 0, people_here: 0, people: 0, public: false }));
    expect(await screen.findByText(/closed for good/)).toBeTruthy();
    expect(screen.queryByText(/by invitation/)).toBeNull();
    cleanup();
    await show(channel({ silent: 'no answer', name: null, people: null, people_here: null }));
    expect((await screen.findByRole('alert')).textContent).toContain('It can be blocked all the same');
  });

  it('shows its name and who is in it', async () => {
    await show(channel());
    expect((await screen.findByText(/All about cats/)).textContent).toContain('Cats');
    const facts = screen.getByText(/10 people of this server/).textContent ?? '';
    for (const fact of ['2 of other servers', 'public', 'a broadcast is running', '3 recordings', '2 subscribers']) {
      expect(facts).toContain(fact);
    }
  });

  it('says why nothing can be done', async () => {
    await show(channel({ can_act: false, why_not: 'The server itself uses this room.' }));
    expect(await screen.findByText('The server itself uses this room.')).toBeTruthy();
  });

  it('says so when it could not be looked up', async () => {
    await show(new Error('the Matrix server does not answer'));
    expect(await screen.findByText(/the Matrix server does not answer/)).toBeTruthy();
  });

  it('closes it with a reason', async () => {
    await show(channel());
    fireEvent.click(await screen.findByText('Close channel'));
    fireEvent.change(screen.getByPlaceholderText('Why are you taking this action?'), { target: { value: 'fraud' } });
    fireEvent.click(screen.getByText('Confirm'));
    await vi.waitFor(() =>
      expect(api.applyAction).toHaveBeenCalledWith({
        action_type: 'close_channel',
        target_type: 'room',
        target_id: '!cats:example.org',
        report_id: 'rep_1',
        reason: 'fraud',
      }),
    );
  });
});

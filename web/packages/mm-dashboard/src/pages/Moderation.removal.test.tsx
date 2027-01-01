// @vitest-environment jsdom
// Taking reported content away: what the page offers, what it shows, and what it says.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { ModerationReport, ReportedContent } from '../types';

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

const report = (more: Partial<ModerationReport> = {}): ModerationReport => ({
  id: 'rep_1',
  source: 'matrix',
  target_type: 'event',
  target_id: '$message',
  room_id: '!channel:example.org',
  reported_user_id: '@rude:example.org',
  reason: 'Spam or scam',
  status: 'open',
  created_at: '2027-01-01T12:00:00Z',
  child_safety: false,
  ...more,
});

const picture: ReportedContent['files'][number] = {
  uri: 'mxc://example.org/abc',
  name: 'holiday.png',
  media_type: 'image/png',
  size: 12420,
  uploaded_by: '@rude:example.org',
  state: 'open',
};

const content = (more: Partial<ReportedContent> = {}): ReportedContent => ({
  state: 'shown',
  kind: 'm.room.message',
  versions: [['buy this']],
  more_versions: 0,
  maybe_more: false,
  files: [picture],
  more_files: 0,
  odd_files: 0,
  can_delete: true,
  why_not: null,
  ...more,
});

const labels = (r: ModerationReport, c?: ReportedContent | null) =>
  actionsForReport(r, c).map((a) => a.label);

describe('what can be done about a reported message', () => {
  it('goes with its files when it can be deleted', () => {
    expect(labels(report(), content())[0]).toBe('Delete message and its files');
    expect(labels(report(), content({ files: [] }))[0]).toBe('Delete message');
  });

  it('only the files can go when the message stays, or is gone already', () => {
    for (const c of [
      content({ can_delete: false, why_not: 'The bot is not there.' }),
      content({ can_delete: false, state: 'deleted' }),
    ]) {
      expect(labels(report(), c)).toContain('Lock its files');
      expect(labels(report(), c).some((l) => l.startsWith('Delete message'))).toBe(false);
    }
    const unknown = content({ can_delete: false, files: [{ ...picture, state: 'unknown' }] });
    expect(labels(report(), unknown)).toContain('Lock its files');
    const nothing = content({ can_delete: false, files: [{ ...picture, state: 'not_here' }] });
    expect(labels(report(), nothing)).not.toContain('Lock its files');
  });

  it('warns when a file was uploaded by somebody else', () => {
    const hint = (c: ReportedContent) => actionsForReport(report(), c)[0]?.hint ?? '';
    expect(hint(content())).not.toContain('Careful');
    expect(hint(content({ files: [picture, { ...picture, uploaded_by: '@ana:example.org' }] }))).toContain(
      'Careful: 1 of them was uploaded by somebody else',
    );
    // Of a file from another server nobody knows it.
    expect(hint(content({ files: [{ ...picture, uploaded_by: null }] }))).not.toContain('Careful');
  });

  it('locked files can be unlocked', () => {
    const locked = content({ files: [{ ...picture, state: 'locked' }] });
    expect(labels(report(), locked)).toContain('Unlock its files');
    expect(labels(report(), content())).not.toContain('Unlock its files');
  });

  it('nothing is offered before the message was read', () => {
    expect(labels(report())).not.toContain('Delete message');
  });

  it('every file of a person can be locked', () => {
    const person = report({ target_type: 'user', target_id: '@rude:example.org' });
    expect(labels(person)).toContain('Lock all their files');
  });

  it('every report can be done, or dismissed', () => {
    const channel = report({ target_type: 'room', target_id: '!channel:example.org', reported_user_id: null });
    expect(labels(channel)).toEqual(['Done', 'Dismiss report']);
  });
});

describe('the open report', () => {
  const show = async (c: ReportedContent | Error, r = report()) => {
    vi.mocked(api.listReports).mockResolvedValue([r]);
    vi.mocked(api.getReport).mockResolvedValue({ report: r, actions: [] });
    if (c instanceof Error) vi.mocked(api.getReportedContent).mockRejectedValue(c);
    else vi.mocked(api.getReportedContent).mockResolvedValue(c);
    render(<Moderation />);
    fireEvent.click(await screen.findByText('Spam or scam'));
  };
  const confirm = async (button: string, reason: string) => {
    fireEvent.click(await screen.findByText(button));
    fireEvent.change(screen.getByPlaceholderText('Why are you taking this action?'), {
      target: { value: reason },
    });
    fireEvent.click(screen.getByText('Confirm'));
  };

  beforeEach(() => vi.clearAllMocks());
  afterEach(cleanup);

  it('shows the words and what kind of file it is, never the picture', async () => {
    await show(content({ versions: [['buy this', 'only some apps show this'], ['buy that']] }));
    expect(await screen.findByText('buy this')).toBeTruthy();
    expect(screen.getByText('only some apps show this')).toBeTruthy();
    expect(screen.getByText('buy that')).toBeTruthy();
    expect(screen.getByText(/holiday\.png/).textContent).toContain('image/png');
    expect(document.querySelector('img, video')).toBeNull();
  });

  it('says why a message cannot be deleted', async () => {
    await show(content({ can_delete: false, why_not: 'The author is on another Matrix server.' }));
    expect(await screen.findByText(/The author is on another Matrix server\./)).toBeTruthy();
  });

  it('says that a file has an address that cannot be read', async () => {
    await show(content({ odd_files: 1 }));
    expect((await screen.findByText(/1 of its files has an address/)).textContent).toContain('cannot be locked');
  });

  it('says that an encrypted message cannot be read, and how its files are reached', async () => {
    await show(content({ state: 'encrypted', versions: [], files: [] }));
    const words = await screen.findByText(/cannot read/);
    expect(words.textContent).toContain('Lock all their files');
  });

  it('says so when the message could not be looked up', async () => {
    await show(new Error('the Matrix server does not answer'));
    expect(await screen.findByText(/the Matrix server does not answer/)).toBeTruthy();
    expect(screen.queryByText('Delete message')).toBeNull();
  });

  it('asks nothing about a report that is not about a message', async () => {
    await show(content(), report({ target_type: 'room' }));
    await screen.findByText('Done');
    expect(api.getReportedContent).not.toHaveBeenCalled();
  });

  it('deletes, and passes on what the server has to say about it', async () => {
    vi.mocked(api.applyAction).mockResolvedValueOnce({ ok: true, note: 'Not locked: 1 of its files.' });
    await show(content());
    await confirm('Delete message and its files', 'an advertisement');
    expect(await screen.findByText('Not locked: 1 of its files.')).toBeTruthy();
    expect(api.applyAction).toHaveBeenCalledWith({
      action_type: 'delete_message',
      target_type: 'event',
      target_id: '$message',
      report_id: 'rep_1',
      reason: 'an advertisement',
    });
  });

  it('shows what is left to do, and how it stands now', async () => {
    vi.mocked(api.applyAction).mockRejectedValueOnce(new Error('The message is still there.'));
    await show(content());
    await confirm('Delete message and its files', 'an advertisement');
    expect(await screen.findByText('The message is still there.')).toBeTruthy();
    await waitFor(() => expect(api.getReportedContent).toHaveBeenCalledTimes(2));
  });

  it('does not say it about the next report, too', async () => {
    await show(content());
    await confirm('Delete message and its files', 'an advertisement');
    expect(await screen.findByText('Action applied.')).toBeTruthy();
    fireEvent.click(screen.getByText('Close'));
    fireEvent.click(screen.getByText('Spam or scam'));
    await screen.findByText('Delete message and its files');
    expect(screen.queryByText('Action applied.')).toBeNull();
  });

  it('a slow answer about another report changes nothing here', async () => {
    const [a, b] = [report({ id: 'a', reason: 'First' }), report({ id: 'b', reason: 'Second' })];
    let answerA = (_: ReportedContent) => {};
    vi.mocked(api.listReports).mockResolvedValue([a, b]);
    vi.mocked(api.getReport).mockImplementation(async (id) => ({ report: id === 'a' ? a : b, actions: [] }));
    vi.mocked(api.getReportedContent).mockImplementation((id) =>
      id === 'a' ? new Promise((r) => (answerA = r)) : Promise.resolve(content({ versions: [['of b']] })),
    );
    render(<Moderation />);
    fireEvent.click(await screen.findByText('First'));
    fireEvent.click(screen.getByText('Close'));
    fireEvent.click(screen.getByText('Second'));
    await screen.findByText('of b');
    answerA(content({ versions: [['of a']] }));
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.getByText('of b')).toBeTruthy();
    expect(screen.queryByText('of a')).toBeNull();
  });

  it('says in the history what did not work', async () => {
    await show(content());
    await screen.findByText('buy this');
    cleanup();
    const r = report();
    vi.mocked(api.getReport).mockResolvedValue({
      report: r,
      actions: [
        {
          id: '1', report_id: r.id, action_type: 'delete_message', target_type: 'event', target_id: r.target_id,
          operator_id: '@op:example.org', reason: 'spam', created_at: r.created_at,
          metadata: { unfinished: ['The message is still there.'] },
        },
      ],
    });
    render(<Moderation />);
    fireEvent.click(await screen.findByText('Spam or scam'));
    expect(await screen.findByText(/The message is still there\./)).toBeTruthy();
  });

  it('"Done" is not "Dismiss"', async () => {
    await show(content(), report({ target_type: 'room' }));
    await confirm('Done', 'told the team of the channel');
    await waitFor(() =>
      expect(api.setReportStatus).toHaveBeenCalledWith('rep_1', 'actioned', 'told the team of the channel'),
    );
  });
});

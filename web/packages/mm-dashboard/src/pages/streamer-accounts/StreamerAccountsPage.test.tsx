import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';

vi.mock('../../api/AdminApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/AdminApiClient')>();
  return {
    ...actual,
    getStreamerAccounts: vi.fn(),
    getStreamerAccount: vi.fn(),
    postAccountEntry: vi.fn(),
    patchStreamerAccount: vi.fn(),
  };
});

import * as api from '../../api/AdminApiClient';
import type { AccountEntryBody, StreamerAccount } from '../../types';
import { StreamerAccountsPage } from './StreamerAccountsPage';

const m = vi.mocked(api);

const ALICE = '@alice:example.org';
const BOB = '@bob:example.org';

const account = (o: Partial<StreamerAccount> = {}): StreamerAccount => ({
  user_id: ALICE,
  currency: 'eur',
  balance_minor: 1250,
  ledger_minor: 1500,
  unbilled_minor: 200,
  accruing_minor: 50,
  burn_minor_per_hour: 600,
  minutes_left: 125,
  keep_active: false,
  minus_allowance_minor: null,
  effective_allowance_minor: 500,
  standing: 'served',
  can_go_live: true,
  enforced: true,
  live_streams: 1,
  updated_at: '2026-11-29T10:00:00Z',
  ...o,
});

const NOT_IN_FORCE = /The credit rules are not in force on this server/;
const FIGURES_UNREAD = "The entry is recorded. The account's figures could not be read just now; reload to see them.";
const MAY_BE_RECORDED = /^The server did not confirm the entry, so it may be recorded\. Submit again from this dialog: the same entry is recorded at most once\. Do not start a new entry for it\./;
const NOT_CONFIRMED = 'An earlier try for this account was not confirmed. Submit the same kind and amount to finish it safely.';
const FINISHED_EARLIER = 'The entry is recorded once. This submit finished an earlier try that was not confirmed, '
  + 'so it did not add a second entry. If you meant a second, separate entry, make it now.';
const timeout = () => new api.AdminApiError(0, { error: 'TIMEOUT', message: 'Request to /streamer-accounts/x/entries timed out', retry_after_ms: null });

function requestIdOf(call: number): string {
  const [, body] = m.postAccountEntry.mock.calls[call] as [string, AccountEntryBody];
  return body.request_id;
}

async function submitEntry(dialog: HTMLElement, calls: number) {
  fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));
  await vi.waitFor(() => expect(m.postAccountEntry).toHaveBeenCalledTimes(calls));
}

function rowOf(userId: string): HTMLElement {
  const row = screen.getByRole('button', { name: userId }).closest('tr');
  if (!row) throw new Error(`no row for ${userId}`);
  return row;
}

async function openEntryDialog(userId = ALICE): Promise<HTMLElement> {
  await screen.findByRole('button', { name: userId });
  fireEvent.click(within(rowOf(userId)).getByRole('button', { name: 'Deposit or adjust' }));
  return screen.getByRole('dialog', { name: 'Deposit or adjust' });
}

function fillEntry(dialog: HTMLElement, amount: string, note: string) {
  fireEvent.change(within(dialog).getByLabelText(/Amount/), { target: { value: amount } });
  fireEvent.change(within(dialog).getByLabelText(/Note/), { target: { value: note } });
}

beforeEach(() => {
  vi.resetAllMocks();
});
afterEach(cleanup);

describe('StreamerAccountsPage', () => {
  it('lists accounts with the balance the server calculated', async () => {
    m.getStreamerAccounts.mockResolvedValue([
      account(),
      account({
        user_id: BOB, balance_minor: -320, ledger_minor: 0, unbilled_minor: 300, accruing_minor: 20,
        minutes_left: null, keep_active: true, effective_allowance_minor: null, standing: 'in_allowance', live_streams: 0,
      }),
    ]);
    render(<StreamerAccountsPage />);
    expect(screen.getByRole('heading', { level: 1 }).textContent).toBe('Streamer accounts');

    expect(await screen.findByRole('button', { name: ALICE })).toBeDefined();
    const alice = rowOf(ALICE);
    expect(within(alice).getByText('€12.50').className).not.toContain('badge-warning');
    expect(within(alice).getByText('about 125 min left')).toBeDefined();
    expect(within(alice).getByText('€2.50')).toBeDefined(); // not yet charged: 200 + 50
    expect(within(alice).getByText('€5.00')).toBeDefined(); // the effective allowance
    expect(within(alice).getByText('OK')).toBeDefined();

    const bob = rowOf(BOB);
    expect(within(bob).getByText('€-3.20').className).toContain('badge-warning');
    expect(within(bob).queryByText(/min left/)).toBeNull();
    expect(within(bob).getByText('€3.20')).toBeDefined(); // not yet charged: 300 + 20
    expect(within(bob).getByText('no limit')).toBeDefined();
    expect(within(bob).getByText('below zero').className).toContain('badge-warning');
    expect(screen.getAllByRole('button', { name: 'Settings' }).length).toBe(2);
    expect(m.getStreamerAccount).not.toHaveBeenCalled();
  });

  it('labels every standing', async () => {
    m.getStreamerAccounts.mockResolvedValue([
      account({ user_id: '@a:example.org', standing: 'allowance_ended', balance_minor: -500 }),
      account({ user_id: '@b:example.org', standing: 'unknown', balance_minor: 1500 }),
    ]);
    render(<StreamerAccountsPage />);
    const ended = await screen.findByText('relays stopped');
    expect(ended.className).toContain('badge-warning');
    const unknown = screen.getAllByText('unknown').find((el) => el.hasAttribute('title'));
    expect(unknown?.getAttribute('title')).toMatch(/could not be priced.*ledger/);
  });

  it('shows an account\'s entries when its row is opened', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.getStreamerAccount.mockResolvedValue({
      account: account(),
      entries: [
        { id: 2, kind: 'usage', amount_minor: -250, note: null, actor: null, broadcast_id: 'bc-7', created_at: '2026-11-29T09:00:00Z' },
        { id: 1, kind: 'deposit', amount_minor: 1500, note: 'bank transfer', actor: '@admin:example.org', broadcast_id: null, created_at: '2026-11-28T09:00:00Z' },
      ],
    });
    render(<StreamerAccountsPage />);
    fireEvent.click(await screen.findByRole('button', { name: ALICE }));

    expect(await screen.findByText('bank transfer')).toBeDefined();
    expect(screen.getByText('@admin:example.org')).toBeDefined();
    expect(screen.getByText('bc-7')).toBeDefined();
    expect(screen.getByText('€15.00')).toBeDefined();
    expect(screen.getByText('€-2.50')).toBeDefined();
    expect(m.getStreamerAccount).toHaveBeenCalledTimes(1);
    expect(m.getStreamerAccount).toHaveBeenCalledWith(ALICE);

    // Closing the row hides the entries again.
    fireEvent.click(screen.getByRole('button', { name: ALICE }));
    expect(screen.queryByText('bank transfer')).toBeNull();
  });

  it('sends one deposit for a double click', async () => {
    m.getStreamerAccounts.mockResolvedValueOnce([account()]).mockResolvedValue([account({ balance_minor: 2500 })]);
    let answer: (a: StreamerAccount) => void = () => {};
    m.postAccountEntry.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    render(<StreamerAccountsPage />);

    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    expect(within(dialog).getByText('€25.00')).toBeDefined(); // balance after: 1250 + 1250
    const submit = within(dialog).getByRole('button', { name: 'Submit' });
    // Both clicks land before React re-renders, so the disabled button cannot stop the second.
    act(() => {
      fireEvent.click(submit);
      fireEvent.click(submit);
    });
    fireEvent.click(submit);

    expect(m.postAccountEntry).toHaveBeenCalledTimes(1);
    const [userId, body] = m.postAccountEntry.mock.calls[0] as [string, AccountEntryBody];
    expect(userId).toBe(ALICE);
    expect(body).toEqual({ kind: 'deposit', amount_minor: 1250, note: 'bank transfer', request_id: expect.any(String) });
    expect(body.request_id.length).toBeGreaterThan(0);

    // The answer's own figures never reach the table: the list is read again.
    await act(async () => answer(account({ balance_minor: 99_999 })));
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await vi.waitFor(() => expect(m.getStreamerAccounts).toHaveBeenCalledTimes(2));
    expect(await within(rowOf(ALICE)).findByText('€25.00')).toBeDefined();
    expect(screen.queryByText('€999.99')).toBeNull();
    expect(screen.queryByText(FIGURES_UNREAD)).toBeNull();
  });

  it('reuses the request id when the first try failed', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValueOnce(new Error('network down')).mockResolvedValueOnce(account());
    render(<StreamerAccountsPage />);

    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));
    expect(await within(dialog).findByText(/network down/)).toBeDefined();

    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));
    await vi.waitFor(() => expect(m.postAccountEntry).toHaveBeenCalledTimes(2));
    const [, first] = m.postAccountEntry.mock.calls[0] as [string, AccountEntryBody];
    const [, second] = m.postAccountEntry.mock.calls[1] as [string, AccountEntryBody];
    expect(second.request_id).toBe(first.request_id);
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('refuses to submit without a note or with an amount it cannot read', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    const submit = within(dialog).getByRole('button', { name: 'Submit' });

    fillEntry(dialog, 'abc', 'bank transfer');
    fireEvent.click(submit);
    expect(within(dialog).getByRole('alert').textContent).toMatch(/amount/i);

    fillEntry(dialog, '1.234', 'bank transfer');
    fireEvent.click(submit);
    expect(within(dialog).getByRole('alert').textContent).toMatch(/amount/i);

    fillEntry(dialog, '-3', 'bank transfer');
    fireEvent.click(submit);
    expect(within(dialog).getByRole('alert').textContent).toMatch(/deposit must be above 0/i);

    fillEntry(dialog, '12.50', '');
    fireEvent.click(submit);
    expect(within(dialog).getByRole('alert').textContent).toMatch(/note/i);

    fillEntry(dialog, '12.50', '  ab  ');
    fireEvent.click(submit);
    expect(within(dialog).getByRole('alert').textContent).toMatch(/note/i);

    expect(m.postAccountEntry).not.toHaveBeenCalled();
    expect(screen.getByRole('dialog', { name: 'Deposit or adjust' })).toBeDefined();
  });

  it('sends null when the allowance field is emptied', async () => {
    m.getStreamerAccounts.mockResolvedValue([account({ minus_allowance_minor: 500 })]);
    m.patchStreamerAccount.mockResolvedValue(account());
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });
    fireEvent.click(within(rowOf(ALICE)).getByRole('button', { name: 'Settings' }));
    const dialog = screen.getByRole('dialog', { name: 'Settings' });

    const field = within(dialog).getByLabelText(/Allowance/) as HTMLInputElement;
    expect(field.value).toBe('5.00');
    fireEvent.change(field, { target: { value: '' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));

    await vi.waitFor(() => expect(m.patchStreamerAccount).toHaveBeenCalledTimes(1));
    expect(m.patchStreamerAccount).toHaveBeenCalledWith(ALICE, { minus_allowance_minor: null });
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await vi.waitFor(() => expect(m.getStreamerAccounts).toHaveBeenCalledTimes(2));
  });

  it('sends only the settings that changed, zero included', async () => {
    m.getStreamerAccounts.mockResolvedValue([account({ minus_allowance_minor: null, keep_active: false })]);
    m.patchStreamerAccount.mockResolvedValue(account());
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });

    // Nothing changed: the dialog closes without a request.
    fireEvent.click(within(rowOf(ALICE)).getByRole('button', { name: 'Settings' }));
    fireEvent.click(within(screen.getByRole('dialog', { name: 'Settings' })).getByRole('button', { name: 'Save' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(m.patchStreamerAccount).not.toHaveBeenCalled();

    // A negative allowance is refused before any request.
    fireEvent.click(within(rowOf(ALICE)).getByRole('button', { name: 'Settings' }));
    let dialog = screen.getByRole('dialog', { name: 'Settings' });
    fireEvent.change(within(dialog).getByLabelText(/Allowance/), { target: { value: '-5' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    expect(within(dialog).getByRole('alert')).toBeDefined();
    expect(m.patchStreamerAccount).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    fireEvent.click(within(rowOf(ALICE)).getByRole('button', { name: 'Settings' }));
    dialog = screen.getByRole('dialog', { name: 'Settings' });
    fireEvent.click(within(dialog).getByLabelText(/Keep active/));
    fireEvent.change(within(dialog).getByLabelText(/Allowance/), { target: { value: '0' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(m.patchStreamerAccount).toHaveBeenCalledTimes(1));
    expect(m.patchStreamerAccount).toHaveBeenCalledWith(ALICE, { keep_active: true, minus_allowance_minor: 0 });
  });

  it('shows the server message when an adjustment is refused', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValue(new api.AdminApiError(409, {
      error: 'MM_INSUFFICIENT_BALANCE', message: 'the adjustment would take the ledger below zero', retry_after_ms: null,
    }));
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    fireEvent.change(within(dialog).getByLabelText(/Kind/), { target: { value: 'adjustment' } });
    fillEntry(dialog, '-50', 'correction');
    expect(within(dialog).getByText('€-37.50')).toBeDefined(); // balance after: 1250 - 5000
    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));

    expect(await within(dialog).findByText('the adjustment would take the ledger below zero')).toBeDefined();
    const [, body] = m.postAccountEntry.mock.calls[0] as [string, AccountEntryBody];
    expect(body).toMatchObject({ kind: 'adjustment', amount_minor: -5000, note: 'correction' });
    expect(screen.getByRole('dialog', { name: 'Deposit or adjust' })).toBeDefined();
    expect(m.getStreamerAccounts).toHaveBeenCalledTimes(1);
  });

  it('says so when the entry is recorded but the figures could not be read', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockResolvedValue(account({ standing: 'unknown', balance_minor: 0 }));
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));

    expect(await screen.findByText(FIGURES_UNREAD)).toBeDefined();
    expect(screen.queryByRole('dialog')).toBeNull();
    await vi.waitFor(() => expect(m.getStreamerAccounts).toHaveBeenCalledTimes(2));
  });

  it('notes when the credit rules are not in force', async () => {
    m.getStreamerAccounts.mockResolvedValue([account({ enforced: false })]);
    render(<StreamerAccountsPage />);
    expect(await screen.findByText(NOT_IN_FORCE)).toBeDefined();
    cleanup();

    m.getStreamerAccounts.mockResolvedValue([account({ enforced: true })]);
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });
    expect(screen.queryByText(NOT_IN_FORCE)).toBeNull();
    cleanup();

    m.getStreamerAccounts.mockResolvedValue([]);
    render(<StreamerAccountsPage />);
    expect(await screen.findByText(/No streamer accounts yet/)).toBeDefined();
    expect(screen.queryByText(NOT_IN_FORCE)).toBeNull();
  });

  it('adds an account by Matrix ID through the deposit dialog', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockResolvedValue(account({ user_id: '@carol:example.org' }));
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });

    fireEvent.click(screen.getByRole('button', { name: 'Add account' }));
    fireEvent.change(screen.getByLabelText('Matrix ID'), { target: { value: 'carol' } });
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    expect(screen.getByRole('alert').textContent).toMatch(/Matrix ID/);
    expect(screen.queryByRole('dialog')).toBeNull();

    // A listed id opens the listed account.
    fireEvent.change(screen.getByLabelText('Matrix ID'), { target: { value: ALICE } });
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    let dialog = screen.getByRole('dialog', { name: 'Deposit or adjust' });
    fireEvent.change(within(dialog).getByLabelText(/Amount/), { target: { value: '1' } });
    expect(within(dialog).getByText('€13.50')).toBeDefined(); // 1250 + 100
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    // A new id starts from zero, in the listed accounts' currency.
    fireEvent.click(screen.getByRole('button', { name: 'Add account' }));
    fireEvent.change(screen.getByLabelText('Matrix ID'), { target: { value: ' @carol:example.org ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    dialog = screen.getByRole('dialog', { name: 'Deposit or adjust' });
    expect(within(dialog).getByText('@carol:example.org')).toBeDefined();
    fillEntry(dialog, '20', 'first deposit');
    expect(within(dialog).getByText('€20.00')).toBeDefined();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));
    await vi.waitFor(() => expect(m.postAccountEntry).toHaveBeenCalledTimes(1));
    expect(m.postAccountEntry.mock.calls[0]?.[0]).toBe('@carol:example.org');
  });

  it('says an earlier try was recorded when the request id was already used, and reads the list again', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValue(new api.AdminApiError(409, {
      error: 'MM_REQUEST_ID_REUSED', message: 'this request id was already used for a different entry', retry_after_ms: null,
    }));
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Submit' }));

    const alert = await within(dialog).findByRole('alert');
    expect(alert.textContent).toMatch(/^An earlier try for this account was recorded, with different figures\./);
    expect(alert.textContent).not.toMatch(/from this dialog/);
    expect(alert.textContent).toMatch(/Check the account's entries before making another entry/);
    expect(alert.textContent).not.toMatch(/open it again/i);
    await vi.waitFor(() => expect(m.getStreamerAccounts).toHaveBeenCalledTimes(2));
    expect(screen.getByRole('dialog', { name: 'Deposit or adjust' })).toBeDefined();
  });

  it('keeps "Add account" off until the list has loaded', async () => {
    m.getStreamerAccounts.mockReturnValue(new Promise(() => {}));
    render(<StreamerAccountsPage />);
    expect((screen.getByRole('button', { name: 'Add account' }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();

    m.getStreamerAccounts.mockRejectedValue(new Error('HTTP 500'));
    render(<StreamerAccountsPage />);
    await screen.findByText('Could not load the accounts: HTTP 500');
    expect((screen.getByRole('button', { name: 'Add account' }) as HTMLButtonElement).disabled).toBe(true);
    cleanup();

    m.getStreamerAccounts.mockResolvedValue([]);
    render(<StreamerAccountsPage />);
    await screen.findByText(/No streamer accounts yet/);
    expect((screen.getByRole('button', { name: 'Add account' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('shows no balance after for an account that could not be priced', async () => {
    m.getStreamerAccounts.mockResolvedValue([account({ standing: 'unknown', balance_minor: 1500 })]);
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    fillEntry(dialog, '10', 'bank transfer');
    expect(within(dialog).queryByText('€25.00')).toBeNull();
    expect(within(dialog).getByText('unknown: reload to see it')).toBeDefined();
  });

  it('keeps the request id of an unconfirmed try for the next dialog of that account', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValueOnce(timeout()).mockResolvedValueOnce(account());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    expect(within(dialog).queryByText(NOT_CONFIRMED)).toBeNull();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    expect((await within(dialog).findByRole('alert')).textContent).toMatch(/\(Request to \S+ timed out\)$/);
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    dialog = await openEntryDialog();
    expect(within(dialog).getByText(NOT_CONFIRMED)).toBeDefined();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 2);
    expect(requestIdOf(1)).toBe(requestIdOf(0));
  });

  it('says a server error may have recorded the entry, stays open and reads the list again', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValue(new api.AdminApiError(502, null));
    render(<StreamerAccountsPage />);
    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);

    const alert = await within(dialog).findByRole('alert');
    expect(alert.textContent).toMatch(MAY_BE_RECORDED);
    expect(alert.textContent).toMatch(/HTTP 502/);
    await vi.waitFor(() => expect(m.getStreamerAccounts).toHaveBeenCalledTimes(2));
    expect(screen.getByRole('dialog', { name: 'Deposit or adjust' })).toBeDefined();
  });

  it('drops the kept request id once the entry is confirmed', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValueOnce(timeout()).mockResolvedValue(account());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    await within(dialog).findByRole('alert');
    await submitEntry(dialog, 2); // 201: confirmed
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());

    dialog = await openEntryDialog();
    expect(within(dialog).queryByText(NOT_CONFIRMED)).toBeNull();
    fillEntry(dialog, '5', 'second deposit');
    await submitEntry(dialog, 3);
    expect(requestIdOf(1)).toBe(requestIdOf(0));
    expect(requestIdOf(2)).not.toBe(requestIdOf(0));
  });

  it('keeps the request id after a refusal that follows an unconfirmed try', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry
      .mockRejectedValueOnce(timeout())
      .mockRejectedValueOnce(new api.AdminApiError(400, { error: 'MM_INVALID_REQUEST', message: 'a deposit must be above 0', retry_after_ms: null }))
      .mockResolvedValueOnce(account());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    await within(dialog).findByRole('alert');
    await submitEntry(dialog, 2);
    expect(await within(dialog).findByText('a deposit must be above 0')).toBeDefined();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    dialog = await openEntryDialog();
    expect(within(dialog).getByText(NOT_CONFIRMED)).toBeDefined();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 3);
    expect(requestIdOf(2)).toBe(requestIdOf(0));
  });

  it('drops the kept request id when the dialog that said it was recorded closes', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry
      .mockRejectedValueOnce(timeout())
      .mockRejectedValueOnce(new api.AdminApiError(409, { error: 'MM_REQUEST_ID_REUSED', message: 'x', retry_after_ms: null }))
      .mockResolvedValueOnce(account());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    await within(dialog).findByRole('alert');
    fillEntry(dialog, '13.50', 'bank transfer');
    await submitEntry(dialog, 2);
    expect(await within(dialog).findByText(/An earlier try for this account was recorded/)).toBeDefined();
    // The dialog starts listening for Escape in an effect, which can run later than the text appears.
    await vi.waitFor(() => {
      fireEvent.keyDown(document, { key: 'Escape' });
      expect(screen.queryByRole('dialog')).toBeNull();
    });

    dialog = await openEntryDialog();
    expect(within(dialog).queryByText(NOT_CONFIRMED)).toBeNull();
    fillEntry(dialog, '5', 'another deposit');
    await submitEntry(dialog, 3);
    expect(requestIdOf(2)).not.toBe(requestIdOf(0));
  });

  it('never lets a slow older list answer overwrite a newer one', async () => {
    let slow: (list: StreamerAccount[]) => void = () => {};
    m.getStreamerAccounts
      .mockResolvedValueOnce([account()])
      .mockReturnValueOnce(new Promise((resolve) => { slow = resolve; }))
      .mockResolvedValueOnce([account({ balance_minor: 2500 })]);
    m.postAccountEntry.mockResolvedValue(account());
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });

    fireEvent.click(screen.getByRole('button', { name: 'Reload' })); // the slow one
    const dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    expect(await within(rowOf(ALICE)).findByText('€25.00')).toBeDefined();

    await act(async () => slow([account({ balance_minor: 1250 })]));
    expect(within(rowOf(ALICE)).getByText('€25.00')).toBeDefined();
    expect(within(rowOf(ALICE)).queryByText('€12.50')).toBeNull();
  });

  it('marks the figures of an account that could not be priced', async () => {
    m.getStreamerAccounts.mockResolvedValue([
      account({ standing: 'unknown', balance_minor: 1500, unbilled_minor: 0, accruing_minor: 0, minutes_left: 90 }),
    ]);
    render(<StreamerAccountsPage />);
    await screen.findByRole('button', { name: ALICE });
    const row = rowOf(ALICE) as HTMLTableRowElement;
    expect(row.cells[1]?.textContent).toBe('€15.00 (ledger only)');
    expect(row.cells[2]?.textContent).toBe('unknown');
    expect(within(row).queryByText(/min left/)).toBeNull();
  });

  it('says a submit with a kept request id finished the earlier try, and says nothing for a fresh id', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry
      .mockRejectedValueOnce(timeout())
      .mockResolvedValueOnce(account({ standing: 'unknown', balance_minor: 0 }))
      .mockResolvedValueOnce(account());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    await within(dialog).findByRole('alert');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 2);
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(screen.getByText(FINISHED_EARLIER)).toBeDefined();
    expect(screen.getByText(FIGURES_UNREAD)).toBeDefined();
    const page = document.body.textContent ?? '';
    expect(page.indexOf(FINISHED_EARLIER)).toBeLessThan(page.indexOf(FIGURES_UNREAD));

    // The kept id is gone: the next dialog makes its own, and its 201 says nothing about an earlier try.
    dialog = await openEntryDialog();
    fillEntry(dialog, '5', 'second deposit');
    await submitEntry(dialog, 3);
    await vi.waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(requestIdOf(2)).not.toBe(requestIdOf(0));
    expect(screen.queryByText(FINISHED_EARLIER)).toBeNull();
    expect(screen.queryByText(FIGURES_UNREAD)).toBeNull();
  });

  it('does not project the balance in a dialog opened with a kept request id', async () => {
    m.getStreamerAccounts.mockResolvedValue([account()]);
    m.postAccountEntry.mockRejectedValueOnce(timeout());
    render(<StreamerAccountsPage />);
    let dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    await submitEntry(dialog, 1);
    await within(dialog).findByRole('alert');
    // The dialog of the unknown outcome keeps projecting from its own snapshot.
    expect(within(dialog).getByText('€25.00')).toBeDefined();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    dialog = await openEntryDialog();
    fillEntry(dialog, '12.50', 'bank transfer');
    expect(within(dialog).getByText('unknown until the earlier try is settled')).toBeDefined();
    expect(within(dialog).queryByText('€25.00')).toBeNull();
  });

  it('shows the load error', async () => {
    m.getStreamerAccounts.mockRejectedValue(new Error('HTTP 500'));
    render(<StreamerAccountsPage />);
    expect(await screen.findByText('Could not load the accounts: HTTP 500')).toBeDefined();
  });
});

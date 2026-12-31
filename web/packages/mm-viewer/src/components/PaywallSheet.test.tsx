import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { encode } from 'uqr';
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { getPaywallToken } from '../api/paywallToken';
import { ApiError, viewerApi } from '../api/ViewerApiClient';
import { PaywallSheet } from './PaywallSheet';

/**
 * A visitor pays from the wallet on their phone. The page learns of it only through the server,
 * which asks the creator's wallet service, or through the code from the visitor's own wallet.
 * It never claims that nothing was paid, because it cannot know.
 */

const START = new Date('2026-12-30T12:00:00Z');
const PREIMAGE = 'ab'.repeat(32);

type Status = 'pending' | 'expired' | 'succeeded' | 'gone' | 'sold' | 'no answer';
let said: Status;
let confirms: boolean;
let singleUse: boolean;
let payableFor: number;
let invoices: number;
const onPaid = vi.fn();
const asked = vi.spyOn(viewerApi, 'pollStreamPaywallStatus');
const invoiced = vi.spyOn(viewerApi, 'createStreamPaywallInvoice');
const proven = vi.spyOn(viewerApi, 'submitStreamPaywallProof');

const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
const page = (priceSats = 100) =>
  render(<PaywallSheet kind="stream" targetId="s" grantId="g" priceSats={priceSats} onPaid={onPaid} />);
/** A wallet extension of the browser. */
const browserWallet = (sendPayment: () => Promise<unknown>) => {
  (window as { webln?: unknown }).webln = { enable: async () => undefined, sendPayment };
};
const enter = async (code: string) => {
  fireEvent.change(codeField()!, { target: { value: code } });
  await press(/check the code/i);
};
const press = async (name: RegExp) => {
  fireEvent.click(screen.getByRole('button', { name }));
  await pass(0);
};
const codeField = () => screen.queryByLabelText(/code from your wallet/i);
const shows = (invoice: string) => screen.queryByDisplayValue(invoice) !== null;
/** The secret the page gave with its nth invoice. */
const secret = (n = 0) => invoiced.mock.calls[n]?.[2];

beforeEach(() => {
  vi.useFakeTimers({ now: START });
  window.localStorage.clear();
  said = 'pending';
  confirms = true;
  singleUse = false;
  payableFor = 600;
  invoices = 0;
  invoiced.mockImplementation(async () => {
    invoices += 1;
    return {
      claim_id: `claim-${invoices}`,
      bolt11: `lnbc1u1test${invoices}`,
      payment_hash: 'cd'.repeat(32),
      amount_sats: 100,
      expires_at: new Date(START.getTime() + payableFor * 1000).toISOString(),
      payable_for_secs: payableFor,
      link_ends_at: '2027-01-02T12:00:00Z',
      single_use: singleUse,
      wallet_confirms: confirms,
      is_mock: false,
    };
  });
  asked.mockImplementation(async (_stream, _grant, claim) => {
    if (said === 'gone') throw new ApiError('paywall claim not found', 404);
    if (said === 'sold') throw new ApiError('This link is for one viewer, and it is already paid.', 403);
    if (said === 'no answer') throw new TypeError('Failed to fetch');
    return { claim_id: claim, status: said, amount_sats: 100, expires_at: '' };
  });
  proven.mockResolvedValue({ claim_id: 'claim-1', status: 'succeeded' });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.clearAllMocks();
  delete (window as { webln?: unknown }).webln;
});

describe('a wallet service that can be asked', () => {
  it('opens the video by itself, with the secret this browser made', async () => {
    page();
    await press(/pay 100 sats/i);
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(secret()).toMatch(/^[0-9a-f]{64}$/);
    await pass(3_000);
    expect(onPaid).not.toHaveBeenCalled();

    said = 'succeeded';
    await pass(3_000);
    expect(onPaid.mock.calls).toEqual([[secret()]]);
    expect(getPaywallToken('stream', 's', 'g')).toBe(secret());
    await pass(10_000);
    expect(onPaid).toHaveBeenCalledTimes(1);
  });

  it('draws the invoice as a QR code', async () => {
    page();
    await press(/pay 100 sats/i);
    const drawn = screen.getByRole('img', { name: /qr code/i }).querySelector('path')!.getAttribute('d')!;
    const { data } = encode('LIGHTNING:LNBC1U1TEST1', { border: 4 });
    const dark = data.flatMap((row, y) => row.flatMap((on, x) => (on ? [`${x} ${y}`] : [])));
    expect([...drawn.matchAll(/M(\d+ \d+)h1v1h-1z/g)].map((m) => m[1])).toEqual(dark);
    expect(dark.length).toBeGreaterThan(100);
  });

  it('makes a new secret for every invoice', async () => {
    page();
    await press(/pay 100 sats/i);
    cleanup();
    window.localStorage.clear();
    page();
    await press(/pay 100 sats/i);
    expect(secret(0)).not.toBe(secret(1));
  });

  it('takes the token of a server that made one itself', async () => {
    page();
    await press(/pay 100 sats/i);
    asked.mockResolvedValue({
      claim_id: 'claim-1', status: 'succeeded', amount_sats: 100, expires_at: '', access_token: 'made there',
    });
    await pass(3_000);
    expect(onPaid).toHaveBeenCalledWith('made there');
  });

  it('opens the field for the code after a minute, and goes on asking', async () => {
    page();
    await press(/pay 100 sats/i);
    await pass(50_000);
    expect(codeField()).toBeNull();
    await pass(15_000);
    expect(codeField()).not.toBeNull();
    said = 'succeeded';
    await pass(3_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('does not say that nothing was paid when the time is over', async () => {
    page();
    await press(/pay 100 sats/i);
    said = 'expired';
    await pass(11 * 60_000);
    expect(screen.queryByText(/without payment/i)).toBeNull();
    expect(screen.getByText(/paid already\?/i)).toBeDefined();
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).not.toBeNull();
    // The money came at the last moment.
    said = 'succeeded';
    await pass(16_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('still looks for the payment of an old invoice when there is a new one', async () => {
    page();
    await press(/pay 100 sats/i);
    await pass(11 * 60_000);
    await press(/new invoice/i);
    expect(shows('lnbc1u1test2')).toBe(true);
    asked.mockImplementation(async (_s, _g, claim) => ({
      claim_id: claim, status: claim === 'claim-1' ? 'succeeded' : 'pending', amount_sats: 100, expires_at: '',
    }));
    await pass(16_000);
    expect(onPaid.mock.calls).toEqual([[secret(0)]]);
  });

  it('goes on after a moment without network', async () => {
    page();
    await press(/pay 100 sats/i);
    said = 'no answer';
    await pass(20_000);
    said = 'succeeded';
    await pass(3_000);
    expect(onPaid).toHaveBeenCalledTimes(1);
  });

  it('asks less often when the time is over', async () => {
    page();
    await press(/pay 100 sats/i);
    await pass(601_000);
    asked.mockClear();
    await pass(60_000);
    expect(asked.mock.calls.length).toBeLessThanOrEqual(5);
    expect(asked.mock.calls.length).toBeGreaterThanOrEqual(3);
  });

  it('asks one question at a time', async () => {
    page();
    await press(/pay 100 sats/i);
    asked.mockClear();
    asked.mockImplementation(() => new Promise(() => {}));
    await pass(30_000);
    expect(asked).toHaveBeenCalledTimes(1);
    // Back from the wallet app while the question is still open.
    document.dispatchEvent(new Event('visibilitychange'));
    await pass(0);
    expect(asked).toHaveBeenCalledTimes(1);
  });
});

describe('a page that is opened again', () => {
  it('has the same invoice and asks at once', async () => {
    page();
    await press(/pay 100 sats/i);
    cleanup(); // the phone went to the wallet app and loaded the page anew
    said = 'succeeded';
    page();
    expect(shows('lnbc1u1test1')).toBe(true);
    await pass(0);
    expect(onPaid).toHaveBeenCalledWith(secret());
    expect(invoiced).toHaveBeenCalledTimes(1);
  });

  it('asks at once when the visitor comes back from the wallet app', async () => {
    page();
    await press(/pay 100 sats/i);
    await pass(100);
    said = 'succeeded';
    await act(async () => void document.dispatchEvent(new Event('visibilitychange')));
    await pass(0);
    expect(onPaid).toHaveBeenCalledTimes(1);
  });

  it('forgets the invoice once it is paid', async () => {
    page();
    await press(/pay 100 sats/i);
    said = 'succeeded';
    await pass(3_000);
    cleanup();
    page();
    expect(shows('lnbc1u1test1')).toBe(false);
  });

  it('works without storage, as long as the page stays open', async () => {
    const blocked = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    page();
    await press(/pay 100 sats/i);
    said = 'succeeded';
    await pass(3_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
    blocked.mockRestore();
  });

  it('survives what somebody else wrote into the storage', async () => {
    page();
    await press(/pay 100 sats/i);
    const key = Object.keys(window.localStorage).find((k) => k.includes('claim'))!;
    for (const bad of ['{', '7', 'null', '[1]', '[{"claimId":3}]']) {
      cleanup();
      window.localStorage.setItem(key, bad);
      page();
      expect(screen.getByRole('button', { name: /pay 100 sats/i }), bad).toBeDefined();
    }
  });
});

describe('a wallet service that cannot be asked', () => {
  beforeEach(() => void (confirms = false));

  it('warns before the visitor sees the invoice', async () => {
    page();
    await press(/pay 100 sats/i);
    expect(shows('lnbc1u1test1')).toBe(false);
    expect(screen.getByText(/read this before you pay/i)).toBeDefined();
    await press(/show the invoice/i);
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).not.toBeNull();
  });

  it('asks the server seldom, whether the link still lives and the code has arrived', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    asked.mockClear();
    await pass(60_000);
    expect(asked.mock.calls.length).toBeGreaterThanOrEqual(3);
    expect(asked.mock.calls.length).toBeLessThanOrEqual(5);
  });

  it('says that the code is needed, not that the video opens by itself, when the time is over', async () => {
    payableFor = 300;
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    said = 'expired';
    await pass(301_000);
    expect(screen.getByRole('status').textContent).toMatch(/put the code from your wallet/i);
    expect(screen.getByRole('status').textContent).not.toMatch(/confirmed/i);
  });

  it('has the same invoice and field when the page is loaded again', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    cleanup();
    page();
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).not.toBeNull();
  });

  it('opens after a reload when the answer to the code got lost', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    cleanup();
    said = 'succeeded';
    page();
    await pass(0);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('finds the older invoice a code belongs to', async () => {
    payableFor = 300;
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    said = 'expired';
    await pass(301_000);
    await press(/new invoice/i);
    await press(/show the invoice/i);
    proven.mockImplementation(async (_s, _g, claim) => {
      if (claim !== 'claim-1') throw new ApiError('Preimage does not match', 400);
      return { claim_id: claim, status: 'succeeded' };
    });
    await enter(PREIMAGE);
    expect(onPaid.mock.calls).toEqual([[secret(0)]]);
  });

  it('remembers the invoice of a visitor who said no, in case they paid it all the same', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/don.t pay/i);
    said = 'succeeded';
    await pass(16_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('keeps the field for an older invoice when the visitor does not want a second one', async () => {
    payableFor = 300;
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    said = 'expired';
    await pass(301_000);
    await press(/new invoice/i);
    await press(/don.t pay/i);
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).not.toBeNull();
  });

  it('lets the visitor go back without an invoice', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/don.t pay/i);
    expect(screen.getByRole('button', { name: /pay 100 sats/i })).toBeDefined();
    cleanup();
    page();
    expect(shows('lnbc1u1test1')).toBe(false);
  });

  it('warns again when the page is loaded before the visitor agreed', async () => {
    page();
    await press(/pay 100 sats/i);
    cleanup();
    page();
    expect(screen.getByText(/read this before you pay/i)).toBeDefined();
    expect(shows('lnbc1u1test1')).toBe(false);
  });

  it('opens with the code, also when the answer to it got lost', async () => {
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    fireEvent.change(codeField()!, { target: { value: ` ${PREIMAGE}\n` } });
    proven.mockRejectedValueOnce(new TypeError('Failed to fetch'));
    await press(/check the code/i);
    expect(onPaid).not.toHaveBeenCalled();
    expect(screen.getByRole('alert')).toBeDefined();
    await press(/check the code/i);
    expect(proven).toHaveBeenLastCalledWith('s', 'g', 'claim-1', PREIMAGE);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });
});

describe('a wallet in the browser', () => {
  beforeEach(() => void (confirms = false));

  it('needs no warning, it brings the proof itself', async () => {
    const sendPayment = vi.fn().mockResolvedValue({ preimage: PREIMAGE });
    browserWallet(sendPayment);
    page();
    await press(/pay 100 sats/i);
    expect(sendPayment).toHaveBeenCalledWith('lnbc1u1test1');
    expect(proven).toHaveBeenCalledWith('s', 'g', 'claim-1', PREIMAGE);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('shows no invoice while its window is open, and warns whoever takes another wallet', async () => {
    browserWallet(() => new Promise(() => {}));
    page();
    await press(/pay 100 sats/i);
    await pass(60_000);
    expect(shows('lnbc1u1test1')).toBe(false);
    expect(screen.getByText(/confirm the payment in your browser wallet/i)).toBeDefined();
    await press(/another wallet/i);
    expect(shows('lnbc1u1test1')).toBe(false);
    expect(screen.getByText(/read this before you pay/i)).toBeDefined();
  });

  it('warns when the visitor says no to it', async () => {
    browserWallet(() => Promise.reject(new Error('declined')));
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByText(/read this before you pay/i)).toBeDefined();
  });

  it('that has paid is believed: the proof is sent until the server has it', async () => {
    browserWallet(async () => ({ preimage: PREIMAGE }));
    proven.mockRejectedValueOnce(new TypeError('Failed to fetch')).mockRejectedValueOnce(new ApiError('Bad Gateway', 502));
    page();
    await press(/pay 100 sats/i);
    expect(onPaid).not.toHaveBeenCalled();
    expect(screen.queryByText(/read this before you pay/i)).toBeNull();
    expect(screen.getByRole('status').textContent).toMatch(/you have paid/i);
    await pass(6_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it('that has paid is believed after a reload too', async () => {
    browserWallet(async () => ({ preimage: PREIMAGE }));
    proven.mockRejectedValueOnce(new TypeError('Failed to fetch'));
    page();
    await press(/pay 100 sats/i);
    cleanup();
    page();
    await pass(0);
    expect(proven).toHaveBeenCalledTimes(2);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it.each([
    [400, true],
    [400, false],
    [422, true],
    [422, false],
  ])('whose proof the server refuses (%s, wallet confirms: %s) ends in the invoice, not in a promise', async (status, asks) => {
    confirms = asks;
    browserWallet(async () => ({ preimage: 'not the proof' }));
    proven.mockRejectedValue(new ApiError('Preimage does not match', status));
    page();
    await press(/pay 100 sats/i);
    await pass(61_000);
    expect(proven).toHaveBeenCalledTimes(1);
    expect(screen.getByText(/browser wallet may have paid/i)).toBeDefined();
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).not.toBeNull();
    said = 'succeeded';
    await pass(16_000);
    expect(onPaid).toHaveBeenCalledWith(secret());
  });

  it.each([[{}], [{ preimage: { hex: PREIMAGE } }], [undefined]])('that gives no proof (%j) may have paid', async (answer) => {
    browserWallet(async () => answer);
    page();
    await press(/pay 100 sats/i);
    expect(proven).not.toHaveBeenCalled();
    expect(screen.getByText(/browser wallet may have paid/i)).toBeDefined();
    expect(codeField()).not.toBeNull();
  });

  it('may have paid when the page was loaded again meanwhile', async () => {
    browserWallet(() => new Promise(() => {}));
    page();
    await press(/pay 100 sats/i);
    cleanup();
    page();
    expect(screen.getByText(/browser wallet may have paid/i)).toBeDefined();
  });
});

describe('an invoice that comes too late', () => {
  /** The visitor waits for a new invoice; `arrive` brings it. */
  async function waitForInvoice() {
    const real = invoiced.getMockImplementation()!;
    let arrive!: () => Promise<void>;
    invoiced.mockImplementationOnce((...a) =>
      new Promise((resolve) => (arrive = async () => {
        resolve(await real(...a));
        await pass(0);
      })),
    );
    await press(/new invoice|pay 100 sats/i);
    return arrive;
  }
  const sendPayment = vi.fn(async () => ({ preimage: PREIMAGE }));

  it('is not paid when the older one has opened the video meanwhile', async () => {
    payableFor = 300;
    const { unmount } = page();
    await press(/pay 100 sats/i);
    said = 'expired';
    await pass(301_000);
    browserWallet(sendPayment);
    const arrive = await waitForInvoice();
    said = 'succeeded';
    await pass(16_000);
    expect(onPaid).toHaveBeenCalledTimes(1);
    unmount();
    await arrive();
    expect(sendPayment).not.toHaveBeenCalled();
  });

  it('is not paid when another tab has paid meanwhile', async () => {
    browserWallet(sendPayment);
    page();
    const arrive = await waitForInvoice();
    const key = 'mm-paywall-token:stream:s:g';
    window.localStorage.setItem(key, 'paid elsewhere');
    await act(async () => void window.dispatchEvent(new StorageEvent('storage', { key, newValue: 'paid elsewhere' })));
    await arrive();
    expect(sendPayment).not.toHaveBeenCalled();
  });

  it('is not paid when the link has ended meanwhile', async () => {
    payableFor = 300;
    page();
    await press(/pay 100 sats/i);
    said = 'expired';
    await pass(301_000);
    browserWallet(sendPayment);
    const arrive = await waitForInvoice();
    said = 'gone';
    await pass(16_000);
    expect(screen.getByRole('alert').textContent).toMatch(/link does not work any more/i);
    await arrive();
    expect(sendPayment).not.toHaveBeenCalled();
  });

  it('is not paid when the broadcast has ended and the page is gone', async () => {
    browserWallet(sendPayment);
    const { unmount } = page();
    const arrive = await waitForInvoice();
    unmount();
    await arrive();
    expect(sendPayment).not.toHaveBeenCalled();
  });
});

describe('a link for one viewer', () => {
  const visibility = vi.spyOn(document, 'visibilityState', 'get');
  beforeEach(() => void visibility.mockReturnValue('visible'));
  const look = (state: 'visible' | 'hidden') => {
    visibility.mockReturnValue(state);
    document.dispatchEvent(new Event('visibilitychange'));
    return pass(0);
  };
  afterAll(() => visibility.mockRestore());

  it('opens only in a tab that somebody looks at', async () => {
    singleUse = true;
    page();
    await press(/pay 100 sats/i);
    await look('hidden');
    said = 'succeeded';
    await pass(30_000);
    expect(onPaid).not.toHaveBeenCalled();
    await look('visible');
    expect(onPaid).toHaveBeenCalledTimes(1);
  });

  it('says that the video is open in another tab', async () => {
    singleUse = true;
    page();
    await press(/pay 100 sats/i);
    const key = 'mm-paywall-token:stream:s:g';
    await act(async () => void window.dispatchEvent(new StorageEvent('storage', { key, newValue: 'paid elsewhere' })));
    expect(onPaid).not.toHaveBeenCalled();
    expect(screen.getByText(/another tab/i)).toBeDefined();
  });

  it('is explained before a browser wallet pays, which may pay without asking', async () => {
    singleUse = true;
    const sendPayment = vi.fn(async () => ({ preimage: PREIMAGE }));
    browserWallet(sendPayment);
    page();
    await press(/pay 100 sats/i);
    expect(sendPayment).not.toHaveBeenCalled();
    expect(screen.getByText(/opens only once/i)).toBeDefined();
    await press(/pay with the browser wallet/i);
    expect(sendPayment).toHaveBeenCalledTimes(1);
    expect(onPaid).toHaveBeenCalledTimes(1);
  });
});

describe('several tabs, and a creator who changes the price', () => {
  it('no tab forgets the invoice of another', async () => {
    const first = page();
    const second = page();
    const [one, two] = screen.getAllByRole('button', { name: /pay 100 sats/i });
    fireEvent.click(one!);
    await pass(0);
    fireEvent.click(two!);
    await pass(0);
    first.unmount();
    second.unmount();
    asked.mockImplementation(async (_s, _g, claim) => ({
      claim_id: claim, status: claim === 'claim-1' ? 'succeeded' : 'pending', amount_sats: 100, expires_at: '',
    }));
    page();
    await pass(0);
    expect(onPaid).toHaveBeenCalledWith(secret(0));
  });

  const paidInAnotherTab = () => {
    const key = 'mm-paywall-token:stream:s:g';
    window.localStorage.setItem(key, 'paid elsewhere');
    return act(async () => void window.dispatchEvent(new StorageEvent('storage', { key, newValue: 'paid elsewhere' })));
  };

  it('a tab with an invoice opens when another has paid', async () => {
    page();
    await press(/pay 100 sats/i);
    await paidInAnotherTab();
    expect(onPaid).toHaveBeenCalledWith('paid elsewhere');
  });

  it('a tab without one does not open by itself: it cannot know whether the link opens only once', async () => {
    page();
    await paidInAnotherTab();
    expect(onPaid).not.toHaveBeenCalled();
    expect(screen.getByText(/paid for this link in another tab/i)).toBeDefined();
    expect(screen.queryByRole('button', { name: /pay/i })).toBeNull();
    await press(/watch here/i);
    expect(onPaid).toHaveBeenCalledWith('paid elsewhere');
    expect(invoiced).not.toHaveBeenCalled();
  });

  it('sells nothing twice to this browser', async () => {
    page();
    window.localStorage.setItem('mm-paywall-token:stream:s:g', 'paid elsewhere');
    await press(/pay 100 sats/i);
    expect(invoiced).not.toHaveBeenCalled();
    expect(onPaid).toHaveBeenCalledWith('paid elsewhere');
  });

  it('says so when the invoice has another price than today, and offers a new one', async () => {
    page();
    await press(/pay 100 sats/i);
    cleanup();
    page(20);
    expect(screen.getByText(/this invoice is for 100 sats/i)).toBeDefined();
    expect(screen.getByRole('button', { name: /new invoice/i })).toBeDefined();
  });
});

describe('two invoices of a link for one viewer', () => {
  /** The second invoice was taken because the time of the first was over. Then the first is paid. */
  beforeEach(async () => {
    singleUse = true;
    payableFor = 300;
    page();
    await press(/pay 100 sats/i);
    said = 'expired';
    await pass(301_000);
    await press(/new invoice/i);
  });
  const status = (claim: string, st: string) => ({ claim_id: claim, status: st, amount_sats: 100, expires_at: '' });
  const sold = () => new ApiError('This link is for one viewer, and it is already paid.', 403);

  it('opens for whoever paid the first, although the second is refused', async () => {
    asked.mockImplementation(async (_s, _g, claim) => {
      if (claim === 'claim-2') throw sold();
      return status(claim, 'succeeded') as never;
    });
    await pass(3_000);
    expect(onPaid.mock.calls).toEqual([[secret(0)]]);
  });

  it('asks again when the answer for the paid one gets lost', async () => {
    let lost = 1;
    asked.mockImplementation(async (_s, _g, claim) => {
      if (claim === 'claim-2') throw sold();
      if (lost-- > 0) throw new TypeError('Failed to fetch');
      return status(claim, 'succeeded') as never;
    });
    cleanup();
    page();
    await pass(0);
    expect(screen.queryByText(/already paid/i)).toBeNull();
    await pass(16_000);
    expect(onPaid.mock.calls).toEqual([[secret(0)]]);
  });

  it('takes the code of the first', async () => {
    asked.mockImplementation(async (_s, _g, claim) => status(claim, 'pending') as never);
    proven.mockImplementation(async (_s, _g, claim) => {
      if (claim === 'claim-2') throw sold();
      return { claim_id: claim, status: 'succeeded' };
    });
    await pass(61_000);
    await enter(PREIMAGE);
    expect(onPaid.mock.calls).toEqual([[secret(0)]]);
  });

  it('shows both when somebody else was faster, for whoever has paid one', async () => {
    said = 'sold';
    await pass(16_000);
    expect(screen.getByRole('alert').textContent).toMatch(/already paid/i);
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(shows('lnbc1u1test2')).toBe(true);
  });
});

describe('what a visitor has to know before paying', () => {
  it('that this browser remembers the payment, but not for a link that opens once', async () => {
    page();
    expect(screen.queryByText(/remembers/i)).toBeNull();
    await press(/pay 100 sats/i);
    expect(screen.getByText(/this browser remembers/i)).toBeDefined();
    cleanup();
    window.localStorage.clear();
    singleUse = true;
    page();
    await press(/pay 100 sats/i);
    expect(screen.queryByText(/remembers/i)).toBeNull();
  });

  it('until when the link works', async () => {
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByText(/lets you in until/i).textContent).toMatch(/2027/);
    expect(screen.queryByText(/opens only once/i)).toBeNull();
  });

  it('that a broadcast can end before the link does', async () => {
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByText(/you can watch until the broadcast ends/i)).toBeDefined();
  });

  it('that this browser forgets the payment when it may not store anything', async () => {
    const blocked = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    page();
    await press(/pay 100 sats/i);
    blocked.mockRestore();
    expect(screen.queryByText(/this browser remembers/i)).toBeNull();
    expect(screen.getByText(/keep this page open until the video starts/i)).toBeDefined();
  });

  it('that a link for one viewer opens only once', async () => {
    singleUse = true;
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByText(/opens only once/i)).toBeDefined();
  });

  it('a wrong clock does not end an invoice', async () => {
    vi.setSystemTime(new Date(START.getTime() + 60 * 60_000));
    page();
    await press(/pay 100 sats/i);
    expect(screen.queryByText(/paid already\?/i)).toBeNull();
    await pass(599_000);
    expect(screen.queryByText(/paid already\?/i)).toBeNull();
    await pass(2_000);
    expect(screen.getByText(/paid already\?/i)).toBeDefined();
  });

  it('is said aloud by a screen reader: the focus follows, and the line changes', async () => {
    confirms = false;
    page();
    await press(/pay 100 sats/i);
    expect(document.activeElement?.textContent).toMatch(/read this before you pay/i);
    await press(/show the invoice/i);
    expect(document.activeElement?.tagName).toBe('H3');
    cleanup();
    window.localStorage.clear();
    confirms = true;
    page();
    expect(document.activeElement).toBe(document.body);
    await press(/pay 100 sats/i);
    const before = screen.getByRole('status').textContent;
    await pass(61_000);
    expect(screen.getByRole('status').textContent).not.toBe(before);
  });
});

describe('the code from the wallet', () => {
  it('that does not fit is refused, and the page goes on', async () => {
    page();
    await press(/pay 100 sats/i);
    await pass(61_000);
    proven.mockRejectedValueOnce(new ApiError("Preimage does not match this claim's payment_hash", 400));
    fireEvent.change(codeField()!, { target: { value: 'ef'.repeat(32) } });
    await press(/check the code/i);
    expect(screen.getByRole('alert').textContent).toMatch(/does not belong to the invoice/i);
    expect(onPaid).not.toHaveBeenCalled();
    said = 'succeeded';
    await pass(3_000);
    expect(onPaid).toHaveBeenCalledTimes(1);
  });
});

it('every refusal is shown in the words of the server', async () => {
  invoiced.mockRejectedValue(new ApiError('This link ends in a few minutes. Ask the creator for a new one before you pay.', 403));
  page();
  await press(/pay 100 sats/i);
  expect(screen.getByRole('alert').textContent).toMatch(/ends in a few minutes/i);
});

it('a server from before this page does not end the invoice at once', async () => {
  const real = invoiced.getMockImplementation()!;
  invoiced.mockImplementation(async (...a) => ({
    ...(await real(...a)), payable_for_secs: undefined, link_ends_at: undefined, single_use: undefined,
  }) as never);
  page();
  await press(/pay 100 sats/i);
  await pass(599_000);
  expect(screen.queryByText(/paid already\?/i)).toBeNull();
  await pass(2_000);
  expect(screen.getByText(/paid already\?/i)).toBeDefined();
  cleanup();
  page();
  expect(shows('lnbc1u1test1')).toBe(true);
});

it('the code for a recording goes to the route for recordings', async () => {
  confirms = false;
  vi.spyOn(viewerApi, 'createRecordingPaywallInvoice').mockImplementation(invoiced.getMockImplementation()!);
  vi.spyOn(viewerApi, 'pollRecordingPaywallStatus').mockResolvedValue({ claim_id: 'claim-1', status: 'pending', amount_sats: 100, expires_at: '' });
  const sent = vi.spyOn(viewerApi, 'submitRecordingPaywallProof').mockResolvedValue({ claim_id: 'claim-1', status: 'succeeded' });
  render(<PaywallSheet kind="recording" targetId="r" grantId="g" priceSats={100} onPaid={onPaid} />);
  await press(/pay 100 sats/i);
  await press(/show the invoice/i);
  await enter(PREIMAGE);
  expect(sent).toHaveBeenCalledWith('r', 'g', 'claim-1', PREIMAGE);
  expect(proven).not.toHaveBeenCalled();
  expect(onPaid).toHaveBeenCalledTimes(1);
});

it('a recording is paid for in the same way, with its own routes', async () => {
  const bought = vi.spyOn(viewerApi, 'createRecordingPaywallInvoice').mockImplementation(invoiced.getMockImplementation()!);
  const looked = vi
    .spyOn(viewerApi, 'pollRecordingPaywallStatus')
    .mockResolvedValue({ claim_id: 'claim-1', status: 'succeeded', amount_sats: 100, expires_at: '' });
  render(<PaywallSheet kind="recording" targetId="r" grantId="g" priceSats={100} onPaid={onPaid} />);
  expect(screen.getByText('This recording costs 100 sats')).toBeDefined();
  await press(/pay 100 sats/i);
  expect(looked).toHaveBeenCalledWith('r', 'g', 'claim-1');
  expect(getPaywallToken('recording', 'r', 'g')).toBe(bought.mock.calls[0]?.[2]);
  expect(invoiced).not.toHaveBeenCalled();
});

it('test money is marked as such', async () => {
  const real = invoiced.getMockImplementation()!;
  invoiced.mockImplementation(async (...a) => ({ ...(await real(...a)), is_mock: true }));
  page();
  await press(/pay 100 sats/i);
  expect(screen.getByText(/test money/i)).toBeDefined();
});

describe('when nothing can be sold', () => {
  it('says that many are paying at the moment', async () => {
    invoiced.mockRejectedValue(new ApiError('Rate limit exceeded', 429, { code: 'MM_RATE_LIMITED' }));
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByRole('alert').textContent).toMatch(/many people are paying.*try again in a minute/i);
  });

  it('says that all places are taken', async () => {
    invoiced.mockRejectedValue(new ApiError('room has reached maximum capacity', 409, { code: 'MM_ROOM_FULL' }));
    page();
    await press(/pay 100 sats/i);
    expect(screen.getByRole('alert').textContent).toMatch(/all places are taken/i);
    expect(screen.getByRole('button', { name: /pay 100 sats/i })).toBeDefined();
  });

  it.each([
    ['gone', true, /link does not work any more/i],
    ['gone', false, /link does not work any more/i],
    ['sold', true, /already paid/i],
    ['sold', false, /already paid/i],
  ] as const)('%s (wallet confirms: %s): no QR code any more, the invoice stays for whoever has paid', async (what, asks, words) => {
    confirms = asks;
    page();
    await press(/pay 100 sats/i);
    if (!asks) await press(/show the invoice/i);
    said = what;
    await pass(16_000);
    expect(screen.getByRole('alert').textContent).toMatch(words);
    expect(screen.queryByRole('img', { name: /qr code/i })).toBeNull();
    expect(shows('lnbc1u1test1')).toBe(true);
    expect(codeField()).toBeNull();
    asked.mockClear();
    await pass(60_000);
    expect(asked).not.toHaveBeenCalled();
  });

  it('a code for a dead link says that the link is dead', async () => {
    confirms = false;
    page();
    await press(/pay 100 sats/i);
    await press(/show the invoice/i);
    proven.mockRejectedValue(new ApiError('paywall claim not found', 404));
    await enter(PREIMAGE);
    expect(screen.getByRole('alert').textContent).toMatch(/link does not work any more/i);
  });
});

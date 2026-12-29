import { describe, expect, it } from 'vitest';
import { invoiceSats, satsFor } from './lightningAmount';

describe('invoiceSats', () => {
  it.each([
    // The examples of BOLT 11, cut after the separator.
    ['lnbc2500u1pvjluez', 250_000],
    ['lnbc20m1pvjluez', 2_000_000],
    ['lnbc25m1pvjluez', 2_500_000],
    ['lnbc9678785340p1pwmna7l', null], // 967,878.534 sats
    // Test networks, capital letters (QR codes) and the prefix of a link.
    ['lntb101850n1pexample', 10_185],
    ['lntbs75u1pexample', 7_500],
    ['lnbcrt10n1pexample', 1],
    ['LNBC2500U1PVJLUEZ', 250_000],
    ['lightning:lnbc2500u1pvjluez', 250_000],
    ['lnbc10p1pexample', null], // a thousandth of a sat
    ['lnbc10000p1pexample', 1],
    ['lnbc21pexample', 200_000_000], // two bitcoins
  ])('%s', (bolt11, sats) => {
    expect(invoiceSats(bolt11)).toBe(sats);
  });

  it.each(['lnbc1pvjluez', '', '1', 'lnbc', 'hello', 'lnmock1sandbox500h0123pp', 'lnbc05u1p', 'lnbc5x1p'])(
    'finds no amount in "%s"',
    (bolt11) => {
      expect(invoiceSats(bolt11)).toBeNull();
    },
  );
});

describe('satsFor', () => {
  it('counts whole sats', () => {
    expect(satsFor(500, 2037)).toBe(10_185);
    expect(satsFor(250, 2037)).toBe(5_093); // 5092.5
    expect(satsFor(101, 2037)).toBe(2_057); // 2057.37
  });
});

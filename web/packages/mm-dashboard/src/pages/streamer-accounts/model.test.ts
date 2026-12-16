import { describe, expect, it } from 'vitest';
import { formatMinor, isMatrixUserId, parseAllowance, parseAmount } from './model';

describe('parseAmount', () => {
  it('reads major units as typed into minor units', () => {
    expect(parseAmount('12.50')).toBe(1250);
    expect(parseAmount('12')).toBe(1200);
    expect(parseAmount('-3')).toBe(-300);
    expect(parseAmount('0.5')).toBe(50);
    expect(parseAmount(' 7.25 ')).toBe(725);
  });

  it('refuses what it cannot read, and zero', () => {
    expect(parseAmount('')).toBeNull();
    expect(parseAmount('abc')).toBeNull();
    expect(parseAmount('1.234')).toBeNull();
    expect(parseAmount('0')).toBeNull();
    expect(parseAmount('-0.00')).toBeNull();
    expect(parseAmount('1e3')).toBeNull();
    expect(parseAmount('12.')).toBeNull();
  });
});

describe('parseAllowance', () => {
  it('reads empty as "use the server setting"', () => {
    expect(parseAllowance('')).toBeNull();
    expect(parseAllowance('   ')).toBeNull();
  });

  it('reads zero as no allowance', () => {
    expect(parseAllowance('0')).toBe(0);
    expect(parseAllowance('0.0')).toBe(0);
    expect(parseAllowance('0.00')).toBe(0);
  });

  it('reads a positive amount into minor units', () => {
    expect(parseAllowance('5')).toBe(500);
    expect(parseAllowance('12.50')).toBe(1250);
  });

  it('refuses negatives and what it cannot read', () => {
    expect(parseAllowance('-5')).toBe('invalid');
    expect(parseAllowance('abc')).toBe('invalid');
    expect(parseAllowance('1.234')).toBe('invalid');
  });
});

describe('formatMinor', () => {
  it('formats minor units with the currency', () => {
    expect(formatMinor(1250, 'eur')).toBe('€12.50');
    expect(formatMinor(-320, 'eur')).toBe('€-3.20');
    expect(formatMinor(100, 'usd')).toBe('$1.00');
    expect(formatMinor(100, '')).toBe('1.00');
  });
});

describe('isMatrixUserId', () => {
  it('checks the id the way the server does', () => {
    expect(isMatrixUserId('@alice:example.org')).toBe(true);
    expect(isMatrixUserId('alice:example.org')).toBe(false);
    expect(isMatrixUserId('@alice')).toBe(false);
    expect(isMatrixUserId('@al ice:example.org')).toBe(false);
    expect(isMatrixUserId(`@${'a'.repeat(250)}:example.org`)).toBe(false);
  });
});

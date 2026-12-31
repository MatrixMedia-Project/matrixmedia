import { useEffect } from 'react';
import { MMError } from '@matrixmedia/client';
import { JOIN_AGAIN_MS, willPass } from '../api/paidButOutside';

/**
 * For somebody who has paid, was watching, and was refused when they came back: what to tell
 * them, and a new try every few seconds. Null for everybody else.
 *
 * Only a refusal of the join counts. A media server that hangs up each time is something else,
 * and asking again and again would not help.
 */
export function usePaidReturn(lost: unknown, paid: boolean, comeBack: () => void): string | null {
  const words = paid && lost instanceof MMError ? willPass(lost) : null;
  useEffect(() => {
    if (!words) return;
    const timer = window.setTimeout(comeBack, JOIN_AGAIN_MS);
    return () => window.clearTimeout(timer);
    // Every refusal is a new object, so this runs once for each.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lost]);
  return words;
}

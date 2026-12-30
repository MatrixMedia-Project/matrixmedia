/**
 * What the refusal of a join means to the person who wants to watch, or null when it is no
 * refusal: a server that does not answer, or no network, says nothing about them.
 *
 * Whoever was removed, blocked or suspended reads the same sentence. It is true for all three,
 * and does not tell anybody that they were blocked.
 */
export function whyRefused(error: unknown, byLink: boolean): string | null {
  switch ((error as { serverCode?: string | null } | null)?.serverCode) {
    case 'MM_NOT_FOUND':
      return byLink
        ? 'This link does not open the broadcast any more.'
        : 'You cannot watch this broadcast any more.';
    case 'MM_FORBIDDEN':
      return 'You cannot watch this broadcast any more.';
    case 'MM_CONTENT_GATED':
    case 'MM_INSUFFICIENT_TIER':
    case 'MM_PERMISSION_DENIED':
    case 'MM_TIER_TOO_LOW':
      return 'This broadcast is for subscribers now.';
    case 'MM_STREAM_ENDED':
      return 'The broadcast has ended.';
    default:
      return null;
  }
}

/** The link's payment does not count (any more): the page asks for a new one. */
export function needsPayment(error: unknown): boolean {
  return (error as { serverCode?: string | null } | null)?.serverCode === 'MM_PAYMENT_REQUIRED';
}

/** Takes the place of the picture when it stopped, and says why. */
export function WhyStopped({ text, onRetry }: { text: string; onRetry: () => void }) {
  return (
    <div className="mm-not-found" role="status">
      <h2 className="mm-not-found__title">{text}</h2>
      <button type="button" className="mm-btn" onClick={onRetry}>
        Try again
      </button>
    </div>
  );
}

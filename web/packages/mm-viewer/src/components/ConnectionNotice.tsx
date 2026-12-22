import type { StreamConnection } from '../hooks/useStreamConnection';

interface Notice {
  text: string;
  error?: boolean;
  canRetry?: boolean;
}

function noticeFor(
  { lk, joinError, paywallSats }: StreamConnection,
  viaLink: boolean,
): Notice | null {
  if (lk.full) return { text: 'The stream is full. Trying again...' };
  if (lk.reconnecting) return { text: 'Reconnecting...' };

  if (joinError) {
    if (joinError.status === 409) {
      return { text: 'The stream is full.', error: true, canRetry: true };
    }
    if (viaLink && joinError.status === 404) {
      return { text: LINK_USED, error: true };
    }
    return {
      text: `Could not join stream: ${joinError.message}`,
      error: true,
      // A refusal stays a refusal; anything else may pass.
      canRetry: ![400, 401, 402, 403, 404, 410].includes(joinError.status),
    };
  }
  if (lk.error) {
    return { text: `Connection error: ${lk.error}`, error: true, canRetry: true };
  }

  switch (lk.stopped) {
    case 'full':
      return { text: 'The stream is full.', error: true, canRetry: true };
    case 'gave-up':
      return { text: 'Could not reconnect.', error: true, canRetry: true };
    case 'refused':
      return { text: viaLink ? LINK_USED : NO_ACCESS, error: true };
    case 'payment':
      // On a share link with a price the paywall itself is on screen.
      return paywallSats === null ? { text: NO_ACCESS, error: true } : null;
    case 'ended':
    case 'closed':
      return {
        text: 'The connection was closed. The stream may have ended.',
        canRetry: true,
      };
    default:
      break;
  }

  if (lk.paused === 'host') return { text: 'The host has paused the stream.' };
  if (lk.paused) return { text: 'The host lost the connection. Waiting for them to come back.' };
  return null;
}

const LINK_USED = 'This link was already used or no longer works.';
const NO_ACCESS = 'You can no longer watch this stream.';

/** What the viewer should know about the connection, with "Try again" where it can help. */
export function ConnectionNotice({
  connection,
  viaLink,
}: {
  connection: StreamConnection;
  /** The page was opened through a share link. */
  viaLink: boolean;
}) {
  const notice = noticeFor(connection, viaLink);
  if (!notice) return null;
  const waiting = connection.lk.reconnecting;
  return (
    <div
      className={
        'mm-connection' +
        (waiting ? ' mm-connection--waiting' : '') +
        (notice.error ? ' mm-connection--error' : '')
      }
      role="status"
    >
      <p>{notice.text}</p>
      {notice.canRetry && (
        <button type="button" className="mm-connection__retry" onClick={connection.retry}>
          Try again
        </button>
      )}
    </div>
  );
}

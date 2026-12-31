import { PAID_BUT_GONE } from '../api/paidButOutside';

/**
 * 404 state for when a stream ID does not exist.
 */
export function StreamNotFound({ paid }: { paid: boolean }) {
  return (
    <div className="mm-not-found">
      <div className="mm-not-found__icon">
        <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5">
          <circle cx="12" cy="12" r="10" />
          <path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3" />
          <line x1="12" y1="17" x2="12.01" y2="17" />
        </svg>
      </div>
      <h2 className="mm-not-found__title">Stream not found</h2>
      <p className="mm-not-found__text">
        {paid ? PAID_BUT_GONE : 'This stream may have ended or the link may be incorrect.'}
      </p>
    </div>
  );
}

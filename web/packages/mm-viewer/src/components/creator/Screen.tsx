import { useState } from 'react';
import type { CreatorPageData, ShownItem } from '../../api/creatorPage';

/** Where a broadcast would play: a picture from it, or else the creator's own, out of focus. */
export function Screen({
  page,
  item,
  isLive = false,
  isSmall = false,
  inNewTab = false,
}: {
  page: CreatorPageData;
  item: ShownItem;
  isLive?: boolean;
  isSmall?: boolean;
  inNewTab?: boolean;
}) {
  const [broken, setBroken] = useState<string[]>([]);
  const own = [item.picture].find((src) => src && !broken.includes(src));
  const src = own ?? (page.picture && !broken.includes(page.picture) ? page.picture : null);
  const inside = (
    <>
      {src && (
        <img
          className={own ? undefined : 'cp-screen__far'}
          src={src}
          alt=""
          onError={() => setBroken((all) => [...all, src])}
        />
      )}
      {isLive && <span className="cp-live">Live</span>}
      {item.watch && <span className="cp-watch">Watch</span>}
    </>
  );
  const className = isSmall ? 'cp-screen cp-screen--small' : 'cp-screen';
  return item.watch ? (
    <a
      className={className}
      href={item.watch}
      aria-label={`Watch ${item.title ?? 'it'}`}
      {...(inNewTab && { target: '_blank', rel: 'noopener' })}
    >
      {inside}
    </a>
  ) : (
    <div className={className}>{inside}</div>
  );
}

import { useEffect, useState } from 'react';
import type { ReactElement } from 'react';
import { getLegalLinks } from '../api/CreatorApiClient';
import type { LegalLinks } from '../api/CreatorApiClient';

export type TermsKind = 'creator' | 'subscriber';

/** Accept only well-formed http(s) URLs; anything else is dropped. */
export function safeTermsUrl(raw: unknown): string | null {
  if (typeof raw !== 'string') return null;
  try {
    const url = new URL(raw.trim());
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null;
  } catch {
    return null;
  }
}

const LABELS: Record<TermsKind, string> = {
  creator: 'Creator terms',
  subscriber: 'Subscriber terms',
};

export function TermsLinks({ show }: { show: readonly TermsKind[] }): ReactElement | null {
  const [links, setLinks] = useState<LegalLinks | null>(null);

  useEffect(() => {
    let cancelled = false;
    getLegalLinks()
      .then((l) => {
        if (!cancelled) setLinks(l);
      })
      .catch(() => {
        /* terms links are optional; render nothing on failure */
      });
    return () => {
      cancelled = true;
    };
  }, []);

  if (!links) return null;
  const items = (['creator', 'subscriber'] as const)
    .filter((k) => show.includes(k))
    .map((k) => ({
      kind: k,
      href: safeTermsUrl(k === 'creator' ? links.creator_terms_url : links.subscriber_terms_url),
    }))
    .filter((i): i is { kind: TermsKind; href: string } => i.href !== null);
  if (items.length === 0) return null;

  return (
    <p className="cc-sub terms-links">
      {items.map((i, idx) => (
        <span key={i.kind}>
          {idx > 0 ? ' · ' : null}
          <a href={i.href} target="_blank" rel="noopener noreferrer">
            {LABELS[i.kind]}
          </a>
        </span>
      ))}
    </p>
  );
}

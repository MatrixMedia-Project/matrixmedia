import { useCallback, useEffect, useRef, useState } from 'react';
import { searchDiscovery, type SearchResult } from '../api/CreatorApiClient';

const SECTIONS: { kind: string; label: string }[] = [
  { kind: 'live', label: 'Live now' },
  { kind: 'creator', label: 'Creators' },
  { kind: 'vod', label: 'Videos' },
  { kind: 'room', label: 'Rooms' },
  { kind: 'category', label: 'Categories' },
];

function resultHref(r: SearchResult): string | null {
  if (r.locked) return null;
  if (r.kind === 'live') return `/_mm/viewer/watch/${encodeURIComponent(r.id)}`;
  if (r.kind === 'vod') return `/_mm/viewer/recording/${encodeURIComponent(r.id)}`;
  return null;
}

function ResultCard({ r }: { r: SearchResult }) {
  const href = resultHref(r);
  const inner = (
    <>
      <strong>{r.title ?? r.host_user_id ?? r.id}</strong>
      <span className="discover-meta">
        {r.host_user_id && <span>{r.host_user_id}</span>}
        {r.category && <span> · {r.category}</span>}
        {r.tags.length > 0 && <span> · {r.tags.map((t) => `#${t}`).join(' ')}</span>}
        <span> · {r.origin_server}</span>
        {r.content_rating === 'mature' && <span> · 18+</span>}
        {r.locked && <span> · 🔒 subscribers</span>}
      </span>
    </>
  );
  return href ? (
    <a className="discover-card" href={href} target="_blank" rel="noreferrer">
      {inner}
    </a>
  ) : (
    <div className="discover-card">{inner}</div>
  );
}

/** Discover (S3): search live broadcasts, VOD, rooms, creators and
 * categories across this server and the federated catalogue. */
export function Discover() {
  const [q, setQ] = useState('');
  const [results, setResults] = useState<SearchResult[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const run = useCallback(async (value: string) => {
    if (!value.trim()) {
      setResults([]);
      setError(null);
      return;
    }
    setLoading(true);
    try {
      const data = await searchDiscovery(value.trim());
      setResults(data.results);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Search failed');
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => void run(q), 250);
    return () => {
      if (timer.current) clearTimeout(timer.current);
    };
  }, [q, run]);

  return (
    <div className="discover-page">
      <h1>Discover</h1>
      <input
        className="discover-input"
        type="search"
        placeholder="Search streams, creators, videos, rooms, categories…"
        value={q}
        onChange={(e) => setQ(e.target.value)}
        aria-label="Search"
      />
      {loading && <p>Searching…</p>}
      {error && <p className="discover-error">{error}</p>}
      {!loading && !error && q.trim() && results.length === 0 && <p>No results.</p>}
      {SECTIONS.map(({ kind, label }) => {
        const items = results.filter((r) => r.kind === kind);
        if (items.length === 0) return null;
        return (
          <section key={kind} className="discover-section">
            <h2>{label}</h2>
            <div className="discover-grid">
              {items.map((r) => (
                <ResultCard key={`${r.kind}:${r.origin_server}:${r.id}`} r={r} />
              ))}
            </div>
          </section>
        );
      })}
    </div>
  );
}

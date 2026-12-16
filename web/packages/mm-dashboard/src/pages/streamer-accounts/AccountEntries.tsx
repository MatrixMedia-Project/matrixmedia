import { useEffect, useState } from 'react';
import { getStreamerAccount } from '../../api/AdminApiClient';
import type { StreamerAccountDetail } from '../../types';
import { DataTable } from '../../components/studio/DataTable';
import { formatMinor } from './model';

const COLUMNS = ['Date', 'Kind', 'Amount', 'Note', 'Who', 'Stream'];

function formatDate(iso: string): string {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

interface Props {
  userId: string;
  /** Bumped by the page after each change it made, so an open row reads its entries again. */
  version: number;
}

/** The newest 50 ledger entries of one account, newest first. */
export function AccountEntries({ userId, version }: Props) {
  const [detail, setDetail] = useState<StreamerAccountDetail | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    void getStreamerAccount(userId)
      .then((d) => { if (live) { setDetail(d); setError(null); } })
      .catch((e: unknown) => { if (live) setError(e instanceof Error ? e.message : 'load failed'); });
    return () => { live = false; };
  }, [userId, version]);

  if (error !== null) {
    return <div className="banner banner-danger" role="alert">Could not load the entries: {error}</div>;
  }
  if (detail === null) return <div className="loading">Loading...</div>;
  const { currency } = detail.account;
  return (
    <DataTable columns={COLUMNS} emptyTitle="No entries yet.">
      {detail.entries.map((e) => (
        <tr key={e.id}>
          <td>{formatDate(e.created_at)}</td>
          <td>{e.kind}</td>
          <td>{formatMinor(e.amount_minor, currency)}</td>
          <td>{e.note ?? '—'}</td>
          <td className="mono">{e.actor ?? '—'}</td>
          <td className="mono">{e.broadcast_id ?? '—'}</td>
        </tr>
      ))}
    </DataTable>
  );
}

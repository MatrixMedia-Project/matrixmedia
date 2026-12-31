import { useMemo } from 'react';
import { encode } from 'uqr';

/** Black on white in every theme: some wallets do not read a dark code. */
export function QrCode({ text, label }: { text: string; label: string }) {
  const code = useMemo(() => {
    try {
      const { data, size } = encode(text, { border: 4 });
      const path = data
        .flatMap((row, y) => row.map((dark, x) => (dark ? `M${x} ${y}h1v1h-1z` : '')))
        .join('');
      return { path, size };
    } catch {
      return null; // too long for a QR code; the text beside it stays
    }
  }, [text]);
  if (!code) return null;
  return (
    <svg
      className="mm-qr"
      role="img"
      aria-label={label}
      viewBox={`0 0 ${code.size} ${code.size}`}
      shapeRendering="crispEdges"
    >
      <rect width="100%" height="100%" fill="#fff" />
      <path d={code.path} fill="#000" />
    </svg>
  );
}

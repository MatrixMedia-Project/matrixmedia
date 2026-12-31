import { useEffect, useId, useRef, type ReactNode } from 'react';

const FOCUSABLE = 'a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled])';

/** A small page over the page. Escape and a tap beside it close it, and the focus goes back. */
export function Sheet({ title, onClose, children }: { title: string; onClose: () => void; children: ReactNode }) {
  const id = useId();
  const box = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    const inside = () => [...(box.current?.querySelectorAll<HTMLElement>(FOCUSABLE) ?? [])];
    (box.current?.querySelector<HTMLElement>('input, textarea') ?? box.current)?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close.current();
      if (e.key !== 'Tab') return;
      const all = inside();
      const [first, last] = [all[0], all[all.length - 1]];
      const at = document.activeElement;
      if (!first || !last) return;
      const isOutside = at !== box.current && !box.current?.contains(at);
      if (isOutside || (e.shiftKey ? at === first || at === box.current : at === last)) {
        e.preventDefault();
        (e.shiftKey ? last : first).focus();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('keydown', onKey);
      before?.focus();
    };
  }, []);

  return (
    <div className="cp-shade" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="cp-sheet" role="dialog" aria-modal="true" aria-labelledby={id} tabIndex={-1} ref={box}>
        <div className="cp-sheet__head">
          <h2 id={id}>{title}</h2>
          <button type="button" className="cp-close" aria-label="Close" onClick={onClose}>
            ✕
          </button>
        </div>
        {children}
      </div>
    </div>
  );
}

/** What went wrong, where people look after pressing a button. */
export function Problem({ text }: { text: string }) {
  return text ? (
    <p role="alert" className="cp-problem">
      {text}
    </p>
  ) : null;
}

export const said = (e: unknown) => (e instanceof Error && e.message ? e.message : 'That did not work. Try again.');

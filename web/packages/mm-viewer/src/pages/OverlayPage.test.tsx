import { describe, it, expect, afterEach, vi, beforeEach } from 'vitest';
import { render, screen, cleanup, act } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import { OverlayPage, parseOverlayEvent } from './OverlayPage';

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  listeners = new Map<string, ((e: MessageEvent) => void)[]>();
  onerror: (() => void) | null = null;
  onopen: (() => void) | null = null;
  url: string;
  constructor(url: string) {
    this.url = url;
    FakeEventSource.instances.push(this);
  }
  addEventListener(kind: string, fn: (e: MessageEvent) => void) {
    this.listeners.set(kind, [...(this.listeners.get(kind) ?? []), fn]);
  }
  emit(kind: string, data: unknown) {
    for (const fn of this.listeners.get(kind) ?? []) {
      fn({ data: JSON.stringify(data) } as MessageEvent);
    }
  }
  close() {}
}

describe('parseOverlayEvent', () => {
  it('accepts well-formed events and rejects junk', () => {
    expect(parseOverlayEvent('{"id":1,"kind":"tip","payload":{}}')?.kind).toBe('tip');
    expect(parseOverlayEvent('not json')).toBeNull();
    expect(parseOverlayEvent('{"kind":"tip"}')).toBeNull();
    expect(parseOverlayEvent('{"id":"x","kind":"tip"}')).toBeNull();
  });
});

describe('OverlayPage', () => {
  beforeEach(() => {
    FakeEventSource.instances = [];
    vi.stubGlobal('EventSource', FakeEventSource);
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  function renderPage() {
    return render(
      <MemoryRouter initialEntries={['/overlay/mm_overlay_abc']}>
        <Routes>
          <Route path="/overlay/:token" element={<OverlayPage />} />
        </Routes>
      </MemoryRouter>,
    );
  }

  it('connects with the URL token and renders a tip alert + supporter', async () => {
    renderPage();
    const src = FakeEventSource.instances[0]!;
    expect(src.url).toBe('/_mm/client/v1/overlay/mm_overlay_abc/events');
    await act(async () => {
      src.emit('tip', {
        id: 7,
        kind: 'tip',
        payload: {
          donor_display_name: 'Bob',
          amount_cents: 500,
          currency: 'usd',
          message: 'Great stream!',
          tier: 'yellow',
        },
        settings: { goal_label: 'New mic', goal_amount_cents: 10000 },
      });
    });
    expect(screen.getByText(/Bob tipped \$5\.00/)).toBeTruthy();
    expect(screen.getByText('Great stream!')).toBeTruthy();
    expect(screen.getByText(/Latest supporters/i)).toBeTruthy();
    expect(screen.getByText(/New mic/)).toBeTruthy();
  });

  it('renders nothing before any event (transparent OBS source)', () => {
    const { container } = renderPage();
    expect(container.querySelector('.mm-overlay-alert')).toBeNull();
    expect(container.querySelector('.mm-overlay-supporters')).toBeNull();
  });
});

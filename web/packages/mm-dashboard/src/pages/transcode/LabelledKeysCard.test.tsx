import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, within } from '@testing-library/react';

vi.mock('../../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/CreatorApiClient')>();
  return {
    ...actual,
    getMyKeys: vi.fn(),
    createMyKey: vi.fn(),
    rotateMyKey: vi.fn(),
    revokeMyKey: vi.fn(),
    // Only for the MyDefaults composition test.
    getMyDefaults: vi.fn(),
    getTranscodeDefault: vi.fn(),
    getCaptionsDefault: vi.fn(),
    getMyIngestKey: vi.fn(),
    getIngestRecording: vi.fn(),
  };
});

import * as api from '../../api/CreatorApiClient';
import { CreatorApiError, type CreatorKeyView } from '../../api/CreatorApiClient';
import { LabelledKeysCard } from './LabelledKeysCard';
import { MyDefaults } from '../MyDefaults';

const m = vi.mocked(api);

const HINT = 'authenticates nothing yet — delegation lands with webhook/analytics phases';
const FULL_HEX = /[0-9a-f]{64}/;
const KEY_A = `mm_live_${'0123456789abcdef'.repeat(4)}`;
const KEY_B = `mm_live_${'fedcba9876543210'.repeat(4)}`;
const KEY_C = `mm_key_${'00112233445566778899aabbccddeeff'.repeat(2)}`;

function view(over: Partial<CreatorKeyView> = {}): CreatorKeyView {
  return {
    id: 'k1',
    label: 'OBS bridge',
    masked_key: 'mm_live_0123…cdef',
    scopes: ['ingest.publish'],
    default_room_id: '!room:example.org',
    plugin_id: null,
    created_at: '2026-12-11T10:00:00Z',
    last_used_at: null,
    expires_at: null,
    revoked: false,
    state: 'active',
    ...over,
  };
}

const STATS = view({
  id: 'k2',
  label: 'Stats tool',
  masked_key: 'mm_key_0011…eeff',
  scopes: ['analytics.read'],
  default_room_id: null,
});

let writeText: ReturnType<typeof vi.fn>;

beforeEach(() => {
  vi.resetAllMocks();
  writeText = vi.fn().mockResolvedValue(undefined);
  Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
});
afterEach(() => {
  cleanup();
  localStorage.clear();
  sessionStorage.clear();
});

const card = () => screen.getByRole('region', { name: 'Labelled keys' });
const row = (label: string) => screen.getByRole('listitem', { name: label });
const dialog = () => screen.getByRole('dialog');
const labelInput = () => screen.getByLabelText('Key label') as HTMLInputElement;
const roomInput = () => screen.queryByLabelText('Ingest room') as HTMLInputElement | null;
const expiryInput = () => screen.getByLabelText('Expires') as HTMLInputElement;
const scopeBox = (scope: string) =>
  screen.getByRole('checkbox', { name: new RegExp(scope.replace('.', '\\.')) }) as HTMLInputElement;
const createButton = () => screen.getByRole('button', { name: 'Create key' });

async function loaded(keys: CreatorKeyView[]) {
  m.getMyKeys.mockResolvedValueOnce({ keys });
  const r = render(<LabelledKeysCard />);
  await waitFor(() => expect(screen.queryByText('Loading…')).toBeNull());
  return r;
}

/** Create an ingest key "OBS bridge" whose reveal is KEY_A, and wait for the settled reveal. */
async function createIngestKey() {
  m.createMyKey.mockResolvedValueOnce({ ...view(), key: KEY_A });
  fireEvent.change(labelInput(), { target: { value: 'OBS bridge' } });
  const room = roomInput();
  if (!room) throw new Error('room field missing');
  fireEvent.change(room, { target: { value: '!room:example.org' } });
  fireEvent.click(createButton());
  await screen.findByText(/Key created\. Copy it now/);
}

describe('LabelledKeysCard list', () => {
  it('renders masked keys only, with label, scopes, room, state, last used and expiry', async () => {
    const { container } = await loaded([
      view({ last_used_at: '2026-12-11T11:00:00Z', expires_at: '2030-01-01T00:00:00Z' }),
      STATS,
    ]);
    const obs = within(row('OBS bridge'));
    expect(obs.getByText('mm_live_0123…cdef')).toBeTruthy();
    expect(obs.getByText('ingest.publish')).toBeTruthy();
    expect(obs.getByText(/!room:example\.org/)).toBeTruthy();
    expect(obs.getByText('Active')).toBeTruthy();
    expect(obs.getByText(/Last used/)).toBeTruthy();
    expect(obs.getByText(/Expires/)).toBeTruthy();
    const stats = within(row('Stats tool'));
    expect(stats.getByText('mm_key_0011…eeff')).toBeTruthy();
    expect(stats.getByText('analytics.read')).toBeTruthy();
    expect(stats.getByText(/Never used/)).toBeTruthy();
    expect(stats.getByText(/No expiry/)).toBeTruthy();
    expect(container.innerHTML).not.toMatch(FULL_HEX);
  });

  it('marks analytics.read rows with the honesty hint, and only those', async () => {
    await loaded([view(), STATS]);
    expect(within(row('Stats tool')).getByText(new RegExp(HINT))).toBeTruthy();
    expect(within(row('OBS bridge')).queryByText(new RegExp(HINT))).toBeNull();
  });

  it('offers Rotate on active rows, Revoke on active and expired rows, nothing on revoked rows', async () => {
    await loaded([
      view(),
      view({ id: 'k3', label: 'Old', state: 'expired', expires_at: '2026-01-01T00:00:00Z' }),
      view({ id: 'k4', label: 'Gone', state: 'revoked', revoked: true }),
    ]);
    const active = within(row('OBS bridge'));
    expect(active.getByRole('button', { name: 'Rotate' })).toBeTruthy();
    expect(active.getByRole('button', { name: 'Revoke' })).toBeTruthy();
    const expired = within(row('Old'));
    expect(expired.getByText('Expired')).toBeTruthy();
    expect(expired.queryByRole('button', { name: 'Rotate' })).toBeNull();
    expect(expired.getByRole('button', { name: 'Revoke' })).toBeTruthy();
    const revoked = within(row('Gone'));
    expect(revoked.getByText('Revoked')).toBeTruthy();
    expect(revoked.queryByRole('button')).toBeNull();
  });

  it('has no delete control anywhere', async () => {
    await loaded([view({ state: 'revoked', revoked: true })]);
    expect(screen.queryByRole('button', { name: /delete/i })).toBeNull();
  });

  it('shows the empty state', async () => {
    await loaded([]);
    expect(screen.getByText('No labelled keys yet.')).toBeTruthy();
  });

  it('shows a load failure and retries', async () => {
    m.getMyKeys.mockRejectedValueOnce(new TypeError('Failed to fetch')).mockResolvedValueOnce({ keys: [view()] });
    render(<LabelledKeysCard />);
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('Failed to fetch'));
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(row('OBS bridge')).toBeTruthy());
  });

  it('says labelled keys are unavailable when the server predates the routes (404)', async () => {
    m.getMyKeys.mockRejectedValueOnce(new CreatorApiError(404, 'HTTP 404'));
    render(<LabelledKeysCard />);
    await screen.findByText('Labelled keys are not available on this server yet.');
    expect(screen.queryByRole('button', { name: 'Create key' })).toBeNull();
  });
});

describe('LabelledKeysCard create form', () => {
  it('offers exactly the two known scopes', async () => {
    await loaded([]);
    const boxes = within(card()).getAllByRole('checkbox');
    expect(boxes).toHaveLength(2);
    expect(scopeBox('ingest.publish')).toBeTruthy();
    expect(scopeBox('analytics.read')).toBeTruthy();
  });

  it('shows and requires the room field only while ingest.publish is ticked', async () => {
    await loaded([]);
    expect(scopeBox('ingest.publish').checked).toBe(true);
    expect(roomInput()?.required).toBe(true);

    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(scopeBox('analytics.read'));
    expect(roomInput()).toBeNull();

    fireEvent.click(scopeBox('ingest.publish'));
    expect(roomInput()?.required).toBe(true);
  });

  it('refuses an ingest key without a room, without calling the server', async () => {
    await loaded([]);
    fireEvent.change(labelInput(), { target: { value: 'OBS bridge' } });
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/needs a room/);
    expect(m.createMyKey).not.toHaveBeenCalled();
  });

  it('creates an ingest key with exactly the contract fields', async () => {
    await loaded([]);
    await createIngestKey();
    expect(m.createMyKey).toHaveBeenCalledWith({
      label: 'OBS bridge',
      scopes: ['ingest.publish'],
      default_room_id: '!room:example.org',
      expires_at: null,
    });
  });

  it('sends a null room for a non-ingest key, even if a room was typed before unticking ingest', async () => {
    await loaded([]);
    m.createMyKey.mockResolvedValueOnce({ ...STATS, key: KEY_C });
    fireEvent.change(labelInput(), { target: { value: '  Stats tool  ' } });
    const room = roomInput();
    if (!room) throw new Error('room field missing');
    fireEvent.change(room, { target: { value: '!stale:example.org' } });
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(scopeBox('analytics.read'));
    fireEvent.click(createButton());
    await screen.findByText(/Key created\. Copy it now/);
    expect(m.createMyKey).toHaveBeenCalledWith({
      label: 'Stats tool',
      scopes: ['analytics.read'],
      default_room_id: null,
      expires_at: null,
    });
  });

  it('sends both scopes in canonical order', async () => {
    await loaded([]);
    m.createMyKey.mockResolvedValueOnce({ ...view({ scopes: ['ingest.publish', 'analytics.read'] }), key: KEY_A });
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(scopeBox('analytics.read'));
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.change(labelInput(), { target: { value: 'Both' } });
    const room = roomInput();
    if (!room) throw new Error('room field missing');
    fireEvent.change(room, { target: { value: '!room:example.org' } });
    fireEvent.click(createButton());
    await screen.findByText(/Key created\. Copy it now/);
    expect(m.createMyKey.mock.calls[0]?.[0].scopes).toEqual(['ingest.publish', 'analytics.read']);
  });

  it('requires a label of 1–80 characters and at least one scope', async () => {
    await loaded([]);
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/label/i);
    fireEvent.change(labelInput(), { target: { value: 'x'.repeat(81) } });
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/label/i);
    fireEvent.change(labelInput(), { target: { value: 'x'.repeat(80) } });
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/at least one scope/);
    expect(m.createMyKey).not.toHaveBeenCalled();
  });

  it('refuses an expiry in the past and sends a future one as an ISO timestamp', async () => {
    await loaded([]);
    fireEvent.change(labelInput(), { target: { value: 'Stats tool' } });
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(scopeBox('analytics.read'));
    fireEvent.change(expiryInput(), { target: { value: '2000-01-01T00:00' } });
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/future/);
    expect(m.createMyKey).not.toHaveBeenCalled();

    m.createMyKey.mockResolvedValueOnce({ ...STATS, key: KEY_C });
    fireEvent.change(expiryInput(), { target: { value: '2099-06-01T12:00' } });
    fireEvent.click(createButton());
    await screen.findByText(/Key created\. Copy it now/);
    expect(m.createMyKey).toHaveBeenCalledWith({
      label: 'Stats tool',
      scopes: ['analytics.read'],
      default_room_id: null,
      expires_at: new Date('2099-06-01T12:00').toISOString(),
    });
  });

  it("shows the server's message when create is refused (e.g. the 25-key cap)", async () => {
    await loaded([]);
    m.createMyKey.mockRejectedValueOnce(
      new CreatorApiError(400, 'at most 25 active keys per creator', 'MM_INVALID_REQUEST'),
    );
    fireEvent.change(labelInput(), { target: { value: 'Stats tool' } });
    fireEvent.click(scopeBox('ingest.publish'));
    fireEvent.click(scopeBox('analytics.read'));
    fireEvent.click(createButton());
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('at most 25 active keys per creator'));
  });
});

describe('LabelledKeysCard reveal', () => {
  it('reveals the full key once after create, lists the new row masked, and copies it', async () => {
    const { container } = await loaded([]);
    await createIngestKey();
    expect(screen.getByText(KEY_A)).toBeTruthy();
    expect(within(row('OBS bridge')).getByText('mm_live_0123…cdef')).toBeTruthy();
    expect(within(row('OBS bridge')).queryByText(KEY_A)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Copy' }));
    await screen.findByText('Copied.');
    expect(writeText).toHaveBeenCalledWith(KEY_A);
    expect(container.innerHTML).toContain(KEY_A);
  });

  it('Hide clears the reveal', async () => {
    const { container } = await loaded([]);
    await createIngestKey();
    fireEvent.click(screen.getByRole('button', { name: 'Hide' }));
    expect(container.innerHTML).not.toMatch(FULL_HEX);
    expect(within(row('OBS bridge')).getByText('mm_live_0123…cdef')).toBeTruthy();
  });

  it('rotate asks first, then replaces the old reveal with the new key', async () => {
    const { container } = await loaded([]);
    await createIngestKey();
    fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Rotate' }));
    expect(dialog()).toBeTruthy();
    expect(m.rotateMyKey).not.toHaveBeenCalled();
    m.rotateMyKey.mockResolvedValueOnce({ ...view({ masked_key: 'mm_live_fedc…3210' }), key: KEY_B });
    fireEvent.click(within(dialog()).getByRole('button', { name: 'Rotate key' }));
    await screen.findByText(/Key rotated\. Copy the new key now/);
    expect(m.rotateMyKey).toHaveBeenCalledWith('k1');
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(container.innerHTML).not.toContain(KEY_A);
    expect(screen.getByText(KEY_B)).toBeTruthy();
    expect(within(row('OBS bridge')).getByText('mm_live_fedc…3210')).toBeTruthy();
  });

  it('a form error does not carry into a confirm dialog', async () => {
    await loaded([view()]);
    fireEvent.click(createButton());
    expect(screen.getByRole('alert').textContent).toMatch(/label/i);
    fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Revoke' }));
    expect(within(dialog()).queryByRole('alert')).toBeNull();
  });

  it('a failed rotate still clears the old reveal and shows the server message', async () => {
    const { container } = await loaded([]);
    await createIngestKey();
    fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Rotate' }));
    m.rotateMyKey.mockRejectedValueOnce(new CreatorApiError(401, 'account suspended', 'MM_FORBIDDEN'));
    fireEvent.click(within(dialog()).getByRole('button', { name: 'Rotate key' }));
    await waitFor(() => expect(within(dialog()).getByRole('alert').textContent).toBe('account suspended'));
    expect(container.innerHTML).not.toMatch(FULL_HEX);
  });

  it('revoke asks first; Cancel sends nothing; confirming revokes, clears the reveal and reloads the list', async () => {
    const { container } = await loaded([]);
    await createIngestKey();
    fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Revoke' }));
    expect(dialog()).toBeTruthy();
    fireEvent.click(within(dialog()).getByRole('button', { name: 'Cancel' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(m.revokeMyKey).not.toHaveBeenCalled();

    fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Revoke' }));
    m.revokeMyKey.mockResolvedValueOnce({ revoked: true });
    m.getMyKeys.mockResolvedValueOnce({ keys: [view({ state: 'revoked', revoked: true })] });
    fireEvent.click(within(dialog()).getByRole('button', { name: 'Revoke' }));
    await screen.findByText('Key revoked.');
    expect(m.revokeMyKey).toHaveBeenCalledWith('k1');
    expect(within(row('OBS bridge')).getByText('Revoked')).toBeTruthy();
    expect(within(row('OBS bridge')).queryByRole('button')).toBeNull();
    expect(container.innerHTML).not.toMatch(FULL_HEX);
  });

  it('unmount drops the reveal: a fresh mount shows the masked list only', async () => {
    await loaded([]);
    await createIngestKey();
    expect(document.body.innerHTML).toContain(KEY_A);
    cleanup();
    expect(document.body.innerHTML).not.toContain(KEY_A);

    m.getMyKeys.mockResolvedValueOnce({ keys: [view()] });
    render(<LabelledKeysCard />);
    await waitFor(() => expect(row('OBS bridge')).toBeTruthy());
    expect(document.body.innerHTML).not.toMatch(FULL_HEX);
  });

  it('never writes to localStorage or sessionStorage across create, copy, rotate, revoke and unmount', async () => {
    const setItem = vi.spyOn(Storage.prototype, 'setItem');
    try {
      await loaded([]);
      await createIngestKey();
      fireEvent.click(screen.getByRole('button', { name: 'Copy' }));
      await screen.findByText('Copied.');

      m.rotateMyKey.mockResolvedValueOnce({ ...view(), key: KEY_B });
      fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Rotate' }));
      fireEvent.click(within(dialog()).getByRole('button', { name: 'Rotate key' }));
      await screen.findByText(/Key rotated\./);

      m.revokeMyKey.mockResolvedValueOnce({ revoked: true });
      m.getMyKeys.mockResolvedValueOnce({ keys: [view({ state: 'revoked', revoked: true })] });
      fireEvent.click(within(row('OBS bridge')).getByRole('button', { name: 'Revoke' }));
      fireEvent.click(within(dialog()).getByRole('button', { name: 'Revoke' }));
      await screen.findByText('Key revoked.');
      cleanup();

      expect(setItem).not.toHaveBeenCalled();
      expect(localStorage.length).toBe(0);
      expect(sessionStorage.length).toBe(0);
    } finally {
      setItem.mockRestore();
    }
  });
});

describe('MyDefaults composition', () => {
  it('places the card directly under the stream key card, which links to it', async () => {
    m.getMyDefaults.mockResolvedValue({ default_stream_min_tier: 0, default_recording_min_tier: 0, ads_enabled: true });
    m.getTranscodeDefault.mockReturnValue(new Promise(() => {}));
    m.getCaptionsDefault.mockReturnValue(new Promise(() => {}));
    m.getIngestRecording.mockResolvedValue({ enabled: false, problem: null });
    m.getMyIngestKey.mockResolvedValue({
      has_key: true,
      masked_key: 'mm_live_9999…0000',
      default_room_id: null,
      created_at: '2026-12-01T00:00:00Z',
      last_used_at: null,
      revoked: false,
    });
    m.getMyKeys.mockResolvedValue({ keys: [] });
    render(<MyDefaults />);
    const link = await screen.findByRole('link', { name: 'Need a separate key for a tool? Labelled keys ↓' });
    const labelled = await screen.findByRole('region', { name: 'Labelled keys' });
    expect(link.getAttribute('href')).toBe(`#${labelled.id}`);
    const ingest = screen.getByRole('region', { name: 'Stream key (encoder ingest)' });
    expect(ingest.nextElementSibling).toBe(labelled);
  });
});

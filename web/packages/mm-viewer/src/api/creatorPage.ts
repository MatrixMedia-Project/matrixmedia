import { clientHeaders } from '@matrixmedia/client';
import { ApiError } from './ViewerApiClient';

const BASE = '/_mm/client/v1';

/** A broadcast or a recording on the page. Times are seconds since 1970. */
export interface ShownItem {
  title: string | null;
  channel: string | null;
  started_at: number;
  duration_secs: number | null;
  /** The tier somebody needs for it. Null: everybody in the channel. */
  tier_level: number | null;
  picture: string | null;
  /** Where it can be watched without an account. */
  watch: string | null;
}

export interface CreatorPageData {
  user_id: string;
  server: string;
  name: string;
  about: string;
  web_page: { url: string; site: string } | null;
  picture: string | null;
  live: ShownItem | null;
  recording: ShownItem | null;
  support: { min_cents: number; max_cents: number } | null;
}

export interface Tier {
  id: string;
  name: string;
  description: string | null;
  tier_level: number;
  price_cents: number;
  currency: string;
  needs_approval: boolean;
}

export interface Membership {
  id: string;
  creator_user_id: string;
  tier_id: string;
  tier_name: string | null;
  tier_level: number | null;
  status: string;
  price_cents: number | null;
  cancel_at_period_end: boolean;
  current_period_end: string | null;
}

export interface Invoice {
  invoice: string;
  amount_cents: number;
  amount_sats: number;
}

// ---- Who is signed in ----

interface Key {
  mm_token: string;
  refresh_token: string;
  user_id: string;
}

/** For this tab alone, and gone with it: it opens everything an app of this person can do. */
const KEY = 'mm.creator-page.key';
let key: Key | null = null;

export function signedInAs(): string | null {
  if (!key) {
    try {
      key = JSON.parse(sessionStorage.getItem(KEY) ?? 'null') as Key | null;
    } catch {
      key = null;
    }
  }
  return key?.user_id ?? null;
}

function keep(next: Key | null): void {
  key = next;
  try {
    if (next) sessionStorage.setItem(KEY, JSON.stringify(next));
    else sessionStorage.removeItem(KEY);
  } catch {
    // No storage here: signed in until the page is loaded again.
  }
}

export function signOut(): void {
  keep(null);
}

export async function signIn(name: string, password: string): Promise<string> {
  const got = await call<Key>('POST', '/auth/password', { name, password });
  keep({ mm_token: got.mm_token, refresh_token: got.refresh_token, user_id: got.user_id });
  return got.user_id;
}

// ---- Requests ----

async function send(method: string, path: string, body?: unknown, token?: string): Promise<Response> {
  const headers: Record<string, string> = { ...clientHeaders(BASE, { platform: 'viewer' }) };
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (token) headers['Authorization'] = `Bearer ${token}`;
  return fetch(`${BASE}${path}`, {
    method,
    headers,
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}

async function read<T>(res: Response): Promise<T> {
  const answer: unknown = res.status === 204 ? null : await res.json().catch(() => null);
  if (res.ok) return answer as T;
  const said = (answer as { message?: unknown } | null)?.message;
  throw new ApiError(typeof said === 'string' && said ? said : 'The server did not answer. Try again.', res.status);
}

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  return read<T>(await send(method, path, body));
}

const signedOut = () => new ApiError('You are signed out. Sign in again.', 401);
let renewal: Promise<void> | null = null;

/** The key after `old`, for the same person. Whoever has signed out in the meantime stays out. */
async function renew(old: Key): Promise<Key> {
  if (key === old) {
    renewal ??= (async () => {
      const res = await send('POST', '/auth/refresh', { refresh_token: old.refresh_token });
      if (key !== old) return;
      if (res.status === 401) return signOut();
      const next = await read<Key>(res);
      if (key === old) keep({ ...old, mm_token: next.mm_token, refresh_token: next.refresh_token });
    })().finally(() => {
      renewal = null;
    });
    await renewal;
  }
  if (!key || key.user_id !== old.user_id) throw signedOut();
  return key;
}

/** As the person who is signed in. A key lasts 15 minutes and is renewed here, once. */
async function asMe<T>(method: string, path: string, body?: unknown): Promise<T> {
  if (!signedInAs() || !key) throw signedOut();
  const mine = key;
  const first = await send(method, path, body, mine.mm_token);
  if (first.status !== 401) return read<T>(first);
  return read<T>(await send(method, path, body, (await renew(mine)).mm_token));
}

// ---- What the page asks for ----

const of = (name: string) => `/creators/${encodeURIComponent(name)}`;

/** `null`: there is no such page. */
export async function getCreatorPage(name: string): Promise<CreatorPageData | null> {
  try {
    return await call<CreatorPageData>('GET', `${of(name)}/page`);
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) return null;
    throw e;
  }
}

/** Without the marks that turn the direction of the text around them. */
const plain = (text: string) => text.replace(/[\u202A-\u202E\u2066-\u2069]/g, '');

/** None on a server without tiers. */
export async function getTiers(userId: string): Promise<Tier[]> {
  try {
    const { tiers } = await call<{ tiers: Tier[] }>('GET', `${of(userId)}/tiers`);
    return tiers.map((t) => ({ ...t, name: plain(t.name), description: t.description && plain(t.description) }));
  } catch (e) {
    if (e instanceof ApiError && e.status !== 0) return [];
    throw e;
  }
}

export async function getTermsUrl(): Promise<string | null> {
  return call<{ subscriber_terms_url: string | null }>('GET', '/legal').then(
    (links) => links.subscriber_terms_url,
    () => null,
  );
}

/** What I have with this creator. */
export interface Mine {
  /** In one of the tiers on the page. */
  member: Membership | null;
  /** In others: one that is not offered any more, or one of a single channel. */
  elsewhere: Membership[];
  /** The tiers I have asked for. */
  asked: string[];
}

export async function getMine(creator: string, tiers: Tier[]): Promise<Mine> {
  const [subs, asked] = await Promise.all([
    asMe<{ subscriptions: Membership[] }>('GET', '/subscriptions'),
    asMe<{ requests: { tier_id: string }[] }>('GET', '/me/tier-requests'),
  ]);
  const here = (id: string) => tiers.some((t) => t.id === id);
  const runs = (s: Membership) => s.status === 'active' || s.status === 'past_due';
  const all = subs.subscriptions.filter((s) => s.creator_user_id === creator && runs(s));
  return {
    member: all.find((s) => here(s.tier_id)) ?? null,
    elsewhere: all.filter((s) => !here(s.tier_id)).map((s) => ({ ...s, tier_name: s.tier_name && plain(s.tier_name) })),
    asked: asked.requests.map((r) => r.tier_id).filter(here),
  };
}

/** Joins a tier. The address of a payment page when it costs something. */
export async function join(tier: Tier, member: Membership | null): Promise<string | null> {
  if (member) {
    await asMe('POST', `/subscriptions/${member.id}/change-tier`, { tier_id: tier.id });
    return null;
  }
  return (await asMe<{ checkout_url: string | null }>('POST', '/subscriptions', { tier_id: tier.id })).checkout_url;
}

export const leave = (member: Membership) => asMe<unknown>('DELETE', `/subscriptions/${member.id}`);
export const ask = (tier: Tier, note: string) => asMe<unknown>('POST', `/tiers/${tier.id}/request`, { note });
export const takeBack = (tier: Tier) => asMe<unknown>('DELETE', `/tiers/${tier.id}/request`);

export const report = (userId: string, reason: string) =>
  asMe<unknown>('POST', '/moderation/report', { target_type: 'user', target_id: userId, reason });

/** An invoice of the creator's own wallet. Needs no account. */
export const support = (name: string, amount_cents: number, message: string) =>
  call<Invoice>('POST', `${of(name)}/support`, { amount_cents, ...(message ? { message } : {}) });

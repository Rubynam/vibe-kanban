// Per-tab `sessionStorage` cache in front of the session-store reads (CAP-8).
// Server RAM is authoritative: this copy can be thrown away at any time, and
// nothing here ever fails a read. Contract: spec 02 `browser-session-cache.md`.

import type {
  GetSessionOutput,
  SearchMode,
  SearchTicketsOutput,
  SessionStatus,
} from 'shared/session-store-types';

/** v2: search pages hold tickets (story 6-1). */
export const CACHE_PREFIX = 'ss:v2:';
/** Older versions: never read, removed on load and on purge. */
export const LEGACY_PREFIXES = ['ss:v1:'];
export const META_KEY = `${CACHE_PREFIX}meta`;
export const LRU_KEY = `${CACHE_PREFIX}lru`;
/** 2 MiB, measured as the UTF-16 length × 2 of the stored values. */
export const DEFAULT_CAP_BYTES = 2 * 1024 * 1024;

export interface CacheMeta {
  store_instance_id: string;
  org_id: string;
  user_id: string;
  /** Σ size of every entry value (meta and LRU list excluded). */
  bytes: number;
}

export interface CachedSearchPage {
  revision: number;
  fetched_at: number;
  output: SearchTicketsOutput;
}

export interface CachedSession {
  revision: number;
  fetched_at: number;
  session: GetSessionOutput;
}

export interface SearchFilters {
  status?: SessionStatus[];
  project_id?: string | null;
}

export interface SearchState {
  query: string;
  mode?: SearchMode;
  filters: SearchFilters;
  cursor: string | null;
  scroll: number;
}

export const searchStateKey = (orgId: string) =>
  `${CACHE_PREFIX}${orgId}:search:state`;
export const searchPagePrefix = (orgId: string) =>
  `${CACHE_PREFIX}${orgId}:search:page:`;
export const searchPageKey = (orgId: string, hash: string) =>
  `${searchPagePrefix(orgId)}${hash}`;
export const sessionKey = (orgId: string, sessionId: string) =>
  `${CACHE_PREFIX}${orgId}:session:${sessionId}`;

/** A broken value in storage: the whole cache is purged and turned off. */
class BadCacheValue extends Error {
  name = 'BadCacheValue';
}

const isObject = (v: unknown): v is Record<string, unknown> =>
  typeof v === 'object' && v !== null && !Array.isArray(v);
const isString = (v: unknown): v is string => typeof v === 'string';
const isNumber = (v: unknown): v is number =>
  typeof v === 'number' && Number.isFinite(v);
const isNullableString = (v: unknown) => v === null || isString(v);

function isMeta(v: unknown): v is CacheMeta {
  return (
    isObject(v) &&
    isString(v.store_instance_id) &&
    isString(v.org_id) &&
    isString(v.user_id) &&
    isNumber(v.bytes) &&
    v.bytes >= 0
  );
}

function isLru(v: unknown): v is string[] {
  return Array.isArray(v) && v.every(isString);
}

function isEntryHeader(v: unknown): v is Record<string, unknown> {
  return isObject(v) && isNumber(v.revision) && isNumber(v.fetched_at);
}

const isStringArray = (v: unknown) => Array.isArray(v) && v.every(isString);

/** The fields the dialog reads: a page short of them would break it. */
function isTicket(v: unknown): boolean {
  return (
    isObject(v) &&
    isString(v.ticket_id) &&
    isString(v.title) &&
    isString(v.status) &&
    isObject(v.content) &&
    isString(v.content.text) &&
    isObject(v.match) &&
    isStringArray(v.match.by) &&
    isStringArray(v.match.matched_keywords) &&
    (v.match.similarity === null || isNumber(v.match.similarity))
  );
}

function isClarification(v: unknown): boolean {
  return (
    isObject(v) &&
    isString(v.reason) &&
    isStringArray(v.ask_for) &&
    Array.isArray(v.candidates) &&
    v.candidates.every(
      (c) =>
        isObject(c) &&
        isString(c.ticket_id) &&
        isString(c.title) &&
        isNumber(c.similarity) &&
        isString(c.snippet)
    ) &&
    (v.status_counts === null || isObject(v.status_counts))
  );
}

function isSearchPage(v: unknown): v is CachedSearchPage {
  if (!isEntryHeader(v) || !isObject(v.output)) return false;
  const o = v.output;
  return (
    Array.isArray(o.items) &&
    o.items.every(isTicket) &&
    isObject(o.page) &&
    typeof o.page.has_more === 'boolean' &&
    isNullableString(o.page.next_cursor) &&
    isObject(o.meta) &&
    isString(o.meta.mode) &&
    isString(o.meta.effective_mode) &&
    (o.clarification === null || isClarification(o.clarification))
  );
}

function isCachedSession(v: unknown): v is CachedSession {
  if (!isEntryHeader(v) || !isObject(v.session)) return false;
  const s = v.session;
  return (
    isObject(s.session) &&
    isString(s.session.session_id) &&
    Array.isArray(s.transitions) &&
    Array.isArray(s.turns) &&
    isNullableString(s.turns_next_cursor)
  );
}

function isSearchFilters(v: unknown): v is SearchFilters {
  return (
    isObject(v) &&
    (v.status === undefined ||
      (Array.isArray(v.status) && v.status.every(isString))) &&
    (v.project_id === undefined || isNullableString(v.project_id))
  );
}

const MODES: readonly unknown[] = ['hybrid', 'keyword', 'paraphrase'];

function isSearchState(v: unknown): v is SearchState {
  return (
    isObject(v) &&
    isString(v.query) &&
    (v.mode === undefined || MODES.includes(v.mode)) &&
    isSearchFilters(v.filters) &&
    isNullableString(v.cursor) &&
    isNumber(v.scroll)
  );
}

const sizeOf = (value: string | null) =>
  value === null ? 0 : value.length * 2;

/** `window.sessionStorage`, or `null` when it is missing or blocked. */
export function defaultSessionStorage(): Storage | null {
  try {
    return typeof window !== 'undefined' && window.sessionStorage
      ? window.sessionStorage
      : null;
  } catch {
    return null;
  }
}

function keysWith(storage: Storage, prefixes: string[]): string[] {
  const keys: string[] = [];
  for (let i = 0; i < storage.length; i++) {
    const key = storage.key(i);
    if (key !== null && prefixes.some((p) => key.startsWith(p))) {
      keys.push(key);
    }
  }
  return keys;
}

const cacheKeys = (storage: Storage) => keysWith(storage, [CACHE_PREFIX]);

/** Removes the keys of older cache versions; never throws. */
function dropLegacy(storage: Storage) {
  try {
    for (const key of keysWith(storage, LEGACY_PREFIXES)) {
      storage.removeItem(key);
    }
  } catch {
    // Left for the next load.
  }
}

/** Removes every `ss:v2:*` key, and older versions'. For logout; never throws. */
export function purge(storage: Storage | null = defaultSessionStorage()) {
  if (!storage) return;
  dropLegacy(storage);
  try {
    for (const key of cacheKeys(storage)) storage.removeItem(key);
  } catch {
    // Nothing more to do: the cache is unusable anyway.
  }
}

/**
 * The cache of one tab. The latest seen revision lives only in this object,
 * so after a reload (a new object) every stored entry counts as fresh.
 */
export class SessionStoreCache {
  private readonly storage: Storage | null;
  private readonly capBytes: number;
  private on: boolean;
  private context: { orgId: string; userId: string } | null = null;
  private latest = 0;
  /** `key@revision` of the entries refetched in the background this view. */
  private readonly refetched = new Set<string>();

  constructor(
    storage: Storage | null = defaultSessionStorage(),
    capBytes: number = DEFAULT_CAP_BYTES
  ) {
    this.storage = storage;
    this.capBytes = capBytes;
    this.on = storage !== null;
    if (storage) dropLegacy(storage);
    this.guard(() => this.load(), undefined);
  }

  /** `false` once storage failed; reads then go straight to the network. */
  get enabled(): boolean {
    return this.on;
  }

  get latestRevision(): number {
    return this.latest;
  }

  /** `true` when the last `useContext` was this org and user. */
  isContext(orgId: string, userId: string): boolean {
    return this.context?.orgId === orgId && this.context.userId === userId;
  }

  /**
   * Forgets the org and user (sign-out): `isContext` is then `false` for
   * every reader, so no answer still in flight is stored.
   */
  releaseContext(): void {
    this.context = null;
    this.latest = 0;
    this.refetched.clear();
  }

  /** Purges everything when the org or user differs from `meta`. */
  useContext(orgId: string, userId: string): void {
    const prev = this.context;
    this.context = { orgId, userId };
    if (prev && (prev.orgId !== orgId || prev.userId !== userId)) {
      this.latest = 0;
      this.refetched.clear();
    }
    this.guard(() => {
      const meta = this.readMeta();
      if (meta && (meta.org_id !== orgId || meta.user_id !== userId)) {
        this.purge();
      }
    }, undefined);
  }

  /**
   * Applies the sync headers of a response: a new store instance purges every
   * key, and the revision raises the latest seen one.
   */
  observe(storeInstance: string, revision: number): void {
    if (revision > this.latest) this.latest = revision;
    const ctx = this.context;
    if (!ctx) return;
    this.guard(() => {
      let meta = this.readMeta();
      if (meta && meta.store_instance_id !== storeInstance) {
        this.purge();
        this.latest = revision;
        meta = null;
      }
      if (!meta) {
        // Purged (e.g. by the exported `purge()`): older revisions no longer apply.
        this.latest = revision;
        const fresh: CacheMeta = {
          store_instance_id: storeInstance,
          org_id: ctx.orgId,
          user_id: ctx.userId,
          bytes: 0,
        };
        this.storage!.setItem(META_KEY, JSON.stringify(fresh));
      }
    }, undefined);
  }

  isStale(entry: { revision: number }): boolean {
    return entry.revision < this.latest;
  }

  /**
   * `true` the first time an entry is due for a background refetch at the
   * current latest revision; `false` after, so a bump causes no refetch storm.
   */
  claimRefetch(key: string): boolean {
    const mark = `${key}@${this.latest}`;
    if (this.refetched.has(mark)) return false;
    this.refetched.add(mark);
    return true;
  }

  getSearchPage(orgId: string, hash: string): CachedSearchPage | null {
    return this.read(searchPageKey(orgId, hash), isSearchPage);
  }

  putSearchPage(orgId: string, hash: string, page: CachedSearchPage): void {
    this.write(searchPageKey(orgId, hash), page);
  }

  getSession(orgId: string, sessionId: string): CachedSession | null {
    return this.read(sessionKey(orgId, sessionId), isCachedSession);
  }

  putSession(orgId: string, sessionId: string, entry: CachedSession): void {
    this.write(sessionKey(orgId, sessionId), entry);
  }

  /** A deleted session: its entry goes, and its hit leaves every cached page. */
  removeSession(orgId: string, sessionId: string): void {
    this.guard(() => {
      const storage = this.storage!;
      this.remove(sessionKey(orgId, sessionId));
      const prefix = searchPagePrefix(orgId);
      for (const key of cacheKeys(storage)) {
        if (!key.startsWith(prefix)) continue;
        const page = this.parse(storage.getItem(key), isSearchPage);
        if (!page) continue;
        const { output } = page;
        const items = output.items.filter((t) => t.ticket_id !== sessionId);
        if (items.length !== output.items.length) {
          this.write(key, { ...page, output: { ...output, items } }, false);
        }
      }
    }, undefined);
  }

  /** Removes one entry (a search page whose refetch answered 404). */
  removeKey(key: string): void {
    this.guard(() => this.remove(key), undefined);
  }

  loadSearchState(orgId: string): SearchState | null {
    return this.read(searchStateKey(orgId), isSearchState);
  }

  saveSearchState(orgId: string, state: SearchState): void {
    const { query, mode, filters, cursor, scroll } = state;
    const clean: SearchState = {
      query,
      ...(mode ? { mode } : {}),
      filters: {
        ...(filters.status ? { status: [...filters.status] } : {}),
        ...(filters.project_id !== undefined
          ? { project_id: filters.project_id }
          : {}),
      },
      cursor,
      // JSON would write NaN or Infinity as null, which fails validation.
      scroll: Number.isFinite(scroll) ? scroll : 0,
    };
    this.write(searchStateKey(orgId), clean);
  }

  /** Removes every `ss:v2:*` key and forgets the latest revision. */
  purge(): void {
    purge(this.storage);
    this.latest = 0;
    this.refetched.clear();
  }

  // --- internals -----------------------------------------------------------

  /** Runs `fn`; any error purges, turns the cache off and yields `fallback`. */
  private guard<T>(fn: () => T, fallback: T): T {
    if (!this.on) return fallback;
    try {
      return fn();
    } catch (err) {
      this.fail(err);
      return fallback;
    }
  }

  private fail(err: unknown): void {
    this.on = false;
    purge(this.storage);
    this.latest = 0;
    // Only the error name: values may hold session text.
    const name = err instanceof Error ? err.name : typeof err;
    console.warn(`session-store cache turned off: ${name}`);
  }

  /** Once per page load: drop orphans and recount the bytes from storage. */
  private load(): void {
    const storage = this.storage!;
    const meta = this.readMeta();
    if (!meta) {
      // Nothing is valid without meta.
      purge(storage);
      return;
    }
    const lru = this.readLru();
    let bytes = 0;
    const present = new Set<string>();
    for (const key of cacheKeys(storage)) {
      if (key === META_KEY || key === LRU_KEY) continue;
      present.add(key);
      bytes += sizeOf(storage.getItem(key));
    }
    // Keys missing from the LRU list count as the oldest.
    const listed = lru.filter((k) => present.has(k));
    const unlisted = [...present].filter((k) => !listed.includes(k));
    this.saveLru([...unlisted, ...listed]);
    this.saveMeta({ ...meta, bytes });
  }

  private parse<T>(
    raw: string | null,
    valid: (v: unknown) => v is T
  ): T | null {
    if (raw === null) return null;
    const value: unknown = JSON.parse(raw);
    if (!valid(value)) throw new BadCacheValue();
    return value;
  }

  private readMeta(): CacheMeta | null {
    return this.parse(this.storage!.getItem(META_KEY), isMeta);
  }

  private readLru(): string[] {
    return this.parse(this.storage!.getItem(LRU_KEY), isLru) ?? [];
  }

  private saveMeta(meta: CacheMeta): void {
    this.storage!.setItem(META_KEY, JSON.stringify(meta));
  }

  private saveLru(lru: string[]): void {
    this.storage!.setItem(LRU_KEY, JSON.stringify(lru));
  }

  private read<T>(key: string, valid: (v: unknown) => v is T): T | null {
    return this.guard(() => {
      if (!this.readMeta()) return null;
      const value = this.parse(this.storage!.getItem(key), valid);
      if (value !== null) {
        const lru = this.readLru().filter((k) => k !== key);
        lru.push(key);
        this.saveLru(lru);
      }
      return value;
    }, null);
  }

  private remove(key: string): void {
    const storage = this.storage!;
    const meta = this.readMeta();
    const size = sizeOf(storage.getItem(key));
    storage.removeItem(key);
    if (!meta) return;
    this.saveLru(this.readLru().filter((k) => k !== key));
    this.saveMeta({ ...meta, bytes: Math.max(0, meta.bytes - size) });
  }

  /**
   * Stores `value`, evicting the oldest keys until everything fits the cap.
   * A value larger than the cap is not stored. Needs `meta`: nothing is
   * written before a response told us the store instance.
   */
  private write(key: string, value: unknown, touch = true): void {
    this.guard(() => {
      const storage = this.storage!;
      const meta = this.readMeta();
      if (!meta) return;
      const json = JSON.stringify(value);
      const size = sizeOf(json);
      const old = storage.getItem(key);
      let data = Math.max(0, meta.bytes - sizeOf(old));
      const stored = this.readLru();
      let at = stored.indexOf(key);
      const lru = stored.filter((k) => k !== key);
      if (old !== null) storage.removeItem(key);
      // Meta and the LRU list count too; meta at its widest `bytes`.
      const overhead = () =>
        sizeOf(JSON.stringify([...lru, key])) +
        sizeOf(JSON.stringify({ ...meta, bytes: this.capBytes }));
      if (size + overhead() > this.capBytes) {
        this.saveLru(lru);
        this.saveMeta({ ...meta, bytes: data });
        return;
      }
      while (lru.length > 0 && data + size + overhead() > this.capBytes) {
        const oldest = lru.shift()!;
        if (at > 0) at -= 1;
        data = Math.max(0, data - sizeOf(storage.getItem(oldest)));
        storage.removeItem(oldest);
      }
      storage.setItem(key, json);
      if (touch || old === null || at < 0) {
        lru.push(key);
      } else {
        // An edit, not a use: the entry keeps its place in the eviction order.
        lru.splice(Math.min(at, lru.length), 0, key);
      }
      this.saveLru(lru);
      this.saveMeta({ ...meta, bytes: data + size });
    }, undefined);
  }
}

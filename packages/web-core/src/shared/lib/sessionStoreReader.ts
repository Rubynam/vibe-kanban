// Session-store reads from the Web UI, through the local server proxy:
// `/api/session-store` + the session-store path, unchanged. The local server
// attaches the user token; the browser never sends `Authorization`. Search
// pages and session detail go through the per-tab cache.

import type {
  GetSessionOutput,
  ListSessionsOutput,
  RelatedSessionsOutput,
  SearchMode,
  SearchTicketsOutput,
  SessionStatus,
} from 'shared/session-store-types';
import { makeLocalApiRequest } from '@/shared/lib/localApiTransport';
import {
  SessionStoreCache,
  searchPageKey,
  sessionKey,
  type SearchState,
} from '@/shared/lib/sessionStoreCache';

export const PROXY_BASE = '/api/session-store';
export const STORE_INSTANCE_HEADER = 'X-Store-Instance';
export const STORE_REVISION_HEADER = 'X-Store-Revision';

export type RequestFn = (path: string, init?: RequestInit) => Promise<Response>;

/** `POST /sessions/search`: pages are always 10 tickets, so no `limit`. */
export interface SearchArgs {
  query: string;
  /** Default `hybrid`. */
  mode?: SearchMode;
  status?: SessionStatus[];
  project_id?: string;
  cursor?: string;
  /** 0–2: how many clarifying questions were answered. */
  clarify_round?: number;
}

export interface ListArgs {
  status?: SessionStatus[];
  project_id?: string;
  limit?: number;
  cursor?: string;
}

export interface GetArgs {
  turns_limit?: number;
  turns_cursor?: string;
}

export interface RelatedArgs {
  status?: SessionStatus[];
  project_id?: string;
  limit?: number;
}

export interface ReadResult<T> {
  data: T;
  fromCache: boolean;
  /**
   * Set when a stale cached value was returned: the background refetch. It
   * resolves to the fresh data, or `null` when the refetch failed or the
   * entry is gone (404). It never rejects.
   */
  revalidated?: Promise<T | null>;
}

/** A non-2xx answer. Carries the status and the API error code, if any. */
export class SessionStoreRequestError extends Error {
  name = 'SessionStoreRequestError';
  constructor(
    readonly status: number,
    readonly code: string | null
  ) {
    super(`session-store request failed with ${status}`);
  }
}

// cyrb53 (public domain): a fast 53-bit string hash.
export function cyrb53(text: string, seed = 0): number {
  let h1 = 0xdeadbeef ^ seed;
  let h2 = 0x41c6ce57 ^ seed;
  for (let i = 0; i < text.length; i++) {
    const ch = text.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507);
  h1 ^= Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507);
  h2 ^= Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return 4294967296 * (2097151 & h2) + (h1 >>> 0);
}

/** An empty status filter is the same as none, and is never sent. */
const statusFilter = (status?: SessionStatus[]) =>
  status && status.length > 0 ? status : undefined;

/** The search arguments the request sends, and the page hash covers. */
function searchBody(args: SearchArgs): SearchArgs {
  return {
    query: args.query,
    mode: args.mode,
    status: statusFilter(args.status),
    project_id: args.project_id,
    cursor: args.cursor,
    clarify_round: args.clarify_round,
  };
}

/** The page key: cyrb53 of the canonical JSON of the search arguments. */
export function searchPageHash(args: SearchArgs): string {
  const status = statusFilter(args.status);
  const canonical = JSON.stringify([
    args.query,
    args.mode ?? 'hybrid',
    status ? [...status].sort() : null,
    args.project_id ?? null,
    args.cursor ?? null,
    args.clarify_round ?? 0,
  ]);
  return cyrb53(canonical).toString(36);
}

interface SyncHeaders {
  instance: string;
  revision: number;
}

function syncHeaders(res: Response): SyncHeaders | null {
  const instance = res.headers.get(STORE_INSTANCE_HEADER);
  const revision = res.headers.get(STORE_REVISION_HEADER);
  if (!instance || revision === null || !/^\d+$/.test(revision)) return null;
  const value = Number(revision);
  return Number.isSafeInteger(value) ? { instance, revision: value } : null;
}

function query(params: Record<string, string | number | undefined>): string {
  const search = new URLSearchParams();
  for (const [name, value] of Object.entries(params)) {
    if (value !== undefined) search.set(name, String(value));
  }
  const text = search.toString();
  return text ? `?${text}` : '';
}

const segment = encodeURIComponent;

interface Fetched<T> {
  data: T;
  sync: SyncHeaders | null;
}

export interface SessionStoreReaderOptions {
  orgId: string;
  userId: string;
  cache: SessionStoreCache;
  /** Defaults to `makeLocalApiRequest`. */
  request?: RequestFn;
}

/** The reads of one org and user. A new org or user means a new reader. */
export class SessionStoreReader {
  private readonly orgId: string;
  private readonly userId: string;
  private readonly cache: SessionStoreCache;
  private readonly request: RequestFn;

  constructor(options: SessionStoreReaderOptions) {
    this.orgId = options.orgId;
    this.userId = options.userId;
    this.cache = options.cache;
    this.request = options.request ?? makeLocalApiRequest;
  }

  async search(args: SearchArgs): Promise<ReadResult<SearchTicketsOutput>> {
    this.cache.useContext(this.orgId, this.userId);
    const hash = searchPageHash(args);
    const key = searchPageKey(this.orgId, hash);
    const fetchPage = async () => {
      const got = await this.send<SearchTicketsOutput>('/sessions/search', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(searchBody(args)),
      });
      if (got.sync && this.isCurrent()) {
        this.cache.putSearchPage(this.orgId, hash, {
          revision: got.sync.revision,
          fetched_at: Date.now(),
          output: got.data,
        });
      }
      return got.data;
    };

    const cached = this.cache.getSearchPage(this.orgId, hash);
    if (cached) {
      return this.fromCache(cached.output, cached, key, fetchPage);
    }
    return { data: await fetchPage(), fromCache: false };
  }

  async list(args: ListArgs = {}): Promise<ReadResult<ListSessionsOutput>> {
    this.cache.useContext(this.orgId, this.userId);
    const path = `/sessions${query({
      status: statusFilter(args.status)?.join(','),
      project_id: args.project_id,
      limit: args.limit,
      cursor: args.cursor,
    })}`;
    const got = await this.send<ListSessionsOutput>(path);
    return { data: got.data, fromCache: false };
  }

  async get(
    sessionId: string,
    args: GetArgs = {}
  ): Promise<ReadResult<GetSessionOutput>> {
    this.cache.useContext(this.orgId, this.userId);
    // Only the first page of turns is cached.
    const cacheable =
      args.turns_cursor === undefined && args.turns_limit === undefined;
    const path = `/sessions/${segment(sessionId)}${query({
      turns_limit: args.turns_limit,
      turns_cursor: args.turns_cursor,
    })}`;
    const fetchSession = async () => {
      const got = await this.send<GetSessionOutput>(path, {}, sessionId);
      if (cacheable && got.sync && this.isCurrent()) {
        this.cache.putSession(this.orgId, sessionId, {
          revision: got.sync.revision,
          fetched_at: Date.now(),
          session: got.data,
        });
      }
      return got.data;
    };

    const cached = cacheable
      ? this.cache.getSession(this.orgId, sessionId)
      : null;
    if (cached) {
      const key = sessionKey(this.orgId, sessionId);
      return this.fromCache(cached.session, cached, key, fetchSession);
    }
    return { data: await fetchSession(), fromCache: false };
  }

  async related(
    sessionId: string,
    args: RelatedArgs = {}
  ): Promise<ReadResult<RelatedSessionsOutput>> {
    this.cache.useContext(this.orgId, this.userId);
    const path = `/sessions/${segment(sessionId)}/related${query({
      status: statusFilter(args.status)?.join(','),
      project_id: args.project_id,
      limit: args.limit,
    })}`;
    const got = await this.send<RelatedSessionsOutput>(path, {}, sessionId);
    return { data: got.data, fromCache: false };
  }

  loadSearchState(): SearchState | null {
    this.cache.useContext(this.orgId, this.userId);
    return this.cache.loadSearchState(this.orgId);
  }

  saveSearchState(state: SearchState): void {
    this.cache.useContext(this.orgId, this.userId);
    this.cache.saveSearchState(this.orgId, state);
  }

  /**
   * `false` once the shared cache moved to another org or user, e.g. while a
   * request was in flight: its response must not touch the cache then.
   */
  private isCurrent(): boolean {
    return this.cache.isContext(this.orgId, this.userId);
  }

  /** Stale-while-revalidate: one background refetch per entry per view. */
  private fromCache<T>(
    data: T,
    entry: { revision: number },
    key: string,
    refetch: () => Promise<T>
  ): ReadResult<T> {
    if (!this.cache.isStale(entry) || !this.cache.claimRefetch(key)) {
      return { data, fromCache: true };
    }
    const revalidated = refetch().catch((err: unknown) => {
      if (isNotFound(err) && this.isCurrent()) {
        // A search page answering 404 is dropped; a session is handled in `send`.
        this.cache.removeKey(key);
      }
      return null;
    });
    return { data, fromCache: true, revalidated };
  }

  /**
   * One request through the proxy. Any response with both sync headers drives
   * instance and revision sync; a 404 about `sessionId` removes it from the
   * cache.
   */
  private async send<T>(
    path: string,
    init: RequestInit = {},
    sessionId?: string
  ): Promise<Fetched<T>> {
    const url = `${PROXY_BASE}/v1/orgs/${segment(this.orgId)}${path}`;
    const res = await this.request(url, init);
    const sync = syncHeaders(res);
    if (sync && this.isCurrent()) {
      this.cache.observe(sync.instance, sync.revision);
    }
    if (!res.ok) {
      const err = new SessionStoreRequestError(
        res.status,
        await errorCode(res)
      );
      if (isNotFound(err) && sessionId !== undefined && this.isCurrent()) {
        this.cache.removeSession(this.orgId, sessionId);
      }
      throw err;
    }
    return { data: (await res.json()) as T, sync };
  }
}

/**
 * A 404 from the session store itself (`not_found`), not from a missing
 * proxy route or an error page: only that one means "deleted".
 */
function isNotFound(err: unknown): boolean {
  return (
    err instanceof SessionStoreRequestError &&
    err.status === 404 &&
    err.code === 'not_found'
  );
}

async function errorCode(res: Response): Promise<string | null> {
  try {
    // `{"error":{"code":"…","message":"…"}}`
    const body = (await res.json()) as { error?: { code?: unknown } } | null;
    const code = body?.error?.code;
    return typeof code === 'string' ? code : null;
  } catch {
    // No JSON body.
  }
  return null;
}

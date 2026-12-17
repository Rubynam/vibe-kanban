// Session-store sign-in state in the Web UI, and the one reader built from it
// (story 8b-2). Plain logic, no React: the hooks in
// `shared/hooks/sessionStore` are thin over it, and the tests drive it with a
// fake `fetch` and an in-memory `Storage`.
//
// The `/api/session-store/auth/*` routes answer plain JSON, and errors as
// `{"error":{"code","message"}}`, not as `ApiResponse`. No answer holds a token.

import type { QueryClient } from '@tanstack/react-query';
import type {
  SessionStoreAuthStatus,
  SessionStoreInitResponse,
} from 'shared/types';
import { makeLocalApiRequest } from '@/shared/lib/localApiTransport';
import { SessionStoreCache } from '@/shared/lib/sessionStoreCache';
import {
  SessionStoreReader,
  type RequestFn,
} from '@/shared/lib/sessionStoreReader';

export const AUTH_BASE = '/api/session-store/auth';
export const NOT_CONFIGURED_CODE = 'session_store_not_configured';
export const SIGNED_OUT_CODE = 'session_store_signed_out';
export const SESSION_STORE_AUTH_STATUS_KEY = [
  'session-store',
  'auth',
  'status',
] as const;

/** The variables that turn session-store on, named in the "off" state. */
export const SESSION_STORE_ENV_VARS = [
  'SESSION_STORE_URL',
  'SESSION_STORE_API_TOKEN',
  'SESSION_STORE_ORG_ID',
] as const;

/** A non-2xx answer of an auth route, with the envelope's code. */
export class SessionStoreAuthError extends Error {
  name = 'SessionStoreAuthError';
  constructor(
    readonly status: number,
    readonly code: string | null,
    message: string | null
  ) {
    super(message ?? `session-store auth request failed with ${status}`);
  }
}

async function readError(res: Response): Promise<SessionStoreAuthError> {
  let code: string | null = null;
  let message: string | null = null;
  try {
    const body = (await res.json()) as {
      error?: { code?: unknown; message?: unknown };
    } | null;
    if (typeof body?.error?.code === 'string') code = body.error.code;
    if (typeof body?.error?.message === 'string') message = body.error.message;
  } catch {
    // No JSON body.
  }
  return new SessionStoreAuthError(res.status, code, message);
}

async function readJson<T>(res: Response): Promise<T> {
  if (!res.ok) throw await readError(res);
  return (await res.json()) as T;
}

export interface SessionStoreAuthApi {
  init(provider: string, returnTo: string): Promise<SessionStoreInitResponse>;
  /** `null` when session-store is off (503 `session_store_not_configured`). */
  status(): Promise<SessionStoreAuthStatus | null>;
  logout(): Promise<void>;
}

export function createSessionStoreAuthApi(
  request: RequestFn
): SessionStoreAuthApi {
  return {
    async init(provider, returnTo) {
      const res = await request(`${AUTH_BASE}/init`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ provider, return_to: returnTo }),
      });
      return readJson<SessionStoreInitResponse>(res);
    },

    async status() {
      const res = await request(`${AUTH_BASE}/status`, { cache: 'no-store' });
      if (!res.ok) {
        const err = await readError(res);
        if (err.status === 503 && err.code === NOT_CONFIGURED_CODE) {
          return null;
        }
        throw err;
      }
      return (await res.json()) as SessionStoreAuthStatus;
    },

    async logout() {
      const res = await request(`${AUTH_BASE}/logout`, { method: 'POST' });
      if (!res.ok) throw await readError(res);
    },
  };
}

export type SessionStoreAuthState =
  | { kind: 'loading' }
  | { kind: 'off' }
  | { kind: 'signed_out' }
  | {
      kind: 'signed_in';
      orgId: string;
      /** `null` while the store is down after a restart. */
      userId: string | null;
      email: string | null;
    };

/**
 * Maps a status answer to a state: `undefined` is not answered yet, `null` is
 * off.
 */
export function toAuthState(
  status: SessionStoreAuthStatus | null | undefined
): SessionStoreAuthState {
  if (status === undefined) return { kind: 'loading' };
  if (status === null || !status.configured) return { kind: 'off' };
  if (!status.signed_in) return { kind: 'signed_out' };
  return {
    kind: 'signed_in',
    orgId: status.org_id,
    userId: status.user_id,
    email: status.email,
  };
}

/** `true` for a reader error that means the store signed the user out. */
export function isSignedOutAnswer(status: number, code: string | null) {
  return status === 401 && code === SIGNED_OUT_CODE;
}

async function responseCode(res: Response): Promise<string | null> {
  try {
    const body = (await res.clone().json()) as {
      error?: { code?: unknown };
    } | null;
    const code = body?.error?.code;
    return typeof code === 'string' ? code : null;
  } catch {
    return null;
  }
}

export interface SessionStoreSessionOptions {
  cache: SessionStoreCache;
  /** Defaults to `makeLocalApiRequest`. */
  request?: RequestFn;
}

/**
 * The reader of one tab. Holds the one cache, builds at most one reader per
 * org and user, and purges the cache whenever its user is gone.
 */
export class SessionStoreSession {
  readonly cache: SessionStoreCache;
  private readonly signedOutListeners = new Set<() => void>();
  private readonly request: RequestFn;
  private current: {
    orgId: string;
    userId: string;
    reader: SessionStoreReader;
  } | null = null;
  /** The org and user the cache was last used for, across sign-outs. */
  private lastUser: { orgId: string; userId: string } | null = null;

  constructor(options: SessionStoreSessionOptions) {
    this.cache = options.cache;
    this.request = options.request ?? makeLocalApiRequest;
  }

  /**
   * Called after the store signed the user out (and the cache was purged):
   * refetch the status. Returns the unsubscribe.
   */
  subscribeSignedOut(listener: () => void): () => void {
    this.signedOutListeners.add(listener);
    return () => {
      this.signedOutListeners.delete(listener);
    };
  }

  /**
   * The reader for this state: non-null only when signed in with a known
   * user. A different org or user than the last one purges the cache first,
   * so nothing of the previous user is ever read.
   */
  readerFor(state: SessionStoreAuthState): SessionStoreReader | null {
    if (state.kind === 'loading') return this.current?.reader ?? null;
    if (state.kind === 'off' || state.kind === 'signed_out') {
      // Signed out, maybe elsewhere (another tab, the server): nobody owns
      // the cache any more, not even what a reload left in storage.
      this.signOut();
      this.lastUser = null;
      return null;
    }
    if (state.userId === null) {
      // Signed in, but the store is down: no user to read for yet.
      this.current = null;
      return null;
    }
    const { orgId, userId } = state;
    if (this.current?.orgId === orgId && this.current.userId === userId) {
      return this.current.reader;
    }
    if (
      this.lastUser &&
      (this.lastUser.orgId !== orgId || this.lastUser.userId !== userId)
    ) {
      this.cache.purge();
    }
    this.lastUser = { orgId, userId };
    // Also purges when the stored meta belongs to someone else (a reload).
    this.cache.useContext(orgId, userId);
    const reader = new SessionStoreReader({
      orgId,
      userId,
      cache: this.cache,
      request: this.watch(),
    });
    this.current = { orgId, userId, reader };
    return reader;
  }

  /** Sign-out, by the user or by the store: drop the reader and the cache. */
  signOut(): void {
    this.current = null;
    // Released too: a read still in flight must not refill the cache.
    this.cache.releaseContext();
    this.cache.purge();
  }

  /** The reader's requests, watched for `401 session_store_signed_out`. */
  private watch(): RequestFn {
    const base = this.request;
    return async (path, init) => {
      const res = await base(path, init);
      if (
        res.status === 401 &&
        isSignedOutAnswer(res.status, await responseCode(res))
      ) {
        this.signOut();
        for (const listener of [...this.signedOutListeners]) listener();
      }
      return res;
    };
  }
}

let tabSession: SessionStoreSession | null = null;

/** The session of this tab: one cache, shared by every reader. */
export function tabSessionStoreSession(): SessionStoreSession {
  tabSession ??= new SessionStoreSession({ cache: new SessionStoreCache() });
  return tabSession;
}

/**
 * The status answer once the user is signed out, before the server says so:
 * the reader is dropped at once, not at the next refetch.
 */
export function signedOutStatus(
  status: SessionStoreAuthStatus | null | undefined
): SessionStoreAuthStatus | null | undefined {
  if (!status || !status.signed_in) return status;
  return { ...status, signed_in: false, user_id: null, email: null };
}

export type SignInStep =
  /** Not polling, no answer yet, or still signed out with the popup open. */
  | { kind: 'wait' }
  /** Signed in: close the popup and the dialog. */
  | { kind: 'success'; email: string | null }
  /**
   * The popup closed before the sign-in finished: cancelled, or the store
   * refused (e.g. an account outside the organization). Back to the start,
   * with a note; nothing was saved.
   */
  | { kind: 'closed_early' };

/** What the sign-in dialog does on each status answer while it polls. */
export function nextSignInStep(input: {
  polling: boolean;
  status: SessionStoreAuthStatus | null | undefined;
  popupClosed: boolean;
}): SignInStep {
  const { polling, status, popupClosed } = input;
  if (!polling || status === undefined) return { kind: 'wait' };
  if (status?.signed_in) return { kind: 'success', email: status.email };
  if (popupClosed) return { kind: 'closed_early' };
  return { kind: 'wait' };
}

export const POPUP_WATCH_MS = 500;

/**
 * How often the dialog checks whether the popup was closed: only while it
 * polls with a popup to watch; `null` means no interval.
 */
export function popupWatchInterval(
  polling: boolean,
  popup: { closed: boolean } | null
): number | null {
  return polling && popup ? POPUP_WATCH_MS : null;
}

/** Shows the user signed out at once, then asks the server again. */
export function markSessionStoreSignedOut(queryClient: QueryClient) {
  queryClient.setQueryData<SessionStoreAuthStatus | null>(
    SESSION_STORE_AUTH_STATUS_KEY,
    (old) => signedOutStatus(old)
  );
  void queryClient.invalidateQueries({
    queryKey: SESSION_STORE_AUTH_STATUS_KEY,
  });
}

/**
 * After a logout, whether it succeeded or not: this tab must not keep the
 * user's data.
 */
export function afterLogout(
  queryClient: QueryClient,
  session: SessionStoreSession
) {
  session.signOut();
  markSessionStoreSignedOut(queryClient);
}

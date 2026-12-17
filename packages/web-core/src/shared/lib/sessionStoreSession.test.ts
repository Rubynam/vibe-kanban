import { describe, expect, it, vi } from 'vitest';
import { QueryClient } from '@tanstack/react-query';
import type { SessionStoreAuthStatus } from 'shared/types';
import { SessionStoreCache, sessionKey } from './sessionStoreCache';
import type { RequestFn } from './sessionStoreReader';
import {
  SessionStoreAuthError,
  SessionStoreSession,
  POPUP_WATCH_MS,
  SESSION_STORE_AUTH_STATUS_KEY,
  afterLogout,
  createSessionStoreAuthApi,
  popupWatchInterval,
  nextSignInStep,
  signedOutStatus,
  toAuthState,
} from './sessionStoreSession';
import { FakeStorage, ORG, detail } from './sessionStoreTestUtils';

const USER_A = 'aaaaaaaa-0000-4000-8000-000000000001';
const USER_B = 'bbbbbbbb-0000-4000-8000-000000000002';
const INSTANCE = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc';

function json(
  status: number,
  body: unknown,
  headers: Record<string, string> = {}
): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json', ...headers },
  });
}

const envelope = (code: string) => ({ error: { code, message: code } });

function signedIn(
  userId: string | null = USER_A,
  email: string | null = 'a@example.com'
): SessionStoreAuthStatus {
  return {
    configured: true,
    signed_in: true,
    user_id: userId,
    email,
    org_id: ORG,
  };
}

/** A fake fetch: answers by path, records every call. */
function fakeFetch(answer: (path: string, init?: RequestInit) => Response) {
  const calls: { path: string; init?: RequestInit }[] = [];
  const request: RequestFn = async (path, init) => {
    calls.push({ path, init });
    return answer(path, init);
  };
  return { request, calls };
}

/** A proxy that answers every session read with `detail(id)` and sync headers. */
function readsOk(path: string): Response {
  const id = path.split('/').pop()!;
  return json(200, detail(id), {
    'X-Store-Instance': INSTANCE,
    'X-Store-Revision': '1',
  });
}

function cacheKeys(storage: FakeStorage): string[] {
  return Object.keys(storage.dump()).filter((k) => k.startsWith('ss:v1:'));
}

function setup(answer: (path: string, init?: RequestInit) => Response) {
  const storage = new FakeStorage();
  const cache = new SessionStoreCache(storage.asStorage());
  const fetch = fakeFetch(answer);
  const onSignedOut = vi.fn();
  const session = new SessionStoreSession({ cache, request: fetch.request });
  session.subscribeSignedOut(onSignedOut);
  return { storage, cache, fetch, onSignedOut, session };
}

describe('session-store auth api', () => {
  it('Off: a 503 session_store_not_configured is "off", not an error', async () => {
    const { request } = fakeFetch(() =>
      json(503, envelope('session_store_not_configured'))
    );
    const api = createSessionStoreAuthApi(request);
    const status = await api.status();
    expect(status).toBeNull();
    expect(toAuthState(status)).toEqual({ kind: 'off' });

    const { session } = setup(readsOk);
    expect(session.readerFor(toAuthState(status))).toBeNull();
  });

  it('other errors carry the envelope code', async () => {
    const { request } = fakeFetch(() => json(503, envelope('unavailable')));
    const api = createSessionStoreAuthApi(request);
    await expect(api.status()).rejects.toMatchObject({
      status: 503,
      code: 'unavailable',
    });
    await expect(api.logout()).rejects.toBeInstanceOf(SessionStoreAuthError);
  });

  it('init posts provider and return_to and reads the plain JSON answer', async () => {
    const answer = {
      handoff_id: 'h',
      authorize_url: 'https://store/authorize',
      expires_at: '2026-12-17T00:00:00Z',
    };
    const { request, calls } = fakeFetch(() => json(200, answer));
    const api = createSessionStoreAuthApi(request);
    await expect(api.init('github', 'http://x/complete')).resolves.toEqual(
      answer
    );
    expect(calls[0].path).toBe('/api/session-store/auth/init');
    expect(JSON.parse(String(calls[0].init?.body))).toEqual({
      provider: 'github',
      return_to: 'http://x/complete',
    });
  });

  it('maps signed out and signed in answers', () => {
    expect(toAuthState(undefined)).toEqual({ kind: 'loading' });
    expect(toAuthState({ ...signedIn(), signed_in: false })).toEqual({
      kind: 'signed_out',
    });
    expect(toAuthState(signedIn())).toEqual({
      kind: 'signed_in',
      orgId: ORG,
      userId: USER_A,
      email: 'a@example.com',
    });
  });
});

describe('session-store session', () => {
  it('builds one reader per org and user', () => {
    const { session } = setup(readsOk);
    const reader = session.readerFor(toAuthState(signedIn()));
    expect(reader).not.toBeNull();
    expect(session.readerFor(toAuthState(signedIn()))).toBe(reader);
    // Still loading a refetch: keep the reader.
    expect(session.readerFor({ kind: 'loading' })).toBe(reader);
  });

  it('Sign out: no ss:v1:* key remains and the reader is null, even if logout fails', async () => {
    const { storage, session, fetch } = setup((path) =>
      path.endsWith('/logout')
        ? json(503, envelope('unavailable'))
        : readsOk(path)
    );
    const status = signedIn();
    const reader = session.readerFor(toAuthState(status))!;
    await reader.get('s1');
    expect(cacheKeys(storage)).toContain(sessionKey(ORG, 's1'));

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData(SESSION_STORE_AUTH_STATUS_KEY, status);

    const api = createSessionStoreAuthApi(fetch.request);
    await expect(api.logout()).rejects.toBeInstanceOf(SessionStoreAuthError);
    // The logout mutation's `onSettled`, run after the failure.
    afterLogout(queryClient, session);

    expect(cacheKeys(storage)).toEqual([]);
    const cached = queryClient.getQueryData<SessionStoreAuthStatus | null>(
      SESSION_STORE_AUTH_STATUS_KEY
    );
    expect(cached?.signed_in).toBe(false);
    expect(session.readerFor(toAuthState(cached))).toBeNull();
    queryClient.clear();
  });

  it('a read in flight during sign-out leaves no ss:v1:* key', async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const { storage, session } = setup(readsOk);
    const request: RequestFn = async (path) => {
      await gate;
      return readsOk(path);
    };
    const slow = new SessionStoreSession({
      cache: session.cache,
      request,
    });
    const reader = slow.readerFor(toAuthState(signedIn()))!;
    const pending = reader.get('s1');
    slow.signOut();
    release();
    await pending;
    expect(cacheKeys(storage)).toEqual([]);
  });

  it('every signed-out listener fires; an unsubscribed one does not', async () => {
    const { session } = setup(() =>
      json(401, envelope('session_store_signed_out'))
    );
    const first = vi.fn();
    const second = vi.fn();
    const gone = vi.fn();
    session.subscribeSignedOut(first);
    session.subscribeSignedOut(second);
    const unsubscribe = session.subscribeSignedOut(gone);
    unsubscribe();

    const reader = session.readerFor(toAuthState(signedIn()))!;
    await expect(reader.list()).rejects.toBeTruthy();
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(1);
    expect(gone).not.toHaveBeenCalled();
  });

  it('Other user: the cache is purged before the first read', async () => {
    const { storage, session, fetch } = setup(readsOk);
    await session.readerFor(toAuthState(signedIn(USER_A)))!.get('s1');
    expect(cacheKeys(storage)).toContain(sessionKey(ORG, 's1'));

    const readerB = session.readerFor(toAuthState(signedIn(USER_B)))!;
    expect(cacheKeys(storage)).toEqual([]);

    const before = fetch.calls.length;
    const got = await readerB.get('s1');
    expect(got.fromCache).toBe(false);
    expect(fetch.calls.length).toBe(before + 1);
  });

  it('Other user after a reload: stored meta of someone else is purged', async () => {
    const storage = new FakeStorage();
    const first = new SessionStoreSession({
      cache: new SessionStoreCache(storage.asStorage()),
      request: fakeFetch(readsOk).request,
    });
    await first.readerFor(toAuthState(signedIn(USER_A)))!.get('s1');
    expect(cacheKeys(storage)).toContain(sessionKey(ORG, 's1'));

    // A new tab object over the same storage (a reload), signed in as B.
    const second = new SessionStoreSession({
      cache: new SessionStoreCache(storage.asStorage()),
      request: fakeFetch(readsOk).request,
    });
    second.readerFor(toAuthState(signedIn(USER_B)));
    expect(cacheKeys(storage)).toEqual([]);
  });

  it('Signed out by store: a 401 session_store_signed_out purges and refetches', async () => {
    let signedOutByStore = false;
    const { storage, session, onSignedOut } = setup((path) =>
      signedOutByStore
        ? json(401, envelope('session_store_signed_out'))
        : readsOk(path)
    );
    const reader = session.readerFor(toAuthState(signedIn()))!;
    await reader.get('s1');
    expect(cacheKeys(storage).length).toBeGreaterThan(0);

    signedOutByStore = true;
    await expect(reader.list()).rejects.toMatchObject({
      status: 401,
      code: 'session_store_signed_out',
    });
    expect(cacheKeys(storage)).toEqual([]);
    expect(onSignedOut).toHaveBeenCalledTimes(1);
    expect(
      session.readerFor(toAuthState(signedOutStatus(signedIn())))
    ).toBeNull();
  });

  it('another 401 or a proxy 404 leaves the cache alone', async () => {
    let answer: Response | null = null;
    const { storage, session, onSignedOut } = setup(
      (path) => answer ?? readsOk(path)
    );
    const reader = session.readerFor(toAuthState(signedIn()))!;
    await reader.get('s1');
    const keys = cacheKeys(storage);

    answer = json(401, envelope('unauthorized'));
    await expect(reader.list()).rejects.toBeTruthy();
    answer = json(404, envelope('route_not_proxied'));
    await expect(reader.list()).rejects.toBeTruthy();

    expect(cacheKeys(storage)).toEqual(keys);
    expect(onSignedOut).not.toHaveBeenCalled();
  });

  it('Store down: signed in with a null email; no reader without a user id', () => {
    const state = toAuthState(signedIn(null, null));
    expect(state).toEqual({
      kind: 'signed_in',
      orgId: ORG,
      userId: null,
      email: null,
    });
    const { session } = setup(readsOk);
    expect(session.readerFor(state)).toBeNull();
    // With the user known but the email not, the reader is built.
    expect(
      session.readerFor(toAuthState(signedIn(USER_A, null)))
    ).not.toBeNull();
  });

  it('a signed-out status purges what a reload left behind', async () => {
    const storage = new FakeStorage();
    const first = new SessionStoreSession({
      cache: new SessionStoreCache(storage.asStorage()),
      request: fakeFetch(readsOk).request,
    });
    await first.readerFor(toAuthState(signedIn()))!.get('s1');
    expect(cacheKeys(storage).length).toBeGreaterThan(0);

    const second = new SessionStoreSession({
      cache: new SessionStoreCache(storage.asStorage()),
      request: fakeFetch(readsOk).request,
    });
    expect(
      second.readerFor(toAuthState(signedOutStatus(signedIn())))
    ).toBeNull();
    expect(cacheKeys(storage)).toEqual([]);
  });
});

describe('sign-in dialog steps', () => {
  it('watches the popup only while polling with a popup', () => {
    expect(popupWatchInterval(true, { closed: false })).toBe(POPUP_WATCH_MS);
    expect(popupWatchInterval(false, { closed: false })).toBeNull();
    expect(popupWatchInterval(true, null)).toBeNull();
  });

  const signedOut = signedOutStatus(signedIn());

  it('Sign in: a status turning signed_in gives success with the email', () => {
    expect(
      nextSignInStep({ polling: true, status: signedOut, popupClosed: false })
    ).toEqual({ kind: 'wait' });
    expect(
      nextSignInStep({
        polling: true,
        status: signedIn(USER_A, 'a@example.com'),
        popupClosed: false,
      })
    ).toEqual({ kind: 'success', email: 'a@example.com' });
    // Not polling (dialog idle): nothing happens.
    expect(
      nextSignInStep({ polling: false, status: signedIn(), popupClosed: true })
    ).toEqual({ kind: 'wait' });
  });

  it('Popup closed early: closed while signed out goes back with a note', () => {
    expect(
      nextSignInStep({ polling: true, status: signedOut, popupClosed: true })
    ).toEqual({ kind: 'closed_early' });
  });

  it('Wrong org: the store refused, the popup closes; select with the note and no reader', () => {
    // The complete page answered 403: status stays signed out.
    const step = nextSignInStep({
      polling: true,
      status: signedOut,
      popupClosed: true,
    });
    expect(step).toEqual({ kind: 'closed_early' });

    const { session } = setup(readsOk);
    expect(session.readerFor(toAuthState(signedOut))).toBeNull();
  });
});

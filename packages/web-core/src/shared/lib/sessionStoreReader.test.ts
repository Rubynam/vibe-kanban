import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { setLocalApiTransport } from './localApiTransport';
import {
  SessionStoreCache,
  searchPageKey,
  sessionKey,
} from './sessionStoreCache';
import {
  SessionStoreReader,
  SessionStoreRequestError,
  cyrb53,
  searchPageHash,
  type RequestFn,
} from './sessionStoreReader';
import {
  FakeStorage,
  ORG,
  USER,
  detail,
  tickets,
} from './sessionStoreTestUtils';

const INSTANCE = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const OTHER_INSTANCE = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
const BASE = `/api/session-store/v1/orgs/${ORG}`;

interface Reply {
  status?: number;
  body: unknown;
  instance?: string | null;
  revision?: number | null;
}

interface Call {
  path: string;
  init: RequestInit;
}

/** A fake proxy: answers from a queue per path, records every call. */
function fakeProxy() {
  const calls: Call[] = [];
  const replies = new Map<string, Reply[]>();
  const request: RequestFn = async (path, init = {}) => {
    calls.push({ path, init });
    const queue = replies.get(path);
    const reply = queue?.shift();
    if (!reply) throw new Error(`no reply for ${path}`);
    const headers = new Headers({ 'Content-Type': 'application/json' });
    const instance = reply.instance === undefined ? INSTANCE : reply.instance;
    const revision = reply.revision === undefined ? 1 : reply.revision;
    if (instance !== null) headers.set('X-Store-Instance', instance);
    if (revision !== null) headers.set('X-Store-Revision', String(revision));
    return new Response(JSON.stringify(reply.body), {
      status: reply.status ?? 200,
      headers,
    });
  };
  const on = (path: string, ...rs: Reply[]) => {
    replies.set(path, [...(replies.get(path) ?? []), ...rs]);
  };
  return { calls, request, on };
}

const searchBody = (ids: string[]) =>
  tickets(ids, { next: ids.length ? 'next-1' : null });

const notFound = {
  status: 404,
  body: { error: { code: 'not_found', message: 'session not found' } },
};

describe('SessionStoreReader', () => {
  let storage: FakeStorage;
  let proxy: ReturnType<typeof fakeProxy>;
  let warn: ReturnType<typeof vi.spyOn>;

  const reader = (
    cache = new SessionStoreCache(storage.asStorage()),
    orgId = ORG,
    userId = USER
  ) => new SessionStoreReader({ orgId, userId, cache, request: proxy.request });

  beforeEach(() => {
    storage = new FakeStorage();
    proxy = fakeProxy();
    warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  });
  afterEach(() => warn.mockRestore());

  it('cold search: network, page stored with the revision', async () => {
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1']),
      revision: 4,
    });
    const r = await reader().search({ query: 'cache' });
    expect(r).toEqual({ data: searchBody(['s1']), fromCache: false });
    expect(proxy.calls).toHaveLength(1);
    expect(proxy.calls[0].init.method).toBe('POST');
    expect(JSON.parse(String(proxy.calls[0].init.body))).toEqual({
      query: 'cache',
    });
    const stored = JSON.parse(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'cache' }))]
    );
    expect(stored).toMatchObject({ revision: 4, output: searchBody(['s1']) });
    expect(typeof stored.fetched_at).toBe('number');
  });

  it('search sends mode and clarify_round, never limit, and keys pages by both', async () => {
    const args = {
      query: 'login',
      mode: 'paraphrase' as const,
      clarify_round: 1,
      cursor: 'c1',
    };
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    await reader().search(args);
    const sent = JSON.parse(String(proxy.calls[0].init.body));
    expect(sent).toEqual(args);
    expect(sent).not.toHaveProperty('limit');
    const hash = searchPageHash(args);
    expect(hash).not.toBe(searchPageHash({ ...args, mode: 'keyword' }));
    expect(hash).not.toBe(searchPageHash({ ...args, clarify_round: 2 }));
    // Defaults hash as if sent.
    expect(searchPageHash({ query: 'q' })).toBe(
      searchPageHash({ query: 'q', mode: 'hybrid', clarify_round: 0 })
    );
  });

  it('the search state keeps its mode; a bad mode is not loaded', async () => {
    proxy.on(`${BASE}/sessions/search`, { body: searchBody([]) });
    const r1 = reader();
    await r1.search({ query: 'q' });
    const state = {
      query: 'q',
      mode: 'keyword' as const,
      filters: {},
      cursor: null,
      scroll: 0,
    };
    r1.saveSearchState(state);
    expect(r1.loadSearchState()).toEqual(state);
    const key = Object.keys(storage.dump()).find((k) =>
      k.endsWith(':search:state')
    )!;
    storage.setItem(key, JSON.stringify({ ...state, mode: 'bogus' }));
    expect(reader().loadSearchState()).toBeNull();
  });

  it('a reload with the same arguments answers from cache with no request', async () => {
    const args = {
      query: 'cache',
      status: ['running' as const, 'idle' as const],
    };
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1']),
      revision: 9,
    });
    await reader().search(args);
    // A reload: a new cache object over the same storage.
    const r = await reader().search({
      query: 'cache',
      status: ['idle', 'running'],
    });
    expect(r.fromCache).toBe(true);
    expect(r.revalidated).toBeUndefined();
    expect(r.data).toEqual(searchBody(['s1']));
    expect(proxy.calls).toHaveLength(1);
  });

  it('a new store instance purges every key, then stores the response', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
    await reader(cache).get('s1');
    proxy.on(`${BASE}/sessions`, {
      body: { items: [], next_cursor: null },
      instance: OTHER_INSTANCE,
    });
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s2']),
      instance: OTHER_INSTANCE,
    });
    // List is not cached, but its headers still drive the sync.
    await reader(cache).list();
    expect(storage.dump()[sessionKey(ORG, 's1')]).toBeUndefined();
    await reader(cache).search({ query: 'x' });
    expect(JSON.parse(storage.dump()['ss:v2:meta']).store_instance_id).toBe(
      OTHER_INSTANCE
    );
    expect(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'x' }))]
    ).toBeDefined();
  });

  it('a stale entry is returned at once and refetched once in the background', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1']),
      revision: 1,
    });
    await r1.search({ query: 'q' });
    // Related bumps the latest seen revision; it is never cached.
    proxy.on(`${BASE}/sessions/s1/related`, {
      body: { source_session_id: 's1', items: [] },
      revision: 5,
    });
    await r1.related('s1');
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1', 's2']),
      revision: 5,
    });
    const stale = await r1.search({ query: 'q' });
    expect(stale.fromCache).toBe(true);
    expect(stale.data).toEqual(searchBody(['s1']));
    expect(await stale.revalidated).toEqual(searchBody(['s1', 's2']));
    // A second view at the same revision: fresh now, no second refetch.
    const again = await r1.search({ query: 'q' });
    expect(again.data).toEqual(searchBody(['s1', 's2']));
    expect(again.revalidated).toBeUndefined();
    expect(proxy.calls.filter((c) => c.path.endsWith('/search'))).toHaveLength(
      2
    );
  });

  it('a stale entry whose refetch keeps an old revision is refetched only once', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1'), revision: 1 });
    await r1.get('s1');
    proxy.on(`${BASE}/sessions`, {
      body: { items: [], next_cursor: null },
      revision: 3,
    });
    await r1.list();
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1'), revision: 2 });
    const first = await r1.get('s1');
    await first.revalidated;
    const second = await r1.get('s1');
    expect(second.fromCache).toBe(true);
    expect(second.revalidated).toBeUndefined();
    expect(proxy.calls.filter((c) => c.path.endsWith('/s1'))).toHaveLength(2);
  });

  it('a 404 on get removes the session and its hit from every page', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1', 's2']) });
    await r1.search({ query: 'a' });
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s2']) });
    await r1.search({ query: 'b' });
    proxy.on(`${BASE}/sessions/s2?turns_limit=5`, notFound);
    const err = await r1.get('s2', { turns_limit: 5 }).catch((e) => e);
    expect(err).toBeInstanceOf(SessionStoreRequestError);
    expect(err).toMatchObject({ status: 404, code: 'not_found' });
    const a = await r1.search({ query: 'a' });
    expect(a.data.items.map((t) => t.ticket_id)).toEqual(['s1']);
    const b = await r1.search({ query: 'b' });
    expect(b.data.items).toEqual([]);
  });

  it('a 404 on a background refetch removes the cached session', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1'), revision: 1 });
    await r1.get('s1');
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1']),
      revision: 2,
    });
    await r1.search({ query: 'q' });
    proxy.on(`${BASE}/sessions/s1`, { ...notFound, revision: 2 });
    const stale = await r1.get('s1');
    expect(stale.fromCache).toBe(true);
    expect(await stale.revalidated).toBeNull();
    expect(storage.dump()[sessionKey(ORG, 's1')]).toBeUndefined();
    const page = await r1.search({ query: 'q' });
    expect(page.data.items).toEqual([]);
  });

  it('missing sync headers: data returned, nothing cached', async () => {
    for (const missing of [{ instance: null }, { revision: null }]) {
      storage = new FakeStorage();
      proxy.on(`${BASE}/sessions/search`, {
        body: searchBody(['s1']),
        ...missing,
      });
      const r = await reader().search({ query: 'q' });
      expect(r).toEqual({ data: searchBody(['s1']), fromCache: false });
      expect(storage.dump()).toEqual({});
    }
  });

  it('get is cached only without turns_cursor and turns_limit', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    proxy.on(`${BASE}/sessions/s1?turns_cursor=c2`, { body: detail('s1') });
    await reader(cache).get('s1', { turns_cursor: 'c2' });
    expect(storage.dump()[sessionKey(ORG, 's1')]).toBeUndefined();
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
    await reader(cache).get('s1');
    const cached = await reader().get('s1');
    expect(cached).toEqual({ data: detail('s1'), fromCache: true });
  });

  it('list and related send their filters in the query string', async () => {
    proxy.on(
      `${BASE}/sessions?status=idle%2Cfailed&project_id=p1&limit=5&cursor=c1`,
      { body: { items: [], next_cursor: null } }
    );
    proxy.on(`${BASE}/sessions/s1/related?status=done&limit=3`, {
      body: { source_session_id: 's1', items: [] },
    });
    const r = reader();
    const list = await r.list({
      status: ['idle', 'failed'],
      project_id: 'p1',
      limit: 5,
      cursor: 'c1',
    });
    expect(list.fromCache).toBe(false);
    const related = await r.related('s1', { status: ['done'], limit: 3 });
    expect(related.fromCache).toBe(false);
    expect(proxy.calls.every((c) => c.init.method === undefined)).toBe(true);
  });

  it('over the cap: old pages are evicted, reads keep working', async () => {
    const cache = new SessionStoreCache(storage.asStorage(), 6000);
    const r1 = reader(cache);
    for (const q of ['a', 'b', 'c', 'd', 'e']) {
      proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1', 's2']) });
      const res = await r1.search({ query: q });
      expect(res.data.items).toHaveLength(2);
    }
    const total = Object.values(storage.dump()).reduce(
      (sum, v) => sum + v.length * 2,
      0
    );
    expect(total).toBeLessThanOrEqual(6000);
    expect(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'a' }))]
    ).toBeUndefined();
    expect(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'e' }))]
    ).toBeDefined();
  });

  it('quota or broken storage: purge, cache off, the call still succeeds', async () => {
    storage.quotaBytes = 50;
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    expect((await r1.search({ query: 'q' })).data).toEqual(searchBody(['s1']));
    expect(cache.enabled).toBe(false);
    expect(storage.dump()).toEqual({});
    const again = await r1.search({ query: 'q' });
    expect(again.fromCache).toBe(false);

    const blocked = new FakeStorage();
    blocked.broken = true;
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    const r2 = reader(new SessionStoreCache(blocked.asStorage()));
    expect((await r2.search({ query: 'q' })).fromCache).toBe(false);

    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    const r3 = reader(new SessionStoreCache(null));
    expect((await r3.search({ query: 'q' })).data).toEqual(searchBody(['s1']));

    storage = new FakeStorage();
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    await reader().search({ query: 'q' });
    const key = searchPageKey(ORG, searchPageHash({ query: 'q' }));
    storage.setItem(key, '{broken');
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    const fallback = await reader().search({ query: 'q' });
    expect(fallback).toEqual({ data: searchBody(['s1']), fromCache: false });
    expect(storage.dump()).toEqual({});
  });

  it('an org or user switch purges before any read', async () => {
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    await reader().search({ query: 'q' });
    proxy.on(`/api/session-store/v1/orgs/org-2/sessions/search`, {
      body: searchBody([]),
    });
    const other = reader(undefined, 'org-2');
    const r = await other.search({ query: 'q' });
    expect(r.fromCache).toBe(false);
    expect(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'q' }))]
    ).toBeUndefined();

    proxy.on(`/api/session-store/v1/orgs/org-2/sessions/search`, {
      body: searchBody([]),
    });
    const r2 = await reader(undefined, 'org-2', 'user-2').search({
      query: 'q',
    });
    expect(r2.fromCache).toBe(false);
    expect(JSON.parse(storage.dump()['ss:v2:meta']).user_id).toBe('user-2');
  });

  it('saves and restores the search state across a reload', async () => {
    proxy.on(`${BASE}/sessions`, { body: { items: [], next_cursor: null } });
    const r1 = reader();
    await r1.list();
    const state = {
      query: 'cache',
      filters: { status: ['idle' as const] },
      cursor: 'c1',
      scroll: 42,
    };
    r1.saveSearchState(state);
    expect(reader().loadSearchState()).toEqual(state);
  });

  it('a response that lands after an org or user switch is not cached', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    const slow: RequestFn = async (path, init) => {
      await gate;
      return proxy.request(path, init);
    };
    const a = new SessionStoreReader({
      orgId: ORG,
      userId: USER,
      cache,
      request: slow,
    });
    const pending = a.search({ query: 'q' });
    // Another user takes over the shared cache while the request is in flight.
    reader(cache, ORG, 'user-2').loadSearchState();
    release();
    expect((await pending).data).toEqual(searchBody(['s1']));
    expect(storage.dump()).toEqual({});

    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
    const slowGet = a.get('s1');
    reader(cache, 'org-2', USER).loadSearchState();
    await slowGet;
    expect(storage.dump()).toEqual({});
  });

  it('a 404 without the not_found code keeps the cached entries', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    await r1.search({ query: 'q' });
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
    await r1.get('s1');
    const before = storage.dump();
    proxy.on(
      `${BASE}/sessions/s1?turns_limit=5`,
      { status: 404, body: '<html>Not Found</html>' },
      { status: 404, body: { error: { code: 'other', message: 'x' } } }
    );
    proxy.on(`${BASE}/sessions/s1/related`, {
      status: 404,
      body: 'no route',
      instance: null,
      revision: null,
    });
    for (const call of [
      () => r1.get('s1', { turns_limit: 5 }),
      () => r1.get('s1', { turns_limit: 5 }),
      () => r1.related('s1'),
    ]) {
      const err = await call().catch((e) => e);
      expect(err).toMatchObject({ status: 404 });
      expect(err.code).not.toBe('not_found');
    }
    expect(storage.dump()[sessionKey(ORG, 's1')]).toBe(
      before[sessionKey(ORG, 's1')]
    );
    const page = await r1.search({ query: 'q' });
    expect(page.data.items).toHaveLength(1);
  });

  it('a stale page whose refetch answers not_found is dropped', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/search`, {
      body: searchBody(['s1']),
      revision: 1,
    });
    await r1.search({ query: 'q' });
    proxy.on(`${BASE}/sessions`, {
      body: { items: [], next_cursor: null },
      revision: 4,
    });
    await r1.list();
    proxy.on(`${BASE}/sessions/search`, { ...notFound, revision: 4 });
    const stale = await r1.search({ query: 'q' });
    expect(stale.fromCache).toBe(true);
    expect(await stale.revalidated).toBeNull();
    expect(
      storage.dump()[searchPageKey(ORG, searchPageHash({ query: 'q' }))]
    ).toBeUndefined();
  });

  it('a not_found from related removes the session and its hits', async () => {
    const cache = new SessionStoreCache(storage.asStorage());
    const r1 = reader(cache);
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1', 's2']) });
    await r1.search({ query: 'q' });
    proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
    await r1.get('s1');
    proxy.on(`${BASE}/sessions/s1/related`, notFound);
    const err = await r1.related('s1').catch((e) => e);
    expect(err).toMatchObject({ status: 404, code: 'not_found' });
    expect(storage.dump()[sessionKey(ORG, 's1')]).toBeUndefined();
    const page = await r1.search({ query: 'q' });
    expect(page.data.items.map((t) => t.ticket_id)).toEqual(['s2']);
  });

  it('sends only the hashed search fields, and never an empty status', async () => {
    proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
    proxy.on(`${BASE}/sessions`, { body: { items: [], next_cursor: null } });
    proxy.on(`${BASE}/sessions/s1/related`, {
      body: { source_session_id: 's1', items: [] },
    });
    const r1 = reader();
    const args = { query: 'q', status: [], limit: 5, extra: 'x' };
    await r1.search(args);
    // `limit` is not a search field any more: the session store rejects it.
    expect(JSON.parse(String(proxy.calls[0].init.body))).toEqual({
      query: 'q',
    });
    expect(searchPageHash({ query: 'q', status: [] })).toBe(
      searchPageHash({ query: 'q' })
    );
    await r1.list({ status: [] });
    await r1.related('s1', { status: [] });
    expect(proxy.calls.map((c) => c.path).slice(1)).toEqual([
      `${BASE}/sessions`,
      `${BASE}/sessions/s1/related`,
    ]);
  });

  it('the page hash is canonical over its arguments', () => {
    expect(
      searchPageHash({ query: 'q', status: ['running', 'idle'], limit: 5 })
    ).toBe(
      searchPageHash({ limit: 5, status: ['idle', 'running'], query: 'q' })
    );
    expect(searchPageHash({ query: 'q' })).not.toBe(
      searchPageHash({ query: 'q', cursor: 'c' })
    );
    expect(cyrb53('a')).not.toBe(cyrb53('b'));
    expect(Number.isSafeInteger(cyrb53('anything'))).toBe(true);
  });

  it('goes through makeLocalApiRequest, never sends Authorization nor stores secrets', async () => {
    const seen: Call[] = [];
    setLocalApiTransport({
      request: (path, init = {}) => {
        seen.push({ path, init });
        return proxy.request(path, init);
      },
      openWebSocket: () => {
        throw new Error('unused');
      },
    });
    try {
      const cache = new SessionStoreCache(storage.asStorage());
      const r1 = new SessionStoreReader({ orgId: ORG, userId: USER, cache });
      proxy.on(`${BASE}/sessions/search`, { body: searchBody(['s1']) });
      proxy.on(`${BASE}/sessions/s1`, { body: detail('s1') });
      proxy.on(`${BASE}/sessions`, { body: { items: [], next_cursor: null } });
      proxy.on(`${BASE}/sessions/s1/related`, {
        body: { source_session_id: 's1', items: [] },
      });
      await r1.search({ query: 'q' });
      await r1.get('s1');
      await r1.list();
      await r1.related('s1');
      r1.saveSearchState({ query: 'q', filters: {}, cursor: null, scroll: 0 });
    } finally {
      setLocalApiTransport(null);
    }
    expect(seen.map((c) => c.path)).toEqual([
      `${BASE}/sessions/search`,
      `${BASE}/sessions/s1`,
      `${BASE}/sessions`,
      `${BASE}/sessions/s1/related`,
    ]);
    for (const { init } of seen) {
      const headers = new Headers(init.headers);
      expect(headers.has('Authorization')).toBe(false);
    }
    const values = Object.values(storage.dump());
    expect(values.length).toBeGreaterThan(3);
    for (const value of values) {
      expect(value).not.toMatch(/sst_|Bearer|token/i);
    }
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  CACHE_PREFIX,
  LRU_KEY,
  META_KEY,
  SessionStoreCache,
  purge,
  searchPageKey,
  sessionKey,
  type CachedSearchPage,
} from './sessionStoreCache';
import {
  FakeStorage,
  ORG,
  USER,
  detail,
  tickets,
} from './sessionStoreTestUtils';

const INSTANCE = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';

function page(ids: string[], revision = 1, text?: string): CachedSearchPage {
  return { revision, fetched_at: 1, output: tickets(ids, { text }) };
}

function ready(storage: FakeStorage, cap?: number): SessionStoreCache {
  const cache = new SessionStoreCache(storage.asStorage(), cap);
  cache.useContext(ORG, USER);
  cache.observe(INSTANCE, 1);
  return cache;
}

const bytesOf = (storage: FakeStorage) =>
  Object.entries(storage.dump())
    .filter(([k]) => k !== META_KEY && k !== LRU_KEY)
    .reduce((sum, [, v]) => sum + v.length * 2, 0);

const meta = (storage: FakeStorage) => JSON.parse(storage.dump()[META_KEY]);
const lru = (storage: FakeStorage) => JSON.parse(storage.dump()[LRU_KEY]);

describe('SessionStoreCache', () => {
  it('a v2 page short of what the dialog reads is broken: purged, cache off', () => {
    const storage = new FakeStorage();
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const good = page(['s1']);
    const broken = [
      { ...good.output, items: [{ ticket_id: 's1' }] },
      { ...good.output, clarification: {} },
      { ...good.output, page: { next_cursor: null } },
    ];
    for (const output of broken) {
      const cache = ready(storage);
      storage.setItem(
        searchPageKey(ORG, 'h'),
        JSON.stringify({ ...good, output })
      );
      expect(cache.getSearchPage(ORG, 'h')).toBeNull();
      expect(cache.enabled).toBe(false);
    }
    warn.mockRestore();
  });

  it('W4: keys of the v1 cache are ignored and removed', () => {
    const storage = new FakeStorage();
    const v1 = 'ss:v1:' + ORG + ':search:page:h';
    storage.setItem('ss:v1:meta', '{"old":true}');
    storage.setItem(v1, '{"hits":[]}');
    storage.setItem('other', 'kept');
    const cache = ready(storage);
    expect(cache.enabled).toBe(true);
    expect(cache.getSearchPage(ORG, 'h')).toBeNull();
    const keys = Object.keys(storage.dump());
    expect(keys.filter((k) => k.startsWith('ss:v1:'))).toEqual([]);
    expect(keys).toContain('other');
    storage.setItem(v1, '{}');
    purge(storage.asStorage());
    expect(Object.keys(storage.dump())).toEqual(['other']);
  });

  let warn: ReturnType<typeof vi.spyOn>;
  beforeEach(() => {
    warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  });
  afterEach(() => warn.mockRestore());

  it('writes nothing before a response named the store instance', () => {
    const storage = new FakeStorage();
    const cache = new SessionStoreCache(storage.asStorage());
    cache.useContext(ORG, USER);
    cache.putSearchPage(ORG, 'h', page(['s1']));
    expect(storage.dump()).toEqual({});
  });

  it('stores entries with meta, LRU and a byte count', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    cache.putSearchPage(ORG, 'h', page(['s1']));
    cache.putSession(ORG, 's1', {
      revision: 1,
      fetched_at: 1,
      session: detail('s1'),
    });
    expect(cache.getSearchPage(ORG, 'h')).toEqual(page(['s1']));
    expect(cache.getSession(ORG, 's1')?.session).toEqual(detail('s1'));
    expect(meta(storage)).toEqual({
      store_instance_id: INSTANCE,
      org_id: ORG,
      user_id: USER,
      bytes: bytesOf(storage),
    });
    expect(JSON.parse(storage.dump()[LRU_KEY])).toEqual([
      searchPageKey(ORG, 'h'),
      sessionKey(ORG, 's1'),
    ]);
  });

  it('recounts the bytes from storage once per page load', () => {
    const storage = new FakeStorage();
    ready(storage).putSearchPage(ORG, 'h', page(['s1']));
    const m = meta(storage);
    storage.setItem(META_KEY, JSON.stringify({ ...m, bytes: 999999 }));
    new SessionStoreCache(storage.asStorage());
    expect(meta(storage).bytes).toBe(bytesOf(storage));
  });

  it('purges every key on a new store instance', () => {
    const storage = new FakeStorage();
    storage.setItem('other', 'kept');
    const cache = ready(storage);
    cache.putSearchPage(ORG, 'h', page(['s1']));
    cache.observe('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 1);
    expect(cache.getSearchPage(ORG, 'h')).toBeNull();
    expect(meta(storage).store_instance_id).toBe(
      'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
    );
    expect(storage.dump().other).toBe('kept');
  });

  it('purges before any read on an org or user switch', () => {
    for (const [org, user] of [
      ['other-org', USER],
      [ORG, 'other-user'],
    ]) {
      const storage = new FakeStorage();
      ready(storage).putSearchPage(ORG, 'h', page(['s1']));
      const cache = new SessionStoreCache(storage.asStorage());
      cache.useContext(org, user);
      expect(Object.keys(storage.dump())).toEqual([]);
      expect(cache.getSearchPage(ORG, 'h')).toBeNull();
    }
  });

  it('keeps the latest revision in memory only', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    cache.observe(INSTANCE, 7);
    expect(cache.latestRevision).toBe(7);
    expect(cache.isStale({ revision: 6 })).toBe(true);
    cache.observe(INSTANCE, 3);
    expect(cache.latestRevision).toBe(7);
    const reloaded = new SessionStoreCache(storage.asStorage());
    expect(reloaded.latestRevision).toBe(0);
    expect(reloaded.isStale({ revision: 6 })).toBe(false);
  });

  it('claims one background refetch per entry and revision', () => {
    const cache = ready(new FakeStorage());
    cache.observe(INSTANCE, 2);
    expect(cache.claimRefetch('k')).toBe(true);
    expect(cache.claimRefetch('k')).toBe(false);
    cache.observe(INSTANCE, 3);
    expect(cache.claimRefetch('k')).toBe(true);
  });

  it('removes a deleted session from its entry and every page of the org', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    cache.putSearchPage(ORG, 'a', page(['s1', 's2']));
    cache.putSearchPage(ORG, 'b', page(['s2']));
    cache.putSearchPage(ORG, 'c', page(['s3']));
    cache.putSession(ORG, 's2', {
      revision: 1,
      fetched_at: 1,
      session: detail('s2'),
    });
    cache.removeSession(ORG, 's2');
    // Edited pages keep their place in the eviction order.
    expect(lru(storage)).toEqual([
      searchPageKey(ORG, 'a'),
      searchPageKey(ORG, 'b'),
      searchPageKey(ORG, 'c'),
    ]);
    expect(cache.getSession(ORG, 's2')).toBeNull();
    expect(
      cache.getSearchPage(ORG, 'a')?.output.items.map((t) => t.ticket_id)
    ).toEqual(['s1']);
    expect(cache.getSearchPage(ORG, 'b')?.output.items).toEqual([]);
    expect(cache.getSearchPage(ORG, 'c')?.output.items).toHaveLength(1);
    expect(meta(storage).bytes).toBe(bytesOf(storage));
  });

  describe('over the cap', () => {
    it('evicts the oldest LRU keys until the entry fits', () => {
      const storage = new FakeStorage();
      const body = 'x'.repeat(300);
      const entry = JSON.stringify(page(['s1'], 1, body)).length * 2;
      // Room for three entries plus meta and the LRU list, not four.
      const cap = entry * 3 + 1200;
      expect(entry).toBeGreaterThan(1200);
      const cache = ready(storage, cap);
      cache.putSearchPage(ORG, 'a', page(['s1'], 1, body));
      cache.putSearchPage(ORG, 'b', page(['s2'], 1, body));
      // A read makes `a` the most recently used.
      expect(cache.getSearchPage(ORG, 'a')).not.toBeNull();
      cache.putSearchPage(ORG, 'c', page(['s3'], 1, body));
      cache.putSearchPage(ORG, 'd', page(['s4'], 1, body));
      const keys = Object.keys(storage.dump());
      expect(keys).not.toContain(searchPageKey(ORG, 'b'));
      expect(keys).toContain(searchPageKey(ORG, 'a'));
      expect(keys).toContain(searchPageKey(ORG, 'd'));
      const total = Object.values(storage.dump()).reduce(
        (sum, v) => sum + v.length * 2,
        0
      );
      expect(total).toBeLessThanOrEqual(cap);
      expect(meta(storage).bytes).toBe(bytesOf(storage));
    });

    it('does not store an entry larger than the cap', () => {
      const storage = new FakeStorage();
      const cache = ready(storage, 4000);
      cache.putSearchPage(ORG, 'small', page(['s1']));
      cache.putSearchPage(ORG, 'big', page(['s2'], 1, 'y'.repeat(5000)));
      expect(cache.getSearchPage(ORG, 'big')).toBeNull();
      expect(cache.getSearchPage(ORG, 'small')).not.toBeNull();
      expect(cache.enabled).toBe(true);
    });
  });

  describe('failures purge and turn the cache off', () => {
    it('on QuotaExceededError', () => {
      const storage = new FakeStorage();
      const cache = ready(storage);
      cache.putSearchPage(ORG, 'a', page(['s1']));
      storage.quotaBytes = 10;
      cache.putSearchPage(ORG, 'b', page(['s2']));
      expect(cache.enabled).toBe(false);
      expect(storage.dump()).toEqual({});
      storage.quotaBytes = Infinity;
      cache.putSearchPage(ORG, 'c', page(['s3']));
      expect(cache.getSearchPage(ORG, 'c')).toBeNull();
      expect(storage.dump()).toEqual({});
      expect(warn).toHaveBeenCalledWith(
        'session-store cache turned off: QuotaExceededError'
      );
    });

    it('on bad JSON', () => {
      const storage = new FakeStorage();
      const cache = ready(storage);
      storage.setItem(searchPageKey(ORG, 'a'), '{not json');
      expect(cache.getSearchPage(ORG, 'a')).toBeNull();
      expect(cache.enabled).toBe(false);
      expect(storage.dump()).toEqual({});
    });

    it('on a value of the wrong shape', () => {
      const storage = new FakeStorage();
      const cache = ready(storage);
      storage.setItem(sessionKey(ORG, 's1'), JSON.stringify({ revision: 1 }));
      expect(cache.getSession(ORG, 's1')).toBeNull();
      expect(cache.enabled).toBe(false);
    });

    it('on a broken meta at load', () => {
      const storage = new FakeStorage();
      storage.setItem(META_KEY, JSON.stringify({ bytes: 'x' }));
      storage.setItem(`${CACHE_PREFIX}${ORG}:session:s1`, '{}');
      const cache = new SessionStoreCache(storage.asStorage());
      expect(cache.enabled).toBe(false);
      expect(storage.dump()).toEqual({});
    });

    it('on a missing or blocked sessionStorage', () => {
      const none = new SessionStoreCache(null);
      none.useContext(ORG, USER);
      none.observe(INSTANCE, 1);
      none.putSearchPage(ORG, 'a', page(['s1']));
      expect(none.getSearchPage(ORG, 'a')).toBeNull();
      expect(none.enabled).toBe(false);

      const storage = new FakeStorage();
      storage.broken = true;
      const blocked = new SessionStoreCache(storage.asStorage());
      expect(blocked.enabled).toBe(false);
      expect(() => blocked.putSearchPage(ORG, 'a', page(['s1']))).not.toThrow();
    });
  });

  it('puts keys missing from the LRU list first in eviction order at load', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    cache.putSearchPage(ORG, 'a', page(['s1']));
    cache.putSearchPage(ORG, 'b', page(['s2']));
    storage.setItem(searchPageKey(ORG, 'x'), JSON.stringify(page(['s3'])));
    new SessionStoreCache(storage.asStorage());
    expect(lru(storage)).toEqual([
      searchPageKey(ORG, 'x'),
      searchPageKey(ORG, 'a'),
      searchPageKey(ORG, 'b'),
    ]);
    expect(meta(storage).bytes).toBe(bytesOf(storage));
  });

  it('a purge from outside resets the latest revision on the next response', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    cache.observe(INSTANCE, 50);
    purge(storage.asStorage());
    cache.observe(INSTANCE, 2);
    expect(cache.latestRevision).toBe(2);
    expect(cache.isStale({ revision: 2 })).toBe(false);
  });

  it('stores a non-finite scroll as 0', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    for (const scroll of [NaN, Infinity]) {
      cache.saveSearchState(ORG, {
        query: 'q',
        filters: {},
        cursor: null,
        scroll,
      });
      expect(cache.loadSearchState(ORG)?.scroll).toBe(0);
    }
    expect(cache.enabled).toBe(true);
  });

  it('rejects search state filters of the wrong shape', () => {
    for (const filters of [{ status: 'idle' }, { project_id: 5 }, []]) {
      const storage = new FakeStorage();
      const cache = ready(storage);
      cache.putSearchPage(ORG, 'a', page(['s1']));
      storage.setItem(
        `${CACHE_PREFIX}${ORG}:search:state`,
        JSON.stringify({ query: 'q', filters, cursor: null, scroll: 0 })
      );
      expect(cache.loadSearchState(ORG)).toBeNull();
      expect(cache.enabled).toBe(false);
      expect(storage.dump()).toEqual({});
    }
  });

  it('drops orphan keys when meta is missing', () => {
    const storage = new FakeStorage();
    storage.setItem(searchPageKey(ORG, 'a'), JSON.stringify(page(['s1'])));
    const cache = new SessionStoreCache(storage.asStorage());
    expect(cache.enabled).toBe(true);
    expect(storage.dump()).toEqual({});
  });

  it('saves and loads the search state, and only its fields', () => {
    const storage = new FakeStorage();
    const cache = ready(storage);
    const state = {
      query: 'cache',
      filters: { status: ['idle' as const], project_id: null },
      cursor: null,
      scroll: 120,
      token: 'sst_secret',
    };
    cache.saveSearchState(ORG, state);
    expect(
      new SessionStoreCache(storage.asStorage()).loadSearchState(ORG)
    ).toEqual({
      query: 'cache',
      filters: { status: ['idle'], project_id: null },
      cursor: null,
      scroll: 120,
    });
    expect(JSON.stringify(storage.dump())).not.toContain('sst_');
  });

  it('exports purge for logout, which leaves other keys alone', () => {
    const storage = new FakeStorage();
    storage.setItem('other', 'kept');
    ready(storage).putSearchPage(ORG, 'a', page(['s1']));
    purge(storage.asStorage());
    expect(storage.dump()).toEqual({ other: 'kept' });
    expect(() => purge(null)).not.toThrow();
  });
});

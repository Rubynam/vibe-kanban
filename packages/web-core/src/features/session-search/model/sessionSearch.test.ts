import { describe, expect, it } from 'vitest';
import type {
  ClarificationDto,
  SearchTicketsOutput,
} from 'shared/session-store-types';
import {
  SessionStoreRequestError,
  type ReadResult,
  type SearchArgs,
} from '@/shared/lib/sessionStoreReader';
import { tickets } from '@/shared/lib/sessionStoreTestUtils';
import enCommon from '@/i18n/locales/en/common.json';
import esCommon from '@/i18n/locales/es/common.json';
import frCommon from '@/i18n/locales/fr/common.json';
import jaCommon from '@/i18n/locales/ja/common.json';
import koCommon from '@/i18n/locales/ko/common.json';
import zhHansCommon from '@/i18n/locales/zh-Hans/common.json';
import zhHantCommon from '@/i18n/locales/zh-Hant/common.json';
import {
  INITIAL_STATE,
  SessionSearch,
  QUERY_MAX,
  canAnswer,
  dialogBody,
  errorKey,
  searchFor,
  type TicketSearcher,
} from './sessionSearch';
import { clarificationText } from './clarification';
import { openTicket } from './openTicket';

type Answer = SearchTicketsOutput | Error;

/** Answers in order; records every request. */
function fakeSearcher(...answers: Answer[]) {
  const calls: SearchArgs[] = [];
  const searcher: TicketSearcher = {
    async search(args): Promise<ReadResult<SearchTicketsOutput>> {
      calls.push(args);
      const next = answers.shift();
      if (!next) throw new Error('no answer');
      if (next instanceof Error) throw next;
      return { data: next, fromCache: false };
    },
  };
  return { searcher, calls };
}

const ids = (n: number, from = 0) =>
  Array.from({ length: n }, (_, i) => `t${from + i}`);

const clarification = (
  reason: ClarificationDto['reason'],
  extra: Partial<ClarificationDto> = {}
): ClarificationDto => ({
  reason,
  best_similarity: null,
  threshold: 0.5,
  ask_for: reason === 'give_up' ? [] : ['error_message', 'exact_terms'],
  candidates: [],
  status_counts: null,
  ...extra,
});

/** Every leaf key under `node`, dotted. */
function leaves(node: unknown, prefix: string): string[] {
  if (!node || typeof node !== 'object') return [prefix];
  return Object.entries(node).flatMap(([k, v]) => leaves(v, `${prefix}.${k}`));
}

/** A key such as `sessionSearch.clarify.reason.no_match` in `en/common.json`. */
function english(key: string, locale: unknown = enCommon): unknown {
  return key
    .split('.')
    .reduce<unknown>(
      (node, part) =>
        node && typeof node === 'object'
          ? (node as Record<string, unknown>)[part]
          : undefined,
      locale
    );
}

describe('W1: pages of 10, deduped by ticket_id, until has_more is false', () => {
  it('loads more with the cursor and drops repeated tickets', async () => {
    const { searcher, calls } = fakeSearcher(
      tickets(ids(10), { next: 'c2' }),
      // t9 again on page 2: a ticket that moved between pages.
      tickets([...ids(1, 9), ...ids(9, 10)], { next: 'c3', number: 2 }),
      tickets(ids(3, 19), { next: null, number: 3 })
    );
    const search = new SessionSearch(searcher);
    await search.search('  login bug  ', 'hybrid');
    expect(calls[0]).toEqual({ query: 'login bug', mode: 'hybrid' });
    expect(calls[0]).not.toHaveProperty('limit');
    expect(search.getState()).toMatchObject({ status: 'ready', hasMore: true });

    await search.loadMore();
    expect(calls[1]).toEqual({
      query: 'login bug',
      mode: 'hybrid',
      cursor: 'c2',
    });
    await search.loadMore();
    const state = search.getState();
    expect(state.items.map((t) => t.ticket_id)).toEqual(ids(22));
    expect(state.hasMore).toBe(false);

    // Nothing more to load: no request.
    await search.loadMore();
    expect(calls).toHaveLength(3);
  });

  it('shows an error state on a non-2xx answer', async () => {
    const { searcher } = fakeSearcher(
      new SessionStoreRequestError(500, 'internal')
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'keyword');
    expect(search.getState()).toMatchObject({
      status: 'error',
      error: 'failed',
      items: [],
    });
  });

  it('a failed further page keeps the pages already shown', async () => {
    const { searcher } = fakeSearcher(
      tickets(ids(10), { next: 'c2' }),
      new SessionStoreRequestError(502, null)
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'hybrid');
    await search.loadMore();
    expect(search.getState()).toMatchObject({
      status: 'ready',
      error: 'failed',
      loadingMore: false,
    });
    expect(search.getState().items).toHaveLength(10);
  });

  it('a further page that works clears the error of one that failed', async () => {
    const { searcher } = fakeSearcher(
      tickets(ids(10), { next: 'c2' }),
      new SessionStoreRequestError(502, null),
      tickets(ids(3, 10), { next: null, number: 2 })
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'hybrid');
    await search.loadMore();
    expect(search.getState().error).toBe('failed');
    await search.loadMore();
    expect(search.getState()).toMatchObject({ error: null, hasMore: false });
    expect(search.getState().items).toHaveLength(13);
  });

  it('picking the mode already shown sends nothing', async () => {
    const { searcher, calls } = fakeSearcher(tickets(['t1']));
    const search = new SessionSearch(searcher);
    await search.search('login', 'keyword');
    await search.setMode('keyword');
    expect(calls).toHaveLength(1);
  });

  it('an older search answering late is dropped', async () => {
    let release: (v: ReadResult<SearchTicketsOutput>) => void = () => {};
    const slow = new Promise<ReadResult<SearchTicketsOutput>>((r) => {
      release = r;
    });
    const answers = [
      () => slow,
      async () => ({ data: tickets(['new']), fromCache: false }),
    ];
    const search = new SessionSearch({ search: () => answers.shift()!() });
    const first = search.search('old', 'hybrid');
    await search.search('new', 'hybrid');
    release({ data: tickets(['old']), fromCache: false });
    await first;
    expect(search.getState().items.map((t) => t.ticket_id)).toEqual(['new']);
  });

  it('a late refetch of page 1 never undoes a further page', async () => {
    let refetched: (v: SearchTicketsOutput) => void = () => {};
    const answers: (() => Promise<ReadResult<SearchTicketsOutput>>)[] = [
      async () => ({
        data: tickets(ids(10), { next: 'c2' }),
        fromCache: true,
        revalidated: new Promise((r) => {
          refetched = r;
        }),
      }),
      // Page 2 holds only tickets already shown.
      async () => ({
        data: tickets(ids(10), { next: null, number: 2 }),
        fromCache: false,
      }),
    ];
    const search = new SessionSearch({ search: () => answers.shift()!() });
    const first = search.search('q', 'hybrid');
    await Promise.resolve();
    await Promise.resolve();
    await search.loadMore();
    refetched(tickets(ids(10), { next: 'c2-fresh' }));
    await first;
    expect(search.getState().hasMore).toBe(false);
  });

  it('a stale cached first page is replaced by its refetch', async () => {
    const search = new SessionSearch({
      search: async () => ({
        data: tickets(['cached']),
        fromCache: true,
        revalidated: Promise.resolve(tickets(['fresh'])),
      }),
    });
    await search.search('q', 'hybrid');
    expect(search.getState().items.map((t) => t.ticket_id)).toEqual(['fresh']);
  });
});

describe('W2: clarification', () => {
  it('answers append to the query with clarify_round + 1, up to give_up', async () => {
    const { searcher, calls } = fakeSearcher(
      tickets([], { clarification: clarification('no_match') }),
      tickets([], { clarification: clarification('near_miss') }),
      tickets([], { clarification: clarification('give_up') })
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'hybrid');
    expect(canAnswer(search.getState())).toBe(true);

    await search.answer(' TypeError ');
    expect(calls[1]).toEqual({
      query: 'login TypeError',
      mode: 'hybrid',
      clarify_round: 1,
    });
    await search.answer('on save');
    expect(calls[2]).toEqual({
      query: 'login TypeError on save',
      mode: 'hybrid',
      clarify_round: 2,
    });
    // Round 2: the give-up message, and no further question.
    const state = search.getState();
    expect(state.clarification?.reason).toBe('give_up');
    expect(canAnswer(state)).toBe(false);
    await search.answer('more');
    expect(calls).toHaveLength(3);
  });

  it('a new search starts again at round 0', async () => {
    const { searcher, calls } = fakeSearcher(
      tickets([], { clarification: clarification('no_match') }),
      tickets([], { clarification: clarification('no_match') }),
      tickets(['t1'])
    );
    const search = new SessionSearch(searcher);
    await search.search('a', 'hybrid');
    await search.answer('b');
    await search.search('c', 'hybrid');
    expect(calls[2]).toEqual({ query: 'c', mode: 'hybrid' });
    expect(search.getState()).toMatchObject({ round: 0, clarification: null });
  });

  it('every reason and slot has English text; give_up asks nothing', () => {
    const reasons: ClarificationDto['reason'][] = [
      'filtered_out',
      'near_miss',
      'semantic_degraded',
      'no_keywords',
      'too_short',
      'no_match',
      'give_up',
    ];
    for (const reason of reasons) {
      const text = clarificationText(
        clarification(reason, {
          ask_for: [
            'error_message',
            'feature_or_screen',
            'file_or_component',
            'time_range',
            'project',
            'status',
            'expected_vs_actual',
            'exact_terms',
            'confirm_candidate',
            'widen_status',
          ],
        })
      );
      expect(typeof english(text.questionKey)).toBe('string');
      for (const key of text.slotKeys) {
        expect(typeof english(key), key).toBe('string');
      }
      if (reason === 'give_up') expect(text.slotKeys).toEqual([]);
    }
  });

  it('all 7 locales have every sessionSearch key of English, as text', () => {
    const en = leaves(enCommon.sessionSearch, 'sessionSearch');
    const locales = {
      es: esCommon,
      fr: frCommon,
      ja: jaCommon,
      ko: koCommon,
      'zh-Hans': zhHansCommon,
      'zh-Hant': zhHantCommon,
    };
    for (const [name, locale] of Object.entries(locales)) {
      for (const key of en) {
        expect(typeof english(key, locale), `${name} ${key}`).toBe('string');
      }
    }
  });

  it('an answer is cut so the query stays within QUERY_MAX', async () => {
    const { searcher, calls } = fakeSearcher(
      tickets([], { clarification: clarification('no_match') }),
      tickets(['t1'])
    );
    const search = new SessionSearch(searcher);
    const long = 'é'.repeat(QUERY_MAX - 5);
    await search.search(long, 'hybrid');
    await search.answer('abcdefghij');
    expect([...calls[1].query].length).toBe(QUERY_MAX);
    expect(calls[1].query).toBe(`${long} abcd`);
  });

  it('round 2 asks nothing more, whatever the reason', async () => {
    expect(
      canAnswer({
        ...INITIAL_STATE,
        round: 2,
        clarification: clarification('no_match'),
      })
    ).toBe(false);
    const { searcher, calls } = fakeSearcher(
      tickets([], { clarification: clarification('no_match') }),
      tickets([], { clarification: clarification('no_match') }),
      tickets([], { clarification: clarification('near_miss') })
    );
    const search = new SessionSearch(searcher);
    await search.search('a', 'hybrid');
    await search.answer('b');
    await search.answer('c');
    await search.answer('d');
    expect(calls).toHaveLength(3);
  });

  it('filtered_out lists the statuses the filter removed', () => {
    const text = clarificationText(
      clarification('filtered_out', {
        status_counts: { failed: 3, idle: 0 },
      })
    );
    expect(text.statusCounts).toEqual([{ status: 'failed', count: 3 }]);
  });
});

describe('W3: paraphrase without the semantic branch', () => {
  it('a 503 semantic_unavailable suggests another mode, which searches again', async () => {
    const { searcher, calls } = fakeSearcher(
      new SessionStoreRequestError(503, 'semantic_unavailable'),
      tickets(['t1'])
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'paraphrase');
    expect(search.getState()).toMatchObject({
      status: 'error',
      error: 'semantic_unavailable',
    });
    expect(errorKey('semantic_unavailable')).toBe(
      'sessionSearch.semanticUnavailable'
    );
    expect(errorKey('failed')).toBe('sessionSearch.failed');

    await search.setMode('keyword');
    expect(calls[1]).toEqual({ query: 'login', mode: 'keyword' });
    expect(search.getState()).toMatchObject({ status: 'ready', error: null });
  });

  it('another 503 is a plain failure', async () => {
    const { searcher } = fakeSearcher(
      new SessionStoreRequestError(503, 'unavailable')
    );
    const search = new SessionSearch(searcher);
    await search.search('login', 'paraphrase');
    expect(search.getState().error).toBe('failed');
  });
});

describe('W5: signed out', () => {
  it('only signed out or off asks to sign in', () => {
    expect(dialogBody(true, { kind: 'signed_in' })).toBe('search');
    expect(dialogBody(false, { kind: 'signed_out' })).toBe('sign_in');
    expect(dialogBody(false, { kind: 'off' })).toBe('sign_in');
    expect(dialogBody(false, { kind: 'loading' })).toBe('loading');
    // Signed in, the store down: not a sign-in problem.
    expect(dialogBody(false, { kind: 'signed_in' })).toBe('unavailable');
  });

  it('no reader, no search: the dialog shows the sign-in text instead', () => {
    expect(searchFor(null)).toBeNull();
    expect(searchFor(fakeSearcher().searcher)).toBeInstanceOf(SessionSearch);
    expect(typeof english('sessionSearch.signIn.description')).toBe('string');
    expect(typeof english('sessionSearch.signIn.openSettings')).toBe('string');
  });
});

describe('opening a result', () => {
  it('goes to the local workspace when this machine has the session', async () => {
    const went: string[] = [];
    const opened = await openTicket('s1', {
      localSession: async () => ({ workspace_id: 'w1' }),
      goToWorkspace: (id) => went.push(id),
    });
    expect(opened).toEqual({ kind: 'local' });
    expect(went).toEqual(['w1']);
  });

  it('another local failure is an error, not a remote session', async () => {
    const failed = openTicket('s1', {
      localSession: async () => {
        throw Object.assign(new Error('boom'), { status: 500 });
      },
      goToWorkspace: () => {},
    });
    await expect(failed).rejects.toThrow('boom');
  });

  it('shows the read-only detail on a local 404', async () => {
    const went: string[] = [];
    const opened = await openTicket('s1', {
      localSession: async () => {
        throw Object.assign(new Error('not found'), { status: 404 });
      },
      goToWorkspace: (id) => went.push(id),
    });
    expect(opened).toEqual({ kind: 'remote', ticketId: 's1' });
    expect(went).toEqual([]);
  });
});

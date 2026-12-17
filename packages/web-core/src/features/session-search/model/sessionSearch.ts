// The "Search past sessions" state machine (AD-H18), free of React so that
// Vitest can drive it: pages of 10 tickets deduped by `ticket_id`, and the
// clarification loop up to `clarify_round` 2. Query text never leaves this
// object except in the request body.

import type {
  ClarificationDto,
  SearchMetaDto,
  SearchMode,
  SearchTicketsOutput,
  TicketDto,
} from 'shared/session-store-types';
import {
  SessionStoreRequestError,
  type SearchArgs,
  type ReadResult,
} from '@/shared/lib/sessionStoreReader';

/** The one reader method this needs. */
export interface TicketSearcher {
  search(args: SearchArgs): Promise<ReadResult<SearchTicketsOutput>>;
}

/** The server's last round; a clarification there is `give_up`. */
export const MAX_CLARIFY_ROUND = 2;
/** The server's `QUERY_MAX`, in characters (code points). */
export const QUERY_MAX = 500;

/** Characters an answer may add to `query`, the space included. */
export const answerRoom = (query: string) =>
  Math.max(0, QUERY_MAX - [...query].length - 1);

export type SearchError =
  /** 503 in paraphrase mode: suggest hybrid or keyword (W3). */
  'semantic_unavailable' | 'failed';

export interface SessionSearchState {
  status: 'idle' | 'loading' | 'ready' | 'error';
  /** The query sent, with every answer appended. */
  query: string;
  mode: SearchMode;
  round: number;
  items: TicketDto[];
  hasMore: boolean;
  /** `true` while a further page is on its way. */
  loadingMore: boolean;
  meta: SearchMetaDto | null;
  clarification: ClarificationDto | null;
  error: SearchError | null;
}

export const INITIAL_STATE: SessionSearchState = {
  status: 'idle',
  query: '',
  mode: 'hybrid',
  round: 0,
  items: [],
  hasMore: false,
  loadingMore: false,
  meta: null,
  clarification: null,
  error: null,
};

export function toSearchError(err: unknown): SearchError {
  return err instanceof SessionStoreRequestError &&
    err.status === 503 &&
    err.code === 'semantic_unavailable'
    ? 'semantic_unavailable'
    : 'failed';
}

/** `true` when the clarification asks a question the user can answer. */
export function canAnswer(state: SessionSearchState): boolean {
  return (
    state.clarification !== null &&
    state.clarification.reason !== 'give_up' &&
    state.round < MAX_CLARIFY_ROUND
  );
}

function dedupe(items: TicketDto[]): TicketDto[] {
  const seen = new Set<string>();
  return items.filter((t) => {
    if (seen.has(t.ticket_id)) return false;
    seen.add(t.ticket_id);
    return true;
  });
}

/** The i18n key of an error (W3 suggests another mode). */
export const errorKey = (error: SearchError) =>
  error === 'semantic_unavailable'
    ? 'sessionSearch.semanticUnavailable'
    : 'sessionSearch.failed';

export type DialogBody = 'search' | 'loading' | 'unavailable' | 'sign_in';

/**
 * What the dialog shows: the search with a reader; otherwise why there is
 * none. Only signed out (or off) asks to sign in from Settings (W5).
 */
export function dialogBody(
  hasReader: boolean,
  auth: { kind: 'loading' | 'off' | 'signed_out' | 'signed_in' }
): DialogBody {
  if (hasReader) return 'search';
  if (auth.kind === 'loading') return 'loading';
  // Signed in, but the store is down: no user to read for yet.
  if (auth.kind === 'signed_in') return 'unavailable';
  return 'sign_in';
}

/**
 * The search of a reader, or `null` while signed out: the dialog then asks
 * the user to sign in from Settings (W5).
 */
export function searchFor(reader: TicketSearcher | null): SessionSearch | null {
  return reader ? new SessionSearch(reader) : null;
}

type Listener = () => void;

export class SessionSearch {
  private state: SessionSearchState = INITIAL_STATE;
  private readonly listeners = new Set<Listener>();
  /** The cursor of the next page, kept out of the state: it is opaque. */
  private cursor: string | null = null;
  /** Further pages asked for since page 1: a late refetch of page 1 then waits. */
  private morePages = 0;
  /** Bumped by every new search: answers of an older one are dropped. */
  private generation = 0;

  constructor(private readonly searcher: TicketSearcher) {}

  getState = (): SessionSearchState => this.state;

  subscribe = (listener: Listener): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  /** A new search: round 0, page 1. A blank query clears the results. */
  search(query: string, mode: SearchMode): Promise<void> {
    const text = query.trim();
    if (!text) {
      this.generation += 1;
      this.cursor = null;
      this.set({ ...INITIAL_STATE, mode });
      return Promise.resolve();
    }
    return this.first(text, mode, 0);
  }

  /** The same search in another mode, e.g. after a 503 in paraphrase. */
  setMode(mode: SearchMode): Promise<void> {
    if (mode === this.state.mode && this.state.status !== 'error') {
      return Promise.resolve();
    }
    if (!this.state.query) {
      this.set({ ...this.state, mode });
      return Promise.resolve();
    }
    return this.first(this.state.query, mode, this.state.round);
  }

  /** Answers the clarifying question: appended to the query, next round. */
  answer(text: string): Promise<void> {
    const extra = text.trim();
    if (!extra || !canAnswer(this.state)) return Promise.resolve();
    const { query, mode, round } = this.state;
    // Past QUERY_MAX the server answers 400: the answer is cut to fit.
    const fit = [...extra].slice(0, answerRoom(query)).join('').trim();
    if (!fit) return Promise.resolve();
    return this.first(`${query} ${fit}`, mode, round + 1);
  }

  /** The next page, while `hasMore`; one at a time. */
  async loadMore(): Promise<void> {
    const s = this.state;
    if (s.status !== 'ready' || !s.hasMore || s.loadingMore || !this.cursor) {
      return;
    }
    const generation = this.generation;
    this.morePages += 1;
    this.set({ ...s, loadingMore: true });
    try {
      const { data } = await this.searcher.search({
        ...this.args(s.query, s.mode, s.round),
        cursor: this.cursor,
      });
      if (generation !== this.generation) return;
      this.cursor = data.page.next_cursor;
      const cur = this.state;
      this.set({
        ...cur,
        items: dedupe([...cur.items, ...data.items]),
        hasMore: data.page.has_more && data.page.next_cursor !== null,
        loadingMore: false,
        error: null,
      });
    } catch (err) {
      if (generation !== this.generation) return;
      this.set({
        ...this.state,
        loadingMore: false,
        error: toSearchError(err),
      });
    }
  }

  private async first(query: string, mode: SearchMode, round: number) {
    const generation = ++this.generation;
    this.cursor = null;
    this.morePages = 0;
    this.set({ ...INITIAL_STATE, status: 'loading', query, mode, round });
    try {
      const result = await this.searcher.search(this.args(query, mode, round));
      if (generation !== this.generation) return;
      this.applyFirst(result.data);
      // A stale cached page: the fresh one replaces it if nothing moved on.
      const fresh = await result.revalidated;
      if (fresh && generation === this.generation && !this.paged()) {
        this.applyFirst(fresh);
      }
    } catch (err) {
      if (generation !== this.generation) return;
      this.set({ ...this.state, status: 'error', error: toSearchError(err) });
    }
  }

  private applyFirst(data: SearchTicketsOutput) {
    this.cursor = data.page.next_cursor;
    this.set({
      ...this.state,
      status: 'ready',
      items: dedupe(data.items),
      hasMore: data.page.has_more && data.page.next_cursor !== null,
      meta: data.meta,
      clarification: data.clarification,
      error: null,
    });
  }

  /** `true` once a further page was asked for. */
  private paged(): boolean {
    return this.morePages > 0;
  }

  private args(query: string, mode: SearchMode, round: number): SearchArgs {
    return round > 0 ? { query, mode, clarify_round: round } : { query, mode };
  }

  private set(next: SessionSearchState) {
    this.state = next;
    for (const listener of this.listeners) listener();
  }
}

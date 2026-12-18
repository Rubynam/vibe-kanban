import { useEffect, useMemo, useSyncExternalStore } from 'react';
import type { SessionStoreReader } from '@/shared/lib/sessionStoreReader';
import {
  INITIAL_STATE,
  searchFor,
  type SessionSearch,
  type SessionSearchState,
} from './sessionSearch';

const NONE = { getState: () => INITIAL_STATE, subscribe: () => () => {} };

/**
 * One search per reader: a new org or user starts afresh. `null` while
 * signed out (W5).
 */
export function useSessionSearch(reader: SessionStoreReader | null): {
  search: SessionSearch | null;
  state: SessionSearchState;
} {
  const search = useMemo(() => searchFor(reader), [reader]);
  const source = search ?? NONE;
  const state = useSyncExternalStore(source.subscribe, source.getState);
  // Keeps the last query and mode across a reopen of the dialog.
  useEffect(() => {
    if (!reader || !search) return;
    const saved = reader.loadSearchState();
    if (saved?.query) void search.search(saved.query, saved.mode ?? 'hybrid');
  }, [reader, search]);
  useEffect(() => {
    if (!reader || !search) return;
    return search.subscribe(() => {
      const s = search.getState();
      if (s.status === 'loading' && s.round === 0) {
        reader.saveSearchState({
          query: s.query,
          mode: s.mode,
          filters: {},
          cursor: null,
          scroll: 0,
        });
      }
    });
  }, [reader, search]);
  return { search, state };
}

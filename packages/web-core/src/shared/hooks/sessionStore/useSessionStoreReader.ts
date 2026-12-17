import { useEffect, useMemo } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import type { SessionStoreReader } from '@/shared/lib/sessionStoreReader';
import {
  tabSessionStoreSession,
  toAuthState,
} from '@/shared/lib/sessionStoreSession';
import {
  markSessionStoreSignedOut,
  useSessionStoreAuthStatus,
} from './useSessionStoreAuthStatus';

/**
 * The session-store reader of the signed-in user, or `null` when off, signed
 * out or the user is not known yet. Every reader of the tab shares one cache,
 * purged whenever its user is gone.
 */
export function useSessionStoreReader(): SessionStoreReader | null {
  const queryClient = useQueryClient();
  const { data } = useSessionStoreAuthStatus();
  const session = tabSessionStoreSession();

  useEffect(
    () =>
      session.subscribeSignedOut(() => markSessionStoreSignedOut(queryClient)),
    [session, queryClient]
  );

  return useMemo(() => session.readerFor(toAuthState(data)), [session, data]);
}

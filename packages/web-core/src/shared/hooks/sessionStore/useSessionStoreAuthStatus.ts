import { useQuery } from '@tanstack/react-query';
import type { SessionStoreAuthStatus } from 'shared/types';
import { sessionStoreAuthApi } from '@/shared/lib/api';
import { SESSION_STORE_AUTH_STATUS_KEY } from '@/shared/lib/sessionStoreSession';

export { markSessionStoreSignedOut } from '@/shared/lib/sessionStoreSession';

interface UseSessionStoreAuthStatusOptions {
  /** Poll every second, while the sign-in popup is open. */
  polling?: boolean;
}

/**
 * The session-store sign-in status. `data` is `null` when session-store is
 * off (503 `session_store_not_configured`), which is not an error.
 */
export function useSessionStoreAuthStatus(
  options: UseSessionStoreAuthStatusOptions = {}
) {
  return useQuery<SessionStoreAuthStatus | null>({
    queryKey: SESSION_STORE_AUTH_STATUS_KEY,
    queryFn: () => sessionStoreAuthApi.status(),
    refetchInterval: options.polling ? 1000 : false,
    staleTime: options.polling ? 0 : 30_000,
    retry: 1,
  });
}

import { useMutation, useQueryClient } from '@tanstack/react-query';
import type { SessionStoreInitResponse } from 'shared/types';
import { sessionStoreAuthApi } from '@/shared/lib/api';
import {
  afterLogout,
  tabSessionStoreSession,
} from '@/shared/lib/sessionStoreSession';

interface UseSessionStoreAuthMutationsOptions {
  onInitSuccess?: (data: SessionStoreInitResponse) => void;
  onInitError?: (err: unknown) => void;
}

export function useSessionStoreAuthMutations(
  options?: UseSessionStoreAuthMutationsOptions
) {
  const queryClient = useQueryClient();

  const initHandoff = useMutation({
    mutationKey: ['session-store', 'auth', 'init'],
    mutationFn: ({
      provider,
      returnTo,
    }: {
      provider: string;
      returnTo: string;
    }) => sessionStoreAuthApi.init(provider, returnTo),
    onSuccess: (data) => options?.onInitSuccess?.(data),
    onError: (err) => options?.onInitError?.(err),
  });

  const logout = useMutation({
    mutationKey: ['session-store', 'auth', 'logout'],
    mutationFn: () => sessionStoreAuthApi.logout(),
    // A failed logout still purges: this tab must not keep the user's data.
    onSettled: () => afterLogout(queryClient, tabSessionStoreSession()),
  });

  return { initHandoff, logout };
}

// Sign in to session-store, copied from `OAuthDialog` (VK Cloud) and kept
// apart from it: this one only polls the session-store status.

import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@vibe/ui/components/KeyboardDialog';
import { Button } from '@vibe/ui/components/Button';
import { Alert, AlertDescription } from '@vibe/ui/components/Alert';
import { LogIn, Loader2 } from 'lucide-react';
import { OAuthSignInButton } from '@vibe/ui/components/OAuthButtons';
import { create, useModal } from '@ebay/nice-modal-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { defineModal, type NoProps } from '@/shared/lib/modals';
import { useSessionStoreAuthMutations } from '@/shared/hooks/sessionStore/useSessionStoreAuthMutations';
import { useSessionStoreAuthStatus } from '@/shared/hooks/sessionStore/useSessionStoreAuthStatus';
import {
  nextSignInStep,
  popupWatchInterval,
} from '@/shared/lib/sessionStoreSession';

type SessionStoreProvider = 'github';
const PROVIDER: SessionStoreProvider = 'github';

type SignInState =
  /** `closedEarly`: the popup closed before the sign-in finished. */
  | { type: 'select'; closedEarly: boolean }
  | { type: 'waiting' }
  | { type: 'success'; email: string | null }
  | { type: 'error'; message: string };

const SessionStoreSignInDialogImpl = create<NoProps>(() => {
  const modal = useModal();
  const { t } = useTranslation(['settings', 'common']);
  const [state, setState] = useState<SignInState>({
    type: 'select',
    closedEarly: false,
  });
  const popupRef = useRef<Window | null>(null);
  const [isPolling, setIsPolling] = useState(false);
  const [popupClosed, setPopupClosed] = useState(false);
  // Read by the init callbacks, which answer after an await: the user may
  // have pressed Back or Cancel meanwhile.
  const stateRef = useRef(state);
  stateRef.current = state;
  const modalRef = useRef(modal);
  modalRef.current = modal;

  const closePopup = useCallback(() => {
    if (popupRef.current && !popupRef.current.closed) {
      popupRef.current.close();
    }
    popupRef.current = null;
  }, []);

  const { initHandoff } = useSessionStoreAuthMutations({
    onInitSuccess: (data) => {
      if (stateRef.current.type !== 'waiting') return;
      const width = 600;
      const height = 700;
      const left = window.screenX + (window.outerWidth - width) / 2;
      const top = window.screenY + (window.outerHeight - height) / 2;

      // No `noopener` in the features: with it `window.open` returns null and
      // the closed popup could not be seen. The opener is cut by hand instead,
      // while the popup is still a same-origin blank page.
      const popup = window.open(
        data.authorize_url,
        'session-store-oauth-popup',
        `width=${width},height=${height},left=${left},top=${top},popup=yes`
      );
      if (popup) {
        try {
          popup.opener = null;
        } catch {
          // Already navigated away: nothing more to do.
        }
      }
      if (!popup) {
        // Blocked (it opens after an await, so outside the click).
        setState({
          type: 'error',
          message: t('settings.sessionStore.dialog.popupBlocked'),
        });
        return;
      }
      popupRef.current = popup;
      setPopupClosed(false);
      setIsPolling(true);
    },
    onInitError: () => {
      if (stateRef.current.type !== 'waiting') return;
      setState({
        type: 'error',
        message: t('settings.sessionStore.dialog.initFailed'),
      });
    },
  });

  const { data: statusData, isError: isStatusError } =
    useSessionStoreAuthStatus({ polling: isPolling });

  useEffect(() => {
    if (isStatusError && isPolling) {
      setIsPolling(false);
      setState({
        type: 'error',
        message: t('settings.sessionStore.dialog.statusFailed'),
      });
    }
  }, [isStatusError, isPolling, t]);

  // A closed popup changes no status: watch it on its own interval.
  useEffect(() => {
    const every = popupWatchInterval(isPolling, popupRef.current);
    if (every === null) return;
    const timer = setInterval(() => {
      if (popupRef.current?.closed) setPopupClosed(true);
    }, every);
    return () => clearInterval(timer);
  }, [isPolling]);

  useEffect(() => {
    const step = nextSignInStep({
      polling: isPolling,
      status: statusData,
      popupClosed,
    });

    if (step.kind === 'success') {
      setIsPolling(false);
      closePopup();
      setState({ type: 'success', email: step.email });
      return;
    }

    if (step.kind === 'closed_early') {
      setIsPolling(false);
      popupRef.current = null;
      setState({ type: 'select', closedEarly: true });
    }
  }, [statusData, isPolling, popupClosed, closePopup]);

  // Its own effect: the polling one re-runs when polling stops.
  useEffect(() => {
    if (state.type !== 'success') return;
    const timer = setTimeout(() => {
      modalRef.current.resolve(true);
      modalRef.current.remove();
    }, 1500);
    return () => clearTimeout(timer);
  }, [state.type]);

  const handleSignIn = useCallback(() => {
    setState({ type: 'waiting' });
    // Under Tauri the sign-in opens in the system browser: tag the callback
    // so the server does not close that tab by itself.
    const isTauri = '__TAURI_INTERNALS__' in window;
    const returnTo = `${window.location.origin}/api/session-store/auth/complete${isTauri ? '?source=desktop' : ''}`;
    initHandoff.mutate({ provider: PROVIDER, returnTo });
  }, [initHandoff]);

  const handleClose = () => {
    setIsPolling(false);
    closePopup();
    setState({ type: 'select', closedEarly: false });
    modal.resolve(null);
    modal.remove();
  };

  const handleBack = () => {
    setIsPolling(false);
    closePopup();
    setState({ type: 'select', closedEarly: false });
  };

  useEffect(() => {
    if (!modal.visible) {
      setIsPolling(false);
      closePopup();
    }
  }, [modal.visible, closePopup]);

  const renderContent = () => {
    switch (state.type) {
      case 'select':
        return (
          <>
            <DialogHeader>
              <div className="flex items-center gap-3">
                <LogIn className="h-6 w-6 text-primary-foreground" />
                <DialogTitle>
                  {t('settings.sessionStore.dialog.title')}
                </DialogTitle>
              </div>
              <DialogDescription className="text-left pt-2">
                {t('settings.sessionStore.dialog.description')}
              </DialogDescription>
            </DialogHeader>

            <div className="space-y-3 py-4">
              {state.closedEarly && (
                <Alert>
                  <AlertDescription>
                    {t('settings.sessionStore.dialog.closedEarly')}
                  </AlertDescription>
                </Alert>
              )}
              <OAuthSignInButton
                provider="github"
                className="w-full"
                onClick={handleSignIn}
              />
            </div>

            <DialogFooter>
              <Button variant="ghost" onClick={handleClose}>
                {t('buttons.cancel', { ns: 'common' })}
              </Button>
            </DialogFooter>
          </>
        );

      case 'waiting':
        return (
          <>
            <DialogHeader>
              <div className="flex items-center gap-3">
                <LogIn className="h-6 w-6 text-primary-foreground" />
                <DialogTitle>
                  {t('settings.sessionStore.dialog.waitingTitle')}
                </DialogTitle>
              </div>
              <DialogDescription className="text-left pt-2">
                {t('settings.sessionStore.dialog.waitingDescription')}
              </DialogDescription>
            </DialogHeader>

            <div className="space-y-4 py-6">
              <div className="flex items-center justify-center gap-3 text-sm text-muted-foreground">
                <Loader2 className="h-5 w-5 animate-spin" />
                <span>{t('settings.sessionStore.dialog.waiting')}</span>
              </div>
              <p className="text-sm text-center text-muted-foreground">
                {t('settings.sessionStore.dialog.popupInstructions')}
              </p>
            </div>

            <DialogFooter className="gap-2 sm:gap-0">
              <Button variant="ghost" onClick={handleBack}>
                {t('settings.sessionStore.dialog.back')}
              </Button>
              <Button variant="ghost" onClick={handleClose}>
                {t('buttons.cancel', { ns: 'common' })}
              </Button>
            </DialogFooter>
          </>
        );

      case 'success':
        return (
          <DialogHeader>
            <DialogTitle>
              {t('settings.sessionStore.dialog.successTitle')}
            </DialogTitle>
            {state.email ? (
              <DialogDescription className="text-left pt-2">
                {t('settings.sessionStore.dialog.signedInAs', {
                  email: state.email,
                })}
              </DialogDescription>
            ) : null}
          </DialogHeader>
        );

      case 'error':
        return (
          <>
            <DialogHeader>
              <DialogTitle>
                {t('settings.sessionStore.dialog.errorTitle')}
              </DialogTitle>
            </DialogHeader>

            <div className="py-4">
              <Alert variant="destructive">
                <AlertDescription>{state.message}</AlertDescription>
              </Alert>
            </div>

            <DialogFooter className="gap-2 sm:gap-0">
              <Button variant="ghost" onClick={handleBack}>
                {t('settings.sessionStore.dialog.tryAgain')}
              </Button>
              <Button variant="ghost" onClick={handleClose}>
                {t('buttons.close', { ns: 'common' })}
              </Button>
            </DialogFooter>
          </>
        );
    }
  };

  return (
    <Dialog
      open={modal.visible}
      onOpenChange={(open) => {
        if (!open) handleClose();
      }}
    >
      <DialogContent className="sm:max-w-[500px]">
        {renderContent()}
      </DialogContent>
    </Dialog>
  );
});

export const SessionStoreSignInDialog = defineModal<void, boolean | null>(
  SessionStoreSignInDialogImpl
);

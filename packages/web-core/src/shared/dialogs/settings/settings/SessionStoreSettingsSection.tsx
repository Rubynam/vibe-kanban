import { useTranslation } from 'react-i18next';
import { SignInIcon, SignOutIcon, SpinnerIcon } from '@phosphor-icons/react';
import { PrimaryButton } from '@vibe/ui/components/PrimaryButton';
import { SessionStoreSignInDialog } from '@/shared/dialogs/global/SessionStoreSignInDialog';
import { useSessionStoreAuthStatus } from '@/shared/hooks/sessionStore/useSessionStoreAuthStatus';
import { useSessionStoreAuthMutations } from '@/shared/hooks/sessionStore/useSessionStoreAuthMutations';
import {
  SESSION_STORE_ENV_VARS,
  toAuthState,
} from '@/shared/lib/sessionStoreSession';
import { SettingsCard, SettingsField } from './shared/SettingsComponents';

export function SessionStoreSettingsSection() {
  const { t } = useTranslation('settings');
  const { data, isError, refetch } = useSessionStoreAuthStatus();
  const { logout } = useSessionStoreAuthMutations();
  const state = toAuthState(data);

  const body = () => {
    if (state.kind === 'loading') {
      if (isError) {
        return (
          <div className="space-y-3">
            <p className="text-sm text-error">
              {t('settings.sessionStore.statusError')}
            </p>
            <PrimaryButton
              variant="secondary"
              value={t('settings.sessionStore.retry')}
              onClick={() => void refetch()}
            />
          </div>
        );
      }
      return (
        <div className="flex items-center gap-2 text-sm text-low">
          <SpinnerIcon className="size-icon-sm animate-spin" />
          {t('settings.sessionStore.loading')}
        </div>
      );
    }

    if (state.kind === 'off') {
      return (
        <div className="space-y-2">
          <p className="text-sm text-normal">
            {t('settings.sessionStore.off.title')}
          </p>
          <p className="text-sm text-low">
            {t('settings.sessionStore.off.description')}
          </p>
          <ul className="list-disc pl-5 text-sm text-low">
            {SESSION_STORE_ENV_VARS.map((name) => (
              <li key={name}>
                <code className="font-ibm-plex-mono">{name}</code>
              </li>
            ))}
          </ul>
        </div>
      );
    }

    if (state.kind === 'signed_out') {
      return (
        <div className="space-y-3">
          <p className="text-sm text-low">
            {t('settings.sessionStore.signedOut.description')}
          </p>
          <PrimaryButton
            variant="secondary"
            value={t('settings.sessionStore.signIn')}
            onClick={() => void SessionStoreSignInDialog.show()}
          >
            <SignInIcon className="size-icon-xs mr-1" weight="bold" />
          </PrimaryButton>
        </div>
      );
    }

    return (
      <div className="space-y-4">
        <SettingsField label={t('settings.sessionStore.signedIn.email')}>
          <p className="text-sm text-normal">{state.email ?? '—'}</p>
        </SettingsField>
        <SettingsField label={t('settings.sessionStore.signedIn.orgId')}>
          <p className="text-sm text-normal font-ibm-plex-mono">
            {state.orgId}
          </p>
        </SettingsField>
        <PrimaryButton
          variant="secondary"
          value={t('settings.sessionStore.signOut')}
          onClick={() => logout.mutate()}
          disabled={logout.isPending}
          actionIcon={logout.isPending ? 'spinner' : undefined}
        >
          <SignOutIcon className="size-icon-xs mr-1" weight="bold" />
        </PrimaryButton>
      </div>
    );
  };

  return (
    <SettingsCard
      title={t('settings.sessionStore.title')}
      description={t('settings.sessionStore.description')}
    >
      {body()}
    </SettingsCard>
  );
}

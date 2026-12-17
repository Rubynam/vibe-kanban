// "Search past sessions" (AD-H18): tickets from the session store, through
// the local-server proxy only. Apart from the sidebar search and the command
// bar, which list local data.

import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { create, useModal } from '@ebay/nice-modal-react';
import type { SearchMode } from 'shared/session-store-types';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@vibe/ui/components/KeyboardDialog';
import { Alert, AlertDescription } from '@vibe/ui/components/Alert';
import { Button } from '@vibe/ui/components/Button';
import { Input } from '@vibe/ui/components/Input';
import { defineModal } from '@/shared/lib/modals';
import { sessionsApi } from '@/shared/lib/api';
import { useSessionStoreReader } from '@/shared/hooks/sessionStore/useSessionStoreReader';
import { useSessionStoreAuthStatus } from '@/shared/hooks/sessionStore/useSessionStoreAuthStatus';
import { toAuthState } from '@/shared/lib/sessionStoreSession';
import {
  answerRoom,
  canAnswer,
  dialogBody,
  errorKey,
  QUERY_MAX,
} from '../model/sessionSearch';
import { useSessionSearch } from '../model/useSessionSearch';
import { openTicket } from '../model/openTicket';
import { ClarificationPrompt } from './ClarificationPrompt';
import { TicketDetail } from './TicketDetail';
import { TicketResultItem } from './TicketResultItem';

export interface SessionSearchDialogProps {
  goToWorkspace: (workspaceId: string) => void;
  openSettings: () => void;
}

const MODES: SearchMode[] = ['hybrid', 'keyword', 'paraphrase'];

const SessionSearchDialogImpl = create<SessionSearchDialogProps>(
  ({ goToWorkspace, openSettings }) => {
    const modal = useModal();
    const { t } = useTranslation('common');
    const reader = useSessionStoreReader();
    const { data: authStatus } = useSessionStoreAuthStatus();
    const { search, state } = useSessionSearch(reader);
    const [draft, setDraft] = useState<string | null>(null);
    const [detail, setDetail] = useState<string | null>(null);
    const [openFailed, setOpenFailed] = useState(false);
    const query = draft ?? state.query;
    /** Bumped by every open and by close: a slower, older open is dropped. */
    const opening = useRef(0);

    // Another org or user: the detail open belongs to the old one.
    useEffect(() => setDetail(null), [reader]);

    const close = () => {
      opening.current += 1;
      modal.resolve();
      modal.remove();
    };

    const open = async (ticketId: string) => {
      const token = ++opening.current;
      const current = () => token === opening.current;
      setOpenFailed(false);
      try {
        const opened = await openTicket(ticketId, {
          localSession: (id) => sessionsApi.getById(encodeURIComponent(id)),
          goToWorkspace: (id) => {
            if (current()) goToWorkspace(id);
          },
        });
        if (!current()) return;
        if (opened.kind === 'local') close();
        else setDetail(opened.ticketId);
      } catch {
        if (current()) setOpenFailed(true);
      }
    };

    const pickMode = (mode: (typeof MODES)[number]) => {
      if (!search) return;
      // A typed, unsent query goes with the new mode.
      if (draft !== null && draft.trim() !== state.query) {
        setDraft(null);
        void search.search(draft, mode);
      } else {
        void search.setMode(mode);
      }
    };

    const body = () => {
      const kind = dialogBody(!!(reader && search), toAuthState(authStatus));
      if (kind === 'loading' || kind === 'unavailable') {
        return (
          <p className="text-sm text-low py-base" role="status">
            {t(
              kind === 'loading'
                ? 'sessionSearch.loading'
                : 'sessionSearch.unavailable'
            )}
          </p>
        );
      }
      // W5: no reader while signed out.
      if (!reader || !search) {
        return (
          <div className="space-y-base py-base">
            <p className="text-normal">
              {t('sessionSearch.signIn.description')}
            </p>
            <Button
              variant="outline"
              onClick={() => {
                close();
                openSettings();
              }}
            >
              {t('sessionSearch.signIn.openSettings')}
            </Button>
          </div>
        );
      }
      if (detail) {
        return (
          <TicketDetail
            reader={reader}
            ticketId={detail}
            onBack={() => setDetail(null)}
          />
        );
      }
      return (
        <div className="space-y-base">
          <form
            className="flex gap-half"
            onSubmit={(e) => {
              e.preventDefault();
              setDraft(null);
              void search.search(query, state.mode);
            }}
          >
            <Input
              autoFocus
              value={query}
              maxLength={QUERY_MAX}
              onChange={(e) => setDraft(e.target.value)}
              placeholder={t('sessionSearch.placeholder')}
              aria-label={t('sessionSearch.placeholder')}
            />
            <Button type="submit" disabled={!query.trim()}>
              {t('sessionSearch.search')}
            </Button>
          </form>
          <div
            className="flex gap-half"
            role="group"
            aria-label={t('sessionSearch.modeLabel')}
          >
            {MODES.map((mode) => (
              <Button
                key={mode}
                size="xs"
                aria-pressed={state.mode === mode}
                variant={state.mode === mode ? 'secondary' : 'ghost'}
                onClick={() => pickMode(mode)}
              >
                {t(`sessionSearch.modes.${mode}`)}
              </Button>
            ))}
          </div>
          {openFailed && (
            <Alert variant="destructive">
              <AlertDescription>
                {t('sessionSearch.detail.openFailed')}
              </AlertDescription>
            </Alert>
          )}
          <div aria-live="polite">{results()}</div>
        </div>
      );
    };

    const results = () => {
      if (!search) return null;
      if (state.status === 'loading') {
        return <p className="text-sm text-low">{t('sessionSearch.loading')}</p>;
      }
      if (state.status === 'error' || (state.error && !state.loadingMore)) {
        const key = errorKey(state.error ?? 'failed');
        return (
          <div className="space-y-half">
            {state.items.length > 0 && list()}
            <Alert variant="destructive">
              <AlertDescription>{t(key)}</AlertDescription>
            </Alert>
          </div>
        );
      }
      if (state.status !== 'ready') return null;
      return (
        <div className="space-y-half">
          {state.meta && state.meta.effective_mode !== state.meta.mode && (
            <p className="text-xs text-low">{t('sessionSearch.keywordOnly')}</p>
          )}
          {state.clarification ? (
            <ClarificationPrompt
              clarification={state.clarification}
              canAnswer={canAnswer(state)}
              answerRoom={answerRoom(state.query)}
              onAnswer={(text) => void search.answer(text)}
              onOpen={(id) => void open(id)}
            />
          ) : state.items.length === 0 ? (
            <p className="text-sm text-low">{t('sessionSearch.empty')}</p>
          ) : (
            list()
          )}
        </div>
      );
    };

    const list = () => (
      <>
        <ul className="space-y-half max-h-[50vh] overflow-y-auto">
          {state.items.map((ticket) => (
            <TicketResultItem
              key={ticket.ticket_id}
              ticket={ticket}
              onOpen={(id) => void open(id)}
            />
          ))}
        </ul>
        {state.hasMore && (
          <Button
            variant="outline"
            size="sm"
            disabled={state.loadingMore}
            onClick={() => void search?.loadMore()}
          >
            {state.loadingMore
              ? t('sessionSearch.loading')
              : t('sessionSearch.loadMore')}
          </Button>
        )}
      </>
    );

    return (
      <Dialog
        open={modal.visible}
        onOpenChange={(isOpen) => {
          if (!isOpen) close();
        }}
      >
        <DialogContent className="sm:max-w-[640px]">
          <DialogHeader>
            <DialogTitle>{t('sessionSearch.title')}</DialogTitle>
            <DialogDescription className="text-left">
              {t('sessionSearch.description')}
            </DialogDescription>
          </DialogHeader>
          {body()}
        </DialogContent>
      </Dialog>
    );
  }
);

export const SessionSearchDialog = defineModal<SessionSearchDialogProps, void>(
  SessionSearchDialogImpl
);

import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { GetSessionOutput } from 'shared/session-store-types';
import { Alert, AlertDescription } from '@vibe/ui/components/Alert';
import { Button } from '@vibe/ui/components/Button';
import type { SessionStoreReader } from '@/shared/lib/sessionStoreReader';
import { ticketTitle } from './TicketResultItem';

type Loaded =
  | { kind: 'loading' }
  | { kind: 'ready'; data: GetSessionOutput }
  | { kind: 'failed' };

/** A session this machine does not have, read-only from the session store. */
export function TicketDetail({
  reader,
  ticketId,
  onBack,
}: {
  reader: SessionStoreReader;
  ticketId: string;
  onBack: () => void;
}) {
  const { t } = useTranslation('common');
  const [loaded, setLoaded] = useState<Loaded>({ kind: 'loading' });
  useEffect(() => {
    let live = true;
    setLoaded({ kind: 'loading' });
    reader.get(ticketId).then(
      (r) => {
        if (!live) return;
        setLoaded({ kind: 'ready', data: r.data });
        void r.revalidated?.then((fresh) => {
          if (live && fresh) setLoaded({ kind: 'ready', data: fresh });
        });
      },
      () => live && setLoaded({ kind: 'failed' })
    );
    return () => {
      live = false;
    };
  }, [reader, ticketId]);

  return (
    <div className="space-y-half">
      <Button variant="ghost" size="sm" onClick={onBack}>
        {t('sessionSearch.detail.back')}
      </Button>
      <p className="text-xs text-low">{t('sessionSearch.detail.readOnly')}</p>
      {loaded.kind === 'loading' && (
        <p className="text-sm text-low">{t('sessionSearch.loading')}</p>
      )}
      {loaded.kind === 'failed' && (
        <Alert variant="destructive">
          <AlertDescription>
            {t('sessionSearch.detail.loadFailed')}
          </AlertDescription>
        </Alert>
      )}
      {loaded.kind === 'ready' && (
        <div className="space-y-half">
          <h3 className="font-medium">
            {ticketTitle(
              loaded.data.session.name ?? '_',
              t('sessionSearch.untitled')
            )}
          </h3>
          <p className="text-sm text-low">
            {loaded.data.session.project_name} ·{' '}
            {t(`sessionSearch.status.${loaded.data.session.status}`)}
          </p>
          {loaded.data.session.last_summary && (
            <p className="text-sm whitespace-pre-wrap">
              {loaded.data.session.last_summary}
            </p>
          )}
          <ol className="space-y-half max-h-[40vh] overflow-y-auto">
            {loaded.data.turns.map((turn) => (
              <li key={turn.turn_id} className="rounded-sm border p-half">
                {turn.prompt_snippet && (
                  <p className="text-sm whitespace-pre-wrap">
                    {turn.prompt_snippet}
                  </p>
                )}
                {turn.summary_snippet && (
                  <p className="text-sm text-low whitespace-pre-wrap">
                    {turn.summary_snippet}
                  </p>
                )}
              </li>
            ))}
          </ol>
        </div>
      )}
    </div>
  );
}

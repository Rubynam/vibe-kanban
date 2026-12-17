import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { ClarificationDto } from 'shared/session-store-types';
import { Alert, AlertDescription } from '@vibe/ui/components/Alert';
import { Button } from '@vibe/ui/components/Button';
import { Input } from '@vibe/ui/components/Input';
import { clarificationText } from '../model/clarification';
import { NearMissItem } from './TicketResultItem';

/** One localized question; the answer goes to `onAnswer` (W2). */
export function ClarificationPrompt({
  clarification,
  canAnswer,
  answerRoom,
  onAnswer,
  onOpen,
}: {
  clarification: ClarificationDto;
  canAnswer: boolean;
  /** Characters left before the query reaches the server's limit. */
  answerRoom: number;
  onAnswer: (text: string) => void;
  onOpen: (ticketId: string) => void;
}) {
  const { t } = useTranslation('common');
  const [answer, setAnswer] = useState('');
  const text = clarificationText(clarification);
  return (
    <div className="space-y-half">
      <Alert>
        <AlertDescription>
          <p>{t(text.questionKey)}</p>
          {text.statusCounts.length > 0 && (
            <p className="text-sm text-low">
              {text.statusCounts
                .map(({ status, count }) =>
                  t('sessionSearch.statusCount', {
                    status: t(`sessionSearch.status.${status}`),
                    count,
                  })
                )
                .join(', ')}
            </p>
          )}
          {text.slotKeys.length > 0 && (
            <ul className="list-disc pl-double text-sm text-low">
              {text.slotKeys.map((key) => (
                <li key={key}>{t(key)}</li>
              ))}
            </ul>
          )}
        </AlertDescription>
      </Alert>
      {clarification.candidates.length > 0 && (
        <div>
          <p className="text-sm font-medium">
            {t('sessionSearch.clarify.candidates')}
          </p>
          <ul className="space-y-half">
            {clarification.candidates.map((c) => (
              <NearMissItem key={c.ticket_id} candidate={c} onOpen={onOpen} />
            ))}
          </ul>
        </div>
      )}
      {canAnswer && answerRoom > 0 && (
        <form
          className="flex gap-half"
          onSubmit={(e) => {
            e.preventDefault();
            onAnswer(answer);
            setAnswer('');
          }}
        >
          <Input
            value={answer}
            maxLength={answerRoom}
            onChange={(e) => setAnswer(e.target.value)}
            placeholder={t('sessionSearch.clarify.answerPlaceholder')}
            aria-label={t('sessionSearch.clarify.answerPlaceholder')}
          />
          <Button type="submit" variant="outline" disabled={!answer.trim()}>
            {t('sessionSearch.clarify.answer')}
          </Button>
        </form>
      )}
    </div>
  );
}

import { useTranslation } from 'react-i18next';
import type { NearMissDto, TicketDto } from 'shared/session-store-types';
import { Badge } from '@vibe/ui/components/Badge';

/** `"_"` is the server's title for a session without a name. */
export const ticketTitle = (title: string, untitled: string) =>
  title === '_' ? untitled : title;

const percent = (similarity: number) => Math.round(similarity * 100);

export function TicketResultItem({
  ticket,
  onOpen,
}: {
  ticket: TicketDto;
  onOpen: (ticketId: string) => void;
}) {
  const { t } = useTranslation('common');
  const { match } = ticket;
  return (
    <li>
      <button
        type="button"
        className="w-full text-left rounded-sm border px-base py-half hover:bg-secondary"
        onClick={() => onOpen(ticket.ticket_id)}
      >
        <div className="flex items-center gap-half">
          <span className="font-medium truncate flex-1">
            {ticketTitle(ticket.title, t('sessionSearch.untitled'))}
          </span>
          <Badge variant="outline">
            {t(`sessionSearch.status.${ticket.status}`)}
          </Badge>
        </div>
        <p className="text-sm text-low line-clamp-2 whitespace-pre-wrap">
          {ticket.content.text}
        </p>
        <div className="flex flex-wrap items-center gap-half text-xs text-low">
          {match.by.map((by) => (
            <Badge key={by} variant="secondary">
              {t(`sessionSearch.matchedBy.${by}`)}
            </Badge>
          ))}
          {match.matched_keywords.length > 0 && (
            <span>{match.matched_keywords.join(', ')}</span>
          )}
          {match.similarity !== null && (
            <span>
              {t('sessionSearch.similarity', {
                value: percent(match.similarity),
              })}
            </span>
          )}
        </div>
      </button>
    </li>
  );
}

export function NearMissItem({
  candidate,
  onOpen,
}: {
  candidate: NearMissDto;
  onOpen: (ticketId: string) => void;
}) {
  const { t } = useTranslation('common');
  return (
    <li>
      <button
        type="button"
        className="w-full text-left rounded-sm border border-dashed px-base py-half hover:bg-secondary"
        onClick={() => onOpen(candidate.ticket_id)}
      >
        <div className="flex items-center gap-half">
          <span className="truncate flex-1">
            {ticketTitle(candidate.title, t('sessionSearch.untitled'))}
          </span>
          <span className="text-xs text-low">
            {t('sessionSearch.similarity', {
              value: percent(candidate.similarity),
            })}
          </span>
        </div>
        <p className="text-sm text-low line-clamp-2">{candidate.snippet}</p>
      </button>
    </li>
  );
}

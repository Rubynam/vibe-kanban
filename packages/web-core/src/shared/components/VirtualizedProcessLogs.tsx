import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  type HTMLAttributes,
} from 'react';
import { useTranslation } from 'react-i18next';
import {
  Virtuoso,
  type ItemContent,
  type VirtuosoHandle,
} from 'react-virtuoso';
import { WarningCircleIcon } from '@phosphor-icons/react/dist/ssr';
import RawLogText from '@/shared/components/RawLogText';
import type { PatchType } from 'shared/types';

export type LogEntry = Extract<
  PatchType,
  { type: 'STDOUT' } | { type: 'STDERR' }
>;

export interface VirtualizedProcessLogsProps {
  logs: LogEntry[];
  error: string | null;
  searchQuery: string;
  matchIndices: number[];
  currentMatchIndex: number;
}

interface SearchContext {
  searchQuery: string;
  matchIndices: number[];
  currentMatchIndex: number;
}

const AT_BOTTOM_THRESHOLD_PX = 4;
const SCROLL_UP_KEYS = ['ArrowUp', 'PageUp', 'Home'];

const INITIAL_LOCATION = { index: 'LAST', align: 'end' } as const;

const renderLogEntry: ItemContent<LogEntry, SearchContext> = (
  index,
  data,
  context
) => {
  const isMatch = context.matchIndices.includes(index);
  const isCurrentMatch =
    context.matchIndices[context.currentMatchIndex] === index;

  return (
    <RawLogText
      content={data.content}
      channel={data.type === 'STDERR' ? 'stderr' : 'stdout'}
      className="text-sm px-4 py-1"
      linkifyUrls
      searchQuery={isMatch ? context.searchQuery : undefined}
      isCurrentMatch={isCurrentMatch}
    />
  );
};

// Keeps the list pinned to the bottom until the user scrolls up. Virtuoso's
// followOutput is not enough here: log history is replayed one entry per
// message, which outruns its measuring and makes it stop following for good.
// Scroll positions also move while items are measured, so only real user input
// releases the pin.
function useStickToBottom() {
  const scrollerRef = useRef<HTMLElement | null>(null);
  const isStuckRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  const frameRef = useRef<number | null>(null);

  const setScroller = useCallback((element: HTMLElement | Window | null) => {
    scrollerRef.current = element instanceof HTMLElement ? element : null;
    isStuckRef.current = true;
    lastScrollTopRef.current = 0;
    if (!element && frameRef.current !== null) {
      cancelAnimationFrame(frameRef.current);
      frameRef.current = null;
    }
  }, []);

  const release = useCallback(() => {
    isStuckRef.current = false;
  }, []);

  const scrollerProps = useMemo<HTMLAttributes<HTMLDivElement>>(
    () => ({
      // Capture, to read the position before Virtuoso renders and resizes.
      onScrollCapture: (event) => {
        const { scrollTop, scrollHeight, clientHeight } = event.currentTarget;
        const movedDown = scrollTop > lastScrollTopRef.current;
        lastScrollTopRef.current = scrollTop;
        const distance = scrollHeight - scrollTop - clientHeight;
        if (movedDown && distance <= AT_BOTTOM_THRESHOLD_PX) {
          isStuckRef.current = true;
        }
      },
      onWheel: (event) => {
        if (event.deltaY < 0) release();
      },
      onTouchMove: release,
      onKeyDown: (event) => {
        if (SCROLL_UP_KEYS.includes(event.key)) release();
      },
      onPointerDown: (event) => {
        // Only the scrollbar targets the scroller itself.
        if (event.target === event.currentTarget) release();
      },
    }),
    [release]
  );

  const onHeightChanged = useCallback(() => {
    if (frameRef.current !== null) return;
    // Wait for the new height to reach the DOM.
    frameRef.current = requestAnimationFrame(() => {
      frameRef.current = null;
      const scroller = scrollerRef.current;
      if (scroller && isStuckRef.current) {
        scroller.scrollTop = scroller.scrollHeight;
      }
    });
  }, []);

  return { setScroller, scrollerProps, onHeightChanged, release };
}

export function VirtualizedProcessLogs({
  logs,
  error,
  searchQuery,
  matchIndices,
  currentMatchIndex,
}: VirtualizedProcessLogsProps) {
  const { t } = useTranslation('tasks');
  const { setScroller, scrollerProps, onHeightChanged, release } =
    useStickToBottom();
  const virtuosoRef = useRef<VirtuosoHandle>(null);
  const prevCurrentMatchRef = useRef<number | undefined>(undefined);

  // Scroll to current match when it changes
  useEffect(() => {
    if (
      matchIndices.length > 0 &&
      currentMatchIndex >= 0 &&
      currentMatchIndex !== prevCurrentMatchRef.current
    ) {
      const logIndex = matchIndices[currentMatchIndex];
      release();
      // Not smooth: over unmeasured items a smooth scroll misses its target.
      virtuosoRef.current?.scrollToIndex({
        index: logIndex,
        align: 'center',
      });
      prevCurrentMatchRef.current = currentMatchIndex;
    }
  }, [currentMatchIndex, matchIndices, release]);

  if (logs.length === 0 && !error) {
    return (
      <div className="h-full flex items-center justify-center">
        <p className="text-center text-muted-foreground text-sm">
          {t('processes.noLogsAvailable')}
        </p>
      </div>
    );
  }

  if (error && logs.length === 0) {
    return (
      <div className="h-full flex items-center justify-center">
        <p className="text-center text-destructive text-sm">
          <WarningCircleIcon className="size-icon-base inline mr-2" />
          {error}
        </p>
      </div>
    );
  }

  const context: SearchContext = {
    searchQuery,
    matchIndices,
    currentMatchIndex,
  };

  return (
    <Virtuoso<LogEntry, SearchContext>
      {...scrollerProps}
      ref={virtuosoRef}
      className="h-full"
      data={logs}
      context={context}
      initialTopMostItemIndex={INITIAL_LOCATION}
      scrollerRef={setScroller}
      totalListHeightChanged={onHeightChanged}
      itemContent={renderLogEntry}
    />
  );
}

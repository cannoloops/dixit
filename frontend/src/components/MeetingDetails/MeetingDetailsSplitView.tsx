'use client';

import { useCallback, useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { FileText, ScrollText } from 'lucide-react';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { t } from '@/i18n/meeting';
import { cn } from '@/lib/utils';
const STORAGE_KEY = 'meetily.meetingDetails.transcriptPaneRatio';
// The transcript is the main column; the summary is the panel on the right.
const DEFAULT_RATIO = 0.65;
const MIN_RATIO = 0.35;
const MAX_RATIO = 0.75;
// Columns side by side need 24rem of transcript and 26rem of summary; below that, tabs. Measured on
// the view, not the window: the sidebar takes 16rem of it.
const TWO_COLUMNS_MIN_PX = 800;

const TABS = [
  { value: 'transcript' as const, label: t('transcript'), icon: FileText },
  { value: 'summary' as const, label: t('summary'), icon: ScrollText },
];

function readStoredRatio(): number {
  if (typeof window === 'undefined') return DEFAULT_RATIO;
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    const n = raw == null ? NaN : Number(raw);
    return Number.isFinite(n) && n >= MIN_RATIO && n <= MAX_RATIO ? n : DEFAULT_RATIO;
  } catch {
    return DEFAULT_RATIO;
  }
}

function writeStoredRatio(value: number): void {
  try {
    localStorage.setItem(STORAGE_KEY, String(value));
  } catch {
    // Layout persistence is optional.
  }
}

export type MeetingDetailsTab = 'transcript' | 'summary';

interface MeetingDetailsSplitViewProps {
  transcript: ReactNode;
  summary: ReactNode;
  activeTab: MeetingDetailsTab;
  onTabChange: (tab: MeetingDetailsTab) => void;
}

export function MeetingDetailsSplitView({
  transcript,
  summary,
  activeTab,
  onTabChange,
}: MeetingDetailsSplitViewProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const [ratio, setRatio] = useState(DEFAULT_RATIO);
  const rootRef = useRef<HTMLDivElement>(null);
  const [wide, setWide] = useState(true);
  const dragging = useRef(false);
  const clampRatio = (value: number) => Math.min(MAX_RATIO, Math.max(MIN_RATIO, value));

  useEffect(() => {
    setRatio(readStoredRatio());
  }, []);

  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const observer = new ResizeObserver(([entry]) => setWide(entry.contentRect.width >= TWO_COLUMNS_MIN_PX));
    observer.observe(root);
    return () => observer.disconnect();
  }, []);

  const onPointerDown = useCallback((event: React.PointerEvent) => {
    event.preventDefault();
    dragging.current = true;
    event.currentTarget.setPointerCapture(event.pointerId);
  }, []);

  const onPointerMove = useCallback((event: React.PointerEvent) => {
    if (!dragging.current || !containerRef.current) return;
    const rect = containerRef.current.getBoundingClientRect();
    setRatio(clampRatio((event.clientX - rect.left) / rect.width));
  }, []);

  const onPointerUp = useCallback(() => {
    if (!dragging.current) return;
    dragging.current = false;
    setRatio((current) => {
      writeStoredRatio(current);
      return current;
    });
  }, []);

  const onSeparatorKeyDown = useCallback((event: React.KeyboardEvent) => {
    const current = ratio;
    const next =
      event.key === 'ArrowLeft' ? clampRatio(current - 0.05) :
      event.key === 'ArrowRight' ? clampRatio(current + 0.05) :
      event.key === 'Home' ? MIN_RATIO :
      event.key === 'End' ? MAX_RATIO :
      null;
    if (next === null) return;
    event.preventDefault();
    setRatio(next);
    writeStoredRatio(next);
  }, [ratio]);

  const transcriptPanelProps = wide
    ? { role: 'region' as const, 'aria-label': t('transcript'), tabIndex: -1 }
    : {};
  const summaryPanelProps = wide
    ? { role: 'region' as const, 'aria-label': t('summary'), tabIndex: -1 }
    : {};

  return (
    <Tabs
      ref={rootRef}
      value={activeTab}
      onValueChange={(value) => onTabChange(value as MeetingDetailsTab)}
      className="flex flex-1 min-h-0 min-w-0 flex-col overflow-hidden"
    >
      <div className={cn('shrink-0 bg-background px-4', wide && 'hidden')}>
        <TabsList className="w-full justify-start">
          {TABS.map((tab) => {
            const Icon = tab.icon;
            return (
              <TabsTrigger key={tab.value} value={tab.value} className="gap-2">
                <Icon className="h-4 w-4" />
                {tab.label}
              </TabsTrigger>
            );
          })}
        </TabsList>
      </div>
      <div
        ref={containerRef}
        className={cn('flex flex-1 min-h-0 min-w-0', wide ? 'flex-row' : 'flex-col')}
        style={{ '--transcript-pane-width': `${ratio * 100}%` } as CSSProperties}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
      >
        <TabsContent
          value="transcript"
          forceMount
          className={cn(
            'mt-0 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden',
            wide && 'w-[clamp(24rem,var(--transcript-pane-width),calc(100%-26rem))] flex-none data-[state=inactive]:flex'
          )}
          {...transcriptPanelProps}
        >
          {transcript}
        </TabsContent>
        <div
          role="separator"
          aria-orientation="vertical"
          aria-valuenow={Math.round(ratio * 100)}
          aria-valuemin={Math.round(MIN_RATIO * 100)}
          aria-valuemax={Math.round(MAX_RATIO * 100)}
          aria-valuetext={t('resizeValue', { n: Math.round(ratio * 100) })}
          aria-label={t('resizePanels')}
          tabIndex={0}
          className={cn(
            'group relative z-10 -mx-1 w-2 shrink-0 cursor-col-resize items-stretch justify-center focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring',
            wide ? 'flex' : 'hidden'
          )}
          onPointerDown={onPointerDown}
          onKeyDown={onSeparatorKeyDown}
        >
          <div className="h-full w-px bg-border transition-colors duration-150 group-hover:bg-foreground/30 group-active:bg-primary" />
        </div>
        <TabsContent
          value="summary"
          forceMount
          className={cn(
            'mt-0 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden',
            wide && 'data-[state=inactive]:flex'
          )}
          {...summaryPanelProps}
        >
          {summary}
        </TabsContent>
      </div>
    </Tabs>
  );
}

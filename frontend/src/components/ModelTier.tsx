'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { toast } from 'sonner';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getVersion } from '@tauri-apps/api/app';
import { Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/progress';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { SettingsSection, SettingRow } from '@/components/molecules/form-components/setting-row';
import { NOTES_SEEN_KEY } from '@/components/WhatsNew';
import { locale } from '@/i18n';
import { t } from '@/i18n/settings';

type Tier = 'base' | 'medium' | 'high';
interface TierInfo { tier: Tier; whisperModel: string; whisperBytes: number; downloadBytes: number }
interface TiersState { recommended: Tier; current: Tier | null; tiers: TierInfo[]; downloading: boolean }

// ponytail: per-Mac flag in localStorage, like the news; if it gets wiped the prompt shows once more.
const PROMPTED_KEY = 'dixit-model-tier-prompted';

const gb = (bytes: number) =>
  `${(bytes / 1e9).toLocaleString(locale, { minimumFractionDigits: 1, maximumFractionDigits: 1 })} GB`;

const NAME = { base: 'tierBase', medium: 'tierMedium', high: 'tierHigh' } as const;
const DESC = { base: 'tierBaseDesc', medium: 'tierMediumDesc', high: 'tierHighDesc' } as const;
const RANK: Record<Tier, number> = { base: 0, medium: 1, high: 2 };

/** Tiers from the backend, plus the switch with its download progress. */
function useTiers(onFailure?: (error: string) => void) {
  const [state, setState] = useState<TiersState | null>(null);
  const [busy, setBusy] = useState<Tier | null>(null);
  const [progress, setProgress] = useState<{ downloadedBytes: number; totalBytes: number } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);

  const reload = useCallback(() => {
    setLoadFailed(false);
    return invoke<TiersState>('model_tiers').then(setState).catch((e) => {
      console.error(e);
      setLoadFailed(true);
    });
  }, []);

  useEffect(() => {
    reload();
    const unlisten = listen<{ downloadedBytes: number; totalBytes: number }>('model-tier-progress', (e) => setProgress(e.payload));
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [reload]);

  // A download started before this view was opened has no event for its end: ask until it is over.
  useEffect(() => {
    if (!state?.downloading || busy) return;
    const id = setTimeout(reload, 2000);
    return () => clearTimeout(id);
  }, [state, busy, reload]);

  const switchTo = async (tier: Tier) => {
    setBusy(tier);
    setError(null);
    setProgress(null);
    try {
      await invoke('model_tier_set', { tier });
      await reload();
      return true;
    } catch (e) {
      const message = String(e).includes('already in progress') ? t('tierAlreadyDownloading') : String(e);
      setError(message);
      onFailure?.(message);
      return false;
    } finally {
      setBusy(null);
    }
  };

  return { state, busy, progress, error, loadFailed, reload, switchTo };
}

function SwitchProgress({ progress }: { progress: { downloadedBytes: number; totalBytes: number } | null }) {
  const percent = progress?.totalBytes ? (progress.downloadedBytes / progress.totalBytes) * 100 : 0;
  return (
    <div className="space-y-1.5" role="status">
      <Progress value={percent} aria-label={t('tierDownloading')} className="h-1.5 rounded-sm bg-secondary" />
      <p className="flex items-center gap-2 text-xs tabular-nums text-muted-foreground">
        <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden />
        {progress ? `${t('tierDownloading')} ${gb(progress.downloadedBytes)} / ${gb(progress.totalBytes)}` : t('tierSwitching')}
      </p>
    </div>
  );
}

/** Settings › Trascrizione: Base, Medium, High, with the one recommended for this Mac. */
export function ModelTierSettings({ onChange }: { onChange?: (whisperModel: string) => void }) {
  const { state, busy, progress, error, loadFailed, reload, switchTo } = useTiers();
  const wasDownloading = useRef(false);
  useEffect(() => {
    if (!state) return;
    if (wasDownloading.current && !state.downloading) {
      const info = state.tiers.find((i) => i.tier === state.current);
      if (info) onChange?.(info.whisperModel);
    }
    wasDownloading.current = state.downloading;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state]);

  if (loadFailed && !state) {
    return (
      <div className="flex items-center gap-3" role="alert">
        <p className="text-sm text-error">{t('loadFailed')}</p>
        <Button size="sm" variant="outline" onClick={reload}>{t('retry')}</Button>
      </div>
    );
  }
  if (!state) return null;
  const running = busy !== null || state.downloading;

  return (
    <div className="space-y-3">
      <SettingsSection title={t('tierSection')} description={t('tierSectionDesc')}>
        {state.tiers.map((info) => {
          const current = state.current === info.tier;
          return (
            <SettingRow
              key={info.tier}
              label={t(NAME[info.tier])}
              description={
                <>
                  {t(DESC[info.tier], { size: gb(info.whisperBytes) })}
                  {!current && info.downloadBytes > 0 && <> {t('tierToDownload', { size: gb(info.downloadBytes) })}</>}
                </>
              }
            >
              {state.recommended === info.tier && (
                <span className="rounded-sm border border-border px-1.5 py-0.5 text-xs text-muted-foreground">{t('tierRecommended')}</span>
              )}
              {current ? (
                <span className="text-xs font-medium">{t('tierInUse')}</span>
              ) : (
                <Button size="sm" variant="outline" disabled={running} onClick={async () => (await switchTo(info.tier)) && onChange?.(info.whisperModel)}>
                  {busy === info.tier && <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden />}
                  {t('tierUse')}
                </Button>
              )}
            </SettingRow>
          );
        })}
      </SettingsSection>
      {state.current === null && <p className="text-xs text-muted-foreground">{t('tierCustom')}</p>}
      {running && <SwitchProgress progress={progress} />}
      {error && <p className="text-sm text-error" role="alert">{t('tierError')} <span className="text-xs text-muted-foreground">{error}</span></p>}
    </div>
  );
}

/** Once per Mac, at startup: the tier in use does not match the one recommended for this Mac. */
export function ModelTierPrompt() {
  const [open, setOpen] = useState(false);
  const openRef = useRef(open);
  openRef.current = open;
  // A download sent to the background still has to say that it failed.
  const { state, busy, progress, error, switchTo } = useTiers((e) => {
    if (!openRef.current) toast.error(t('tierError'), { description: e });
  });

  useEffect(() => {
    if (!state || state.current === null || state.current === state.recommended) return;
    try {
      if (localStorage.getItem(PROMPTED_KEY)) return;
    } catch {
      return;
    }
    // ponytail: the news of an update goes first; this waits for the next start.
    getVersion()
      .then((v) => {
        if (localStorage.getItem(NOTES_SEEN_KEY) === v) setOpen(true);
      })
      .catch(console.error);
  }, [state]);

  if (!state || state.current === null) return null;
  const target = state.tiers.find((i) => i.tier === state.recommended)!;
  const up = RANK[state.recommended] > RANK[state.current];

  const close = () => {
    try { localStorage.setItem(PROMPTED_KEY, '1'); } catch {}
    setOpen(false);
  };
  const accept = async () => {
    if (!(await switchTo(state.recommended))) return;
    if (!openRef.current) toast.success(t('tierSwitched', { tier: t(NAME[state.recommended]) }));
    close();
  };

  return (
    <Dialog open={open} onOpenChange={(o) => !o && (busy ? setOpen(false) : close())}>
      {/* Only the buttons (and the X) decide: a stray click or Esc must not count as "keep". */}
      <DialogContent
        className="gap-5 sm:max-w-lg"
        onFocusOutside={(e) => e.preventDefault()}
        onPointerDownOutside={(e) => e.preventDefault()}
        onEscapeKeyDown={(e) => e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="text-lg">{t('tierPromptTitle', { tier: t(NAME[state.recommended]) })}</DialogTitle>
          <DialogDescription>
            {t(up ? 'tierPromptUp' : 'tierPromptDown', { current: t(NAME[state.current]), tier: t(NAME[state.recommended]) })}{' '}
            {target.downloadBytes > 0 && t('tierToDownload', { size: gb(target.downloadBytes) })}
          </DialogDescription>
        </DialogHeader>
        {busy && <SwitchProgress progress={progress} />}
        {error && <p className="text-sm text-error" role="alert">{t('tierError')} <span className="text-xs text-muted-foreground">{error}</span></p>}
        <DialogFooter>
          <Button variant="ghost" onClick={busy ? () => setOpen(false) : close}>
            {busy ? t('tierBackground') : t('tierKeep', { tier: t(NAME[state.current]) })}
          </Button>
          <Button disabled={busy !== null} onClick={accept}>
            {t('tierSwitchTo', { tier: t(NAME[state.recommended]) })}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

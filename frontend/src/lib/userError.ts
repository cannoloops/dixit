import { t } from '@/i18n/app';

/** What to show of something thrown or sent by the core, which rejects with plain (mostly English) strings.
 *  Goes under a translated title. */
export const userError = (error: unknown): string => {
  const detail = error instanceof Error ? error.message : String(error);
  if (/no audio file found/i.test(detail)) return t('noAudioFile');
  return /already in progress/i.test(detail) ? t('alreadyRunning') : detail;
};

import { t } from '@/i18n/app';

const LABELS = {
  queued: 'stageQueued',
  copying: 'stageCopying',
  decoding: 'stageDecoding',
  resampling: 'stageResampling',
  vad: 'stageVad',
  transcribing: 'stageTranscribing',
  saving: 'stageSaving',
  complete: 'stageComplete',
} as const;

/** `stage` of the import and retranscription progress events, as the user reads it. */
export const stageLabel = (stage: string) => (stage in LABELS ? t(LABELS[stage as keyof typeof LABELS]) : stage);

import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { t } from '@/i18n/recording';

// The core's messages are in Italian only.
const CORE_ERRORS = {
  'Nota non trovata': 'noteNotFound',
  'Nota vuota': 'noteEmpty',
  'Nessuna registrazione in corso': 'noteNoRecording',
} as const;

export function noteError(error: unknown): string {
  const key = CORE_ERRORS[String(error) as keyof typeof CORE_ERRORS];
  return key ? t(key) : String(error);
}

async function run(command: string, args: Record<string, string>) {
  try {
    // The new list arrives with the `recording-notes` event.
    await invoke(command, args);
  } catch (error) {
    toast.error(t('noteSaveFailed'), { description: noteError(error) });
  }
}

export const editRecordingNote = (id: string, text: string) => run('recording_note_update', { id, text });
export const deleteRecordingNote = (id: string) => run('recording_note_delete', { id });

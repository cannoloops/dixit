import { makeT } from '.';

// Shared words used across areas. Area-specific copy lives in its own file (sidebar.ts, settings.ts, ...).
export const t = makeT({
  it: {
    recording: 'In registrazione',
    alreadyRunning: "Un'operazione è già in corso: aspetta che finisca.",
    noAudioFile: 'Questa riunione non ha un file audio: non si può ritrascrivere.',
    saved: 'Salvata',
    verifyNames: 'Nomi da verificare',
    cancelled: 'Annullata',
    processing: 'In elaborazione',
    me: 'Tu',
    others: 'Altri',
    speaker: 'Parlante {letter}',
    cancel: 'Annulla',
    save: 'Salva',
    close: 'Chiudi',
  },
  en: {
    recording: 'Recording',
    alreadyRunning: 'This is already running: wait for it to finish.',
    noAudioFile: 'This meeting has no audio file, so it cannot be transcribed again.',
    saved: 'Saved',
    verifyNames: 'Check names',
    cancelled: 'Cancelled',
    processing: 'Processing',
    me: 'You',
    others: 'Others',
    speaker: 'Speaker {letter}',
    cancel: 'Cancel',
    save: 'Save',
    close: 'Close',
  },
});

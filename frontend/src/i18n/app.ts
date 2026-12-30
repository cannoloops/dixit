import { makeT } from '.';

// Shared words used across areas. Area-specific copy lives in its own file (sidebar.ts, settings.ts, ...).
export const t = makeT({
  it: {
    recording: 'In registrazione',
    alreadyRunning: "Un'operazione è già in corso: aspetta che finisca.",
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

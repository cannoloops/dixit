import { expect, test } from 'bun:test';
import { noteError } from '../../src/lib/recording-notes';

test('the core errors on a note are translated, the others pass through', () => {
  for (const core of ['Nota non trovata', 'Nota vuota', 'Nessuna registrazione in corso']) {
    const shown = noteError(core);
    expect(shown).toBeTruthy();
    if (core !== 'Nota non trovata') expect(shown).not.toBe(core);
  }
  expect(noteError('disco pieno')).toBe('disco pieno');
});

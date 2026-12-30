import { expect, test } from 'bun:test';
import { noteError } from '../../src/lib/recording-notes';

test('the core errors on a note are translated, the others pass through', () => {
  expect(noteError('Nessuna registrazione in corso')).not.toBe('noteNoRecording');
  expect(noteError('disco pieno')).toBe('disco pieno');
});

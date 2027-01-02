import { expect, test } from 'bun:test';
import { transcriptLines } from '../../src/lib/copy-transcript';

const line = (at: number, text: string, speaker?: string) => ({ id: text, text, timestamp: '10:00:00', audio_start_time: at, speaker });

test('copied lines carry who is speaking, notes go in their place', () => {
  const out = transcriptLines(
    [line(0, 'ciao', 'Rossi Mario'), line(65, 'eccomi', 'Parlante A'), line(70, 'senza nome')],
    [{ id: 'n', text: 'da  rivedere', offset_ms: 30_000, created_at: '', updated_at: '' }],
    'Io',
  ).split('\n').map((l) => l.trim());
  expect(out[0]).toBe('[00:00] Rossi Mario: ciao');
  expect(out[1]).toMatch(/^> \S+ \[00:30\] da rivedere$/);
  expect(out[2]).toMatch(/^\[01:05\] \S+ A: eccomi$/);
  expect(out[3]).toBe('[01:10] senza nome');
});

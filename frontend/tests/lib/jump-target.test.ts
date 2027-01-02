import { expect, test } from 'bun:test';
import { jumpTargetId } from '../../src/lib/notes';

const segments = [
  { id: 'a', timestamp: 0, text: '' },
  { id: 'note', timestamp: 1, text: '', note: true },
  { id: 'b', timestamp: 2, text: '' },
];

test('a search offset counts transcript lines, not notes', () => {
  expect(jumpTargetId(segments, { offset: 1, nonce: 1 })).toBe('b');
  expect(jumpTargetId(segments, { offset: 5, nonce: 1 })).toBeUndefined();
  expect(jumpTargetId(segments, { id: 'note', nonce: 1 })).toBe('note');
});

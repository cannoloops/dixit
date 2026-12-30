import { expect, test } from 'bun:test';
import { parseNoRoom } from '../../src/lib/modelsError';

test('reads the sizes of the core’s "not enough space" error', () => {
  expect(parseNoRoom('Not enough disk space: free up 5.5 GB (9.0 GB to download, 4.0 GB free)')).toEqual({
    toFree: 5.5e9,
    toDownload: 9e9,
    available: 4e9,
  });
  expect(parseNoRoom('error sending request')).toBeNull();
});

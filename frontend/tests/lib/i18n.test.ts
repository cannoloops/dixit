import { expect, test } from 'bun:test';
import { readdirSync } from 'node:fs';
import { join } from 'node:path';

// Key parity is already enforced by tsc; placeholders are not.
const dir = join(import.meta.dir, '../../src/i18n');
const placeholders = (text: string) => (text.match(/\{\w+\}/g) ?? []).sort().join(' ');

for (const file of readdirSync(dir).filter((f) => f !== 'index.ts')) {
  test(`${file}: it and en use the same placeholders`, async () => {
    const { messages } = (await import(join(dir, file))).t;
    const differing = Object.keys(messages.it).filter(
      (key) => placeholders(messages.it[key]) !== placeholders(messages.en[key]),
    );
    expect(differing).toEqual([]);
  });
}

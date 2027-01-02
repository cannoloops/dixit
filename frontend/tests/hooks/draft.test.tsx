import { expect, test } from 'bun:test';
import { act, create } from 'react-test-renderer';
import { useDraft } from '../../src/hooks/useDraft';

// The summary model form works on a draft: browsing a cloud provider must not reach "Generate".
test('edits stay in the draft; a new saved value replaces them', async () => {
  const local = { provider: 'builtin-ai' };
  let form!: ReturnType<typeof useDraft<typeof local>>;
  function Form({ saved }: { saved: typeof local }) {
    form = useDraft(saved);
    return null;
  }
  let renderer!: ReturnType<typeof create>;
  await act(async () => { renderer = create(<Form saved={local} />); });
  await act(async () => form[1]({ provider: 'openai' }));
  expect(form[0].provider).toBe('openai');
  expect(local.provider).toBe('builtin-ai');

  await act(async () => renderer.update(<Form saved={local} />));
  expect(form[0].provider).toBe('openai');
  await act(async () => renderer.update(<Form saved={{ provider: 'claude' }} />));
  expect(form[0].provider).toBe('claude');
});

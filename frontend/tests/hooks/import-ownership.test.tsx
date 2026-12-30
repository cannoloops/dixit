import { afterAll, expect, mock, test } from 'bun:test';
import { act, create } from 'react-test-renderer';

const originals = {
  core: { ...await import('@tauri-apps/api/core') },
  event: { ...await import('@tauri-apps/api/event') },
};
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originals.core);
  mock.module('@tauri-apps/api/event', () => originals.event);
});

const handlers: Record<string, (e: { payload: unknown }) => unknown> = {};
mock.module('@tauri-apps/api/event', () => ({
  listen: async (name: string, fn: (e: { payload: unknown }) => unknown) => { handlers[name] = fn; return () => {}; },
  emit: async () => {},
}));
mock.module('@tauri-apps/api/core', () => ({ invoke: async () => ({}) }));
const { useImportAudio } = await import('../../src/hooks/useImportAudio');

// An agent's `transcribe_file` sends the same events as the dialog's own import.
test('an import started elsewhere does not drive the dialog', async () => {
  const completed = mock(() => {});
  const background = mock(() => {});
  let state!: ReturnType<typeof useImportAudio>;
  function View() {
    state = useImportAudio({ onComplete: completed, onBackgroundComplete: background });
    return null;
  }
  await act(async () => { create(<View />); });

  await act(async () => { handlers['import-progress']({ payload: { stage: 'vad', progress_percentage: 10 } }); });
  expect(state.isProcessing).toBe(false);
  await act(async () => { await handlers['import-complete']({ payload: { meeting_id: 'agent' } }); });
  expect(completed).not.toHaveBeenCalled();
  expect(background).toHaveBeenCalledTimes(1);
});

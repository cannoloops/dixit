import { expect, test } from 'bun:test';
import { audioAccess, systemAudioAfterPrompt } from '../../src/lib/permissions';

const devices = [{ device_type: 'Input' as const }, { device_type: 'Output' as const }];
const status = { microphone: 'authorized', system_audio: 'authorized', accessibility: 'denied' } as const;

test('a denied permission is missing even if the device is there', () => {
  expect(audioAccess(devices, { ...status, microphone: 'denied' })).toEqual({ hasMicrophone: false, hasSystemAudio: true });
  expect(audioAccess(devices, { ...status, system_audio: 'denied' })).toEqual({ hasMicrophone: true, hasSystemAudio: false });
  expect(audioAccess(devices, { ...status, microphone: 'not_determined' }).hasMicrophone).toBe(true);
  expect(audioAccess([], status)).toEqual({ hasMicrophone: false, hasSystemAudio: false });
});

test('system audio trusts macOS first, the trigger only on a second ask it cannot answer', () => {
  expect(systemAudioAfterPrompt('denied', true, true)).toBe('denied');
  expect(systemAudioAfterPrompt('not_determined', true, false)).toBe('not_determined');
  expect(systemAudioAfterPrompt('not_determined', true, true)).toBe('authorized');
  expect(systemAudioAfterPrompt('not_determined', false, true)).toBe('denied');
});

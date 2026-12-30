import { invoke } from '@tauri-apps/api/core';

export type PermissionState = 'authorized' | 'denied' | 'not_determined';

export interface PermissionsStatus {
  microphone: PermissionState;
  system_audio: PermissionState;
  accessibility: PermissionState;
}

/** The real state of the macOS permissions: a stream that opens proves nothing. */
export const readPermissions = () => invoke<PermissionsStatus>('permissions_status');

/**
 * State of system audio after asking. Its status comes from a private API: where it can't answer,
 * the first click leaves "not asked" (the macOS prompt may still be open) and only a second one
 * takes the trigger's result.
 */
export const systemAudioAfterPrompt = (real: PermissionState, triggered: boolean, askedBefore: boolean): PermissionState =>
  real !== 'not_determined' || !askedBefore ? real : triggered ? 'authorized' : 'denied';

/** What the live view can record. A permission not asked yet is not a problem: recording asks for it. */
export function audioAccess(devices: { device_type: 'Input' | 'Output' }[], status: PermissionsStatus) {
  return {
    hasMicrophone: status.microphone !== 'denied' && devices.some((d) => d.device_type === 'Input'),
    hasSystemAudio: status.system_audio !== 'denied' && devices.some((d) => d.device_type === 'Output'),
  };
}

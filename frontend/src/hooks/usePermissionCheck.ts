import { useState, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { audioAccess, readPermissions } from '@/lib/permissions';

export interface PermissionStatus {
  hasMicrophone: boolean;
  hasSystemAudio: boolean;
  isChecking: boolean;
  error: string | null;
}

export function usePermissionCheck() {
  const [status, setStatus] = useState<PermissionStatus>({
    hasMicrophone: false,
    hasSystemAudio: false,
    isChecking: true,
    error: null,
  });

  const checkPermissions = async (quiet = false) => {
    if (!quiet) setStatus(prev => ({ ...prev, isChecking: true, error: null }));

    try {
      const [devices, permissions] = await Promise.all([
        invoke<Array<{ name: string; device_type: 'Input' | 'Output' }>>('get_audio_devices'),
        readPermissions(),
      ]);
      const access = audioAccess(devices, permissions);
      setStatus({ ...access, isChecking: false, error: null });
      return access;
    } catch (error) {
      console.error('Failed to check audio permissions:', error);
      setStatus({
        hasMicrophone: false,
        hasSystemAudio: false,
        isChecking: false,
        error: error instanceof Error ? error.message : 'Failed to check permissions',
      });
      return { hasMicrophone: false, hasSystemAudio: false };
    }
  };

  const requestPermissions = async () => {
    try {
      // Trigger audio permission by trying to access devices
      await invoke('get_audio_devices');

      // Recheck after triggering
      setTimeout(() => {
        checkPermissions();
      }, 1000);
    } catch (error) {
      console.error('Failed to request permissions:', error);
    }
  };

  // On mount, and every time the user comes back (from System Settings, typically).
  useEffect(() => {
    checkPermissions();
    const recheck = () => checkPermissions(true);
    window.addEventListener('focus', recheck);
    return () => window.removeEventListener('focus', recheck);
  }, []);

  return {
    ...status,
    checkPermissions,
    requestPermissions,
  };
}

import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Mic, Volume2, Accessibility } from 'lucide-react';
import { toast } from 'sonner';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import type { PermissionStatus } from '@/types/onboarding';
import type { AutopilotSettingsValue } from '@/components/AutopilotSettings';
import { Button } from '@/components/ui/button';
import { readPermissions, systemAudioAfterPrompt } from '@/lib/permissions';
import { OnboardingContainer } from '../OnboardingContainer';
import { PermissionRow } from '../shared';
import { useOnboarding } from '@/contexts/OnboardingContext';
import { t } from '@/i18n/onboarding';

export function PermissionsStep() {
  const { setPermissionStatus, setPermissionsSkipped, permissions, completeOnboarding } = useOnboarding();
  const [pending, setPending] = useState<'microphone' | 'systemAudio' | null>(null);
  const [finishing, setFinishing] = useState(false);
  const askedSystemAudio = useRef(false);
  // Trascrivi: Accessibility (Teams window reading) and the user's speaker name
  const [accessibility, setAccessibility] = useState<PermissionStatus>('not_determined');
  const [displayName, setDisplayName] = useState('');

  useEffect(() => {
    invoke<AutopilotSettingsValue>('autopilot_get_settings')
      .then((s) => setDisplayName(s.user_display_name))
      .catch(console.error);
  }, []);

  // macOS grants permissions in its own dialogs and in System Settings, whenever the user gets
  // there: keep reading the real state.
  useEffect(() => {
    const sync = () =>
      readPermissions()
        .then((real) => {
          if (real.microphone !== 'not_determined') setPermissionStatus('microphone', real.microphone);
          if (real.system_audio !== 'not_determined') setPermissionStatus('systemAudio', real.system_audio);
          if (real.accessibility === 'authorized') setAccessibility('authorized');
        })
        .catch(console.error);
    sync();
    const timer = setInterval(sync, 2000);
    window.addEventListener('focus', sync);
    return () => {
      clearInterval(timer);
      window.removeEventListener('focus', sync);
    };
  }, [setPermissionStatus]);

  const handleAccessibilityAction = async () => {
    // Asked already: macOS does not show its prompt twice, so open the right pane.
    if (accessibility === 'denied') {
      await invoke('open_system_settings', { preferencePane: 'Privacy_Accessibility' }).catch(() =>
        toast.error(t('openSettingsFailed'), { description: t('accessibilityDenied') })
      );
      return;
    }
    await invoke<boolean>('autopilot_request_accessibility', { prompt: true });
    // Still missing after a few seconds: show where to fix it.
    setTimeout(() => setAccessibility((now) => (now === 'authorized' ? now : 'denied')), 4000);
  };

  const saveDisplayName = async () => {
    try {
      const current = await invoke<AutopilotSettingsValue>('autopilot_get_settings');
      await invoke('autopilot_save_settings', { settings: { ...current, user_display_name: displayName.trim() } });
    } catch (error) {
      console.error('[PermissionsStep] Failed to save display name:', error);
      toast.error(t('nameNotSaved'), { description: String(error) });
    }
  };

  // Request microphone permission
  const handleMicrophoneAction = async () => {
    if (pending) return;
    if (permissions.microphone === 'denied') {
      // Try to open system settings
      try {
        await invoke('open_system_settings', { preferencePane: 'Privacy_Microphone' });
      } catch {
        toast.error(t('openSettingsFailed'), { description: t('micDenied') });
      }
      return;
    }

    setPending('microphone');
    try {
      console.log('[PermissionsStep] Triggering microphone permission...');
      await invoke<boolean>('trigger_microphone_permission');
      // Not answered yet stays "not asked": the polling above picks up the answer.
      setPermissionStatus('microphone', (await readPermissions()).microphone);
    } catch (err) {
      console.error('[PermissionsStep] Failed to request microphone permission:', err);
      setPermissionStatus('microphone', 'denied');
    } finally {
      setPending(null);
    }
  };

  // Request system audio permission
  const handleSystemAudioAction = async () => {
    if (pending) return;
    if (permissions.systemAudio === 'denied') {
      // Try to open system settings
      try {
        await invoke('open_system_settings', { preferencePane: 'Privacy_ScreenCapture' });
      } catch {
        toast.error(t('openSettingsFailed'), { description: t('systemDenied') });
      }
      return;
    }

    setPending('systemAudio');
    try {
      console.log('[PermissionsStep] Triggering Audio Capture permission...');
      const triggered = await invoke<boolean>('trigger_system_audio_permission_command');
      const real = (await readPermissions()).system_audio;
      setPermissionStatus('systemAudio', systemAudioAfterPrompt(real, triggered, askedSystemAudio.current));
      askedSystemAudio.current = true;
    } catch (err) {
      console.error('[PermissionsStep] Failed to request system audio permission:', err);
      setPermissionStatus('systemAudio', 'denied');
    } finally {
      setPending(null);
    }
  };

  const handleFinish = async () => {
    if (finishing) return;
    setFinishing(true);
    await saveDisplayName();
    // Speaker model (26 MB) downloads in the background; attribution also fetches it on demand.
    invoke('speakers_ensure_model').catch((e) => console.error('Speaker model download failed:', e));
    try {
      await completeOnboarding();
      window.location.reload();
    } catch (error) {
      console.error('Failed to complete onboarding:', error);
      toast.error(t('finishFailed'));
      setFinishing(false);
    }
  };

  const handleSkip = async () => {
    setPermissionsSkipped(true);
    await handleFinish();
  };

  const allPermissionsGranted =
    permissions.microphone === 'authorized' &&
    permissions.systemAudio === 'authorized';

  return (
    <OnboardingContainer
      title={t('permissionsTitle')}
      description={t('permissionsDescription')}
      step={4}
      hideProgress={true}
      showNavigation={allPermissionsGranted}
      canGoNext={allPermissionsGranted}
    >
      <div className="divide-y divide-border border-y border-border">
        <PermissionRow
          icon={<Mic />}
          title={t('micName')}
          description={t('micPurpose')}
          deniedHint={t('micDenied')}
          status={permissions.microphone}
          isPending={pending === 'microphone'}
          onAction={handleMicrophoneAction}
        />

        <PermissionRow
          icon={<Volume2 />}
          title={t('systemName')}
          description={t('systemPurpose')}
          deniedHint={t('systemDenied')}
          status={permissions.systemAudio}
          isPending={pending === 'systemAudio'}
          onAction={handleSystemAudioAction}
        />

        {/* Accessibility (Trascrivi) */}
        <PermissionRow
          icon={<Accessibility />}
          title={t('accessibilityName')}
          description={t('accessibilityPurpose')}
          deniedHint={t('accessibilityDenied')}
          status={accessibility}
          onAction={handleAccessibilityAction}
        />
      </div>

      <div className="mt-6 space-y-1.5">
        <Label htmlFor="onboarding-display-name">{t('displayNameLabel')}</Label>
        <Input
          id="onboarding-display-name"
          value={displayName}
          placeholder={t('displayNamePlaceholder')}
          onChange={(e) => setDisplayName(e.target.value)}
          onBlur={saveDisplayName}
        />
        <p className="text-xs text-muted-foreground">{t('displayNameHint')}</p>
      </div>

      <div className="mt-8 space-y-3">
        {!allPermissionsGranted && <p className="text-xs text-muted-foreground">{t('permissionsNote')}</p>}
        <div className="flex items-center justify-between">
          <Button variant="ghost" onClick={handleSkip} disabled={finishing}>
            {t('doLater')}
          </Button>
          <Button size="lg" onClick={handleFinish} disabled={!allPermissionsGranted || finishing}>
            {t('finishSetup')}
          </Button>
        </div>
      </div>
    </OnboardingContainer>
  );
}

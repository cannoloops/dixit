import { LanguageSelection } from "@/components/LanguageSelection";
import { TranscriptSettings } from "@/components/TranscriptSettings";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { AlertCircle } from "lucide-react";
import { useConfig } from "@/contexts/ConfigContext";
import { useRecordingState } from "@/contexts/RecordingStateContext";
import { t } from "@/i18n/recording";
import { t as tApp } from "@/i18n/app";

type modalType = "languageSettings" | "modelSelector" | "chunkDropWarning";

/**
 * SettingsModals Component
 *
 * All settings dialogs of the live page, on the shared ui/dialog.
 * Uses ConfigContext and RecordingStateContext internally - no prop drilling needed!
 */

interface SettingsModalsProps {
  modals: {
    languageSettings: boolean;
    modelSelector: boolean;
    chunkDropWarning: boolean;
  };
  messages: {
    chunkDropWarning: string;
    modelSelector: string;
  };
  onClose: (name: modalType) => void;
}

export function SettingsModals({
  modals,
  messages,
  onClose,
}: SettingsModalsProps) {
  // Contexts
  const {
    selectedLanguage,
    setSelectedLanguage,
    transcriptModelConfig,
    setTranscriptModelConfig,
    showConfidenceIndicator,
    toggleConfidenceIndicator,
  } = useConfig();

  const { isRecording } = useRecordingState();

  // Radix calls onOpenChange(false) on Esc, outside click and the close button.
  const closeOn = (name: modalType) => (open: boolean) => {
    if (!open) onClose(name);
  };

  return <>
    {/* Language settings */}
    <Dialog open={modals.languageSettings} onOpenChange={closeOn('languageSettings')}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle>{t('transcriptionLanguage')}</DialogTitle>
        </DialogHeader>

        <LanguageSelection
          selectedLanguage={selectedLanguage}
          onLanguageChange={setSelectedLanguage}
          disabled={isRecording}
          provider={transcriptModelConfig.provider}
        />

        <DialogFooter>
          <Button onClick={() => onClose('languageSettings')}>{t('done')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>

    {/* Transcription model selection */}
    <Dialog open={modals.modelSelector} onOpenChange={closeOn('modelSelector')}>
      <DialogContent className="flex max-h-[85vh] max-w-3xl flex-col gap-0 p-0">
        <DialogHeader className="border-b border-border px-6 py-4">
          <DialogTitle>
            {messages.modelSelector ? t('modelSetupRequired') : t('transcriptionModel')}
          </DialogTitle>
        </DialogHeader>

        <div className="flex-1 overflow-y-auto px-6 py-4">
          <TranscriptSettings
            transcriptModelConfig={transcriptModelConfig}
            setTranscriptModelConfig={setTranscriptModelConfig}
            onModelSelect={() => onClose('modelSelector')}
          />
        </div>

        <div className="flex items-center justify-between gap-4 border-t border-border px-6 py-3">
          <label className="flex cursor-pointer items-center gap-3">
            <Switch
              checked={showConfidenceIndicator}
              onCheckedChange={toggleConfidenceIndicator}
            />
            <span>
              <span className="block text-sm font-medium">{t('showConfidence')}</span>
              <span className="block text-xs text-muted-foreground">{t('showConfidenceHint')}</span>
            </span>
          </label>

          <Button variant="outline" onClick={() => onClose('modelSelector')}>
            {messages.modelSelector ? tApp('cancel') : t('done')}
          </Button>
        </div>
      </DialogContent>
    </Dialog>

    {/* Transcription falling behind */}
    <Dialog open={modals.chunkDropWarning} onOpenChange={closeOn('chunkDropWarning')}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <AlertCircle className="h-4 w-4 text-primary" />
            {t('chunkDropTitle')}
          </DialogTitle>
          <DialogDescription>{messages.chunkDropWarning}</DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button variant="outline" onClick={() => onClose('chunkDropWarning')}>{tApp('close')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  </>
}

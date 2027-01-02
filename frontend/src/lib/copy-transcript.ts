import { speakerLabel } from '@/components/dixit';
import { t } from '@/i18n/meeting';
import { MeetingNote } from '@/lib/notes';
import { Transcript } from '@/types';

// Recording-relative [MM:SS]; old transcripts without it keep their wall-clock time.
function clock(seconds: number | undefined, fallback: string): string {
  if (seconds === undefined) return fallback;
  const total = Math.floor(seconds);
  return `[${String(Math.floor(total / 60)).padStart(2, '0')}:${String(total % 60).padStart(2, '0')}]`;
}

/** The lines of «Copy»: `[mm:ss] Name: text`, with the notes (`> Note [mm:ss] text`) between them. */
export function transcriptLines(transcripts: Transcript[], notes: MeetingNote[], me: string): string {
  const rows = [
    ...transcripts.map((line) => ({
      at: line.audio_start_time ?? 0,
      text: `${clock(line.audio_start_time, line.timestamp)} ${line.speaker ? `${speakerLabel(line.speaker, me)}: ` : ''}${line.text}  `,
    })),
    ...notes.map((n) => ({
      at: n.offset_ms / 1000,
      text: `> ${t('noteLabel')} ${clock(n.offset_ms / 1000, '')} ${n.text.replace(/\s+/g, ' ')}  `,
    })),
  ];
  // Stable sort: a note goes after the lines that start at or before it.
  return rows.sort((a, b) => a.at - b.at).map((r) => r.text).join('\n');
}

-- A meeting counts as changed when its transcript changes: the final transcript replacing the live
-- one, speaker names arriving or being renamed. Agents that ingest with `updated_since` (MCP
-- list_meetings) and the search index look at meetings.updated_at, which those writes left alone.
-- Same text format sqlx writes for a UTC date-time. Rewriting a line with what it already holds
-- (speaker names applied again) is not a change.
CREATE TRIGGER IF NOT EXISTS transcripts_insert_touch_meeting AFTER INSERT ON transcripts
BEGIN
    UPDATE meetings SET updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now') WHERE id = NEW.meeting_id;
END;

CREATE TRIGGER IF NOT EXISTS transcripts_update_touch_meeting AFTER UPDATE OF speaker, transcript ON transcripts
WHEN NEW.speaker IS NOT OLD.speaker OR NEW.transcript IS NOT OLD.transcript
BEGIN
    UPDATE meetings SET updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now') WHERE id = NEW.meeting_id;
END;

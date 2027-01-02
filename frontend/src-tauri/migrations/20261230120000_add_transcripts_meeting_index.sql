-- The meeting list (library::briefs: MCP tools, search index upkeep every two minutes) looks up each
-- meeting's transcript lines; without this index every lookup scanned the whole table.
CREATE INDEX IF NOT EXISTS idx_transcripts_meeting ON transcripts(meeting_id);

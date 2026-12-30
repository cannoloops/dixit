-- Dixit: 1 when the user chose the meeting's title (renamed by hand, or typed for an import or
-- for the MCP transcribe_file): the summary then leaves the title as it is.
-- Meetings that exist keep 0, so their next summary still appends its title as before.
ALTER TABLE meetings ADD COLUMN title_by_user INTEGER NOT NULL DEFAULT 0;

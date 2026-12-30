//! Read-only MCP tools over the saved meetings: `list_meetings`, `get_meeting`,
//! `search_transcripts`. (`live_transcript`, about the call in progress, lives in `mcp.rs`.)

use crate::library::{self, Brief, Meeting};
use crate::notes::Note;
use crate::search::{self, Hit};
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const DEFAULT_LIST: usize = 20;
const MAX_LIST: usize = 100;
const DEFAULT_HITS: usize = 10;
const MAX_HITS: usize = 50;
/// Silence longer than this starts a new turn even if the same person goes on speaking.
const TURN_GAP_SECS: f64 = 30.0;
/// A reply carries about this many characters of transcript unless `transcript_limit` says otherwise
/// (agents cut replies at ~25k characters, header, summary and notes included).
const TRANSCRIPT_CHARS: usize = 18_000;

pub fn definitions() -> Vec<Value> {
    let read_only = json!({"readOnlyHint": true});
    vec![
        json!({
            "name": "list_meetings",
            "description": "Meetings saved by Dixit, newest first: id, title, start, last change, duration, participants, \
                number of notes, whether a summary exists. Filter by period (`from`/`to` on the start) or by `updated_since` \
                (anything changed after it: transcript, summary or notes) to ingest only what is new. Paginated.",
            "inputSchema": {"type": "object", "properties": {
                "from": {"type": "string", "description": "Meetings that started at or after this (ISO 8601 date or date-time; a date is local midnight)"},
                "to": {"type": "string", "description": "Meetings that started before this (a date includes that whole day)"},
                "updated_since": {"type": "string", "description": "Only meetings changed after this ISO 8601 date-time (use the newest `updated_at` already ingested)"},
                "limit": {"type": "integer", "description": format!("Page size (default {DEFAULT_LIST}, max {MAX_LIST})")},
                "offset": {"type": "integer", "description": "Skip this many (default 0); `next_offset` in the reply continues"}
            }},
            "annotations": read_only,
        }),
        json!({
            "name": "get_meeting",
            "description": "One meeting in full: metadata, call type (sal, analisi, mix, altro), participants, transcript with speakers and times, summary \
                and the user's own notes (typed during the call, each with its instant). `format: markdown` is ready \
                to ingest into a wiki; `json` is structured.",
            "inputSchema": {"type": "object", "properties": {
                "id": {"type": "string", "description": "Meeting id from list_meetings or search_transcripts"},
                "include_notes": {"type": "boolean", "description": "Include the user's notes (default true)"},
                "include_transcript": {"type": "boolean", "description": "Include the transcript (default true); false for metadata, summary and notes only"},
                "transcript_offset": {"type": "integer", "description": "First transcript line to return (default 0); continue with `next_transcript_offset` from the reply"},
                "transcript_limit": {"type": "integer", "description": "How many transcript lines to return (default: as many as fit in ~18k characters; long meetings come in several pages). Only the first page (offset 0) carries the summary; in markdown later pages are just transcript lines to append"},
                "format": {"type": "string", "enum": ["json", "markdown"], "description": "Default json"}
            }, "required": ["id"]},
            "annotations": read_only,
        }),
        json!({
            "name": "search_transcripts",
            "description": "Search what was said in all meetings (transcripts, the user's notes and summaries). \
                `classic` finds words, \"quoted phrases\" and word starts, ignoring accents; `smart` finds passages by \
                meaning (\"performance problems\" finds \"the system is slow\"); `hybrid` (default) merges both. Each result \
                has the meeting, the instant in it (mm:ss from the start) and an excerpt; to read what was said around it call \
                get_meeting with the result's `transcript_offset` (the transcript line it starts at; null for a summary).",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "mode": {"type": "string", "enum": ["classic", "smart", "hybrid"], "description": "Default hybrid"},
                "limit": {"type": "integer", "description": format!("Default {DEFAULT_HITS}, max {MAX_HITS}")},
                "meeting_id": {"type": "string", "description": "Search only inside this meeting"}
            }, "required": ["query"]},
            "annotations": read_only,
        }),
    ]
}

/// None when `name` is not one of these tools; otherwise the text of the reply or an error message.
pub async fn call(pool: &SqlitePool, name: &str, args: &Value) -> Option<Result<String, String>> {
    Some(match name {
        "list_meetings" => list_meetings(pool, args).await,
        "get_meeting" => get_meeting(pool, args).await,
        "search_transcripts" => search_transcripts(pool, args).await,
        _ => return None,
    })
}

fn db_err(e: impl std::fmt::Display) -> String {
    format!("Database error: {e}")
}

/// Date (local midnight; `end` = the day after, so the day is included) or RFC 3339 date-time.
fn parse_bound(field: &str, s: &str, end: bool) -> Result<DateTime<Utc>, String> {
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Ok(d.with_timezone(&Utc));
    }
    // A date-time without offset is local time, as is a bare date (whole day, so `to` is exclusive of the next one).
    let local = match chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        Ok(dt) => dt,
        Err(_) => {
            let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| format!("`{field}` must be an ISO 8601 date or date-time, got '{s}'"))?;
            let date = if end { date + Duration::days(1) } else { date };
            date.and_hms_opt(0, 0, 0).unwrap()
        }
    };
    Local
        .from_local_datetime(&local)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .ok_or_else(|| format!("`{field}` is not a valid local time"))
}

// An argument of the wrong type is an error the agent can read and correct: ignoring it gave a
// plausible answer to a different question (`limit: "10"` returned the default page).
fn arg_str<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match &args[field] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        other => Err(format!("`{field}` must be a string, got {other}")),
    }
}

fn arg_int(args: &Value, field: &str) -> Result<Option<usize>, String> {
    match &args[field] {
        Value::Null => Ok(None),
        v => v.as_u64().map(|n| Some(n as usize)).ok_or_else(|| format!("`{field}` must be a whole number, zero or more, got {v}")),
    }
}

fn arg_bool(args: &Value, field: &str, default: bool) -> Result<bool, String> {
    match &args[field] {
        Value::Null => Ok(default),
        v => v.as_bool().ok_or_else(|| format!("`{field}` must be true or false, got {v}")),
    }
}

fn arg_bound(args: &Value, field: &str, end: bool) -> Result<Option<DateTime<Utc>>, String> {
    arg_str(args, field)?.map(|s| parse_bound(field, s, end)).transpose()
}

fn arg_count(args: &Value, field: &str, default: usize, max: usize) -> Result<usize, String> {
    Ok(arg_int(args, field)?.map_or(default, |n| n.clamp(1, max)))
}

fn brief_json(b: &Brief) -> Value {
    json!({
        "id": b.id,
        "title": b.title,
        "created_at": b.created_at.to_rfc3339(),
        "updated_at": b.updated_at.to_rfc3339(),
        "duration_seconds": b.duration_secs.round() as i64,
        "participants": b.participants,
        "notes_count": b.notes_count,
        "has_summary": b.has_summary,
        "meeting_type": b.meeting_type,
    })
}

async fn list_meetings(pool: &SqlitePool, args: &Value) -> Result<String, String> {
    let (from, to, since) = (arg_bound(args, "from", false)?, arg_bound(args, "to", true)?, arg_bound(args, "updated_since", false)?);
    if let (Some(f), Some(t)) = (from, to) {
        if f >= t {
            return Err("`from` must be before `to`".to_string());
        }
    }
    let (limit, offset) = (arg_count(args, "limit", DEFAULT_LIST, MAX_LIST)?, arg_int(args, "offset")?.unwrap_or(0));
    let all: Vec<Brief> = library::briefs(pool)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter(|b| from.is_none_or(|f| b.created_at >= f) && to.is_none_or(|t| b.created_at < t) && since.is_none_or(|s| b.updated_at > s))
        .collect();
    let page: Vec<Value> = all.iter().skip(offset).take(limit).map(brief_json).collect();
    let next = (offset + page.len() < all.len()).then_some(offset + page.len());
    Ok(json!({"total": all.len(), "offset": offset, "next_offset": next, "meetings": page}).to_string())
}

/// "mm:ss", or "h:mm:ss" past the hour.
pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60) } else { format!("{:02}:{:02}", s / 60, s % 60) }
}

async fn get_meeting(pool: &SqlitePool, args: &Value) -> Result<String, String> {
    let id = arg_str(args, "id")?.filter(|s| !s.is_empty()).ok_or("`id` is required")?;
    let include_notes = arg_bool(args, "include_notes", true)?;
    let (include_transcript, offset, limit) = (arg_bool(args, "include_transcript", true)?, arg_int(args, "transcript_offset")?.unwrap_or(0), arg_int(args, "transcript_limit")?);
    let markdown = match arg_str(args, "format")?.unwrap_or("json") {
        "json" => false,
        "markdown" => true,
        other => return Err(format!("`format` must be json or markdown, got '{other}'")),
    };
    let m = library::load(pool, id).await.map_err(db_err)?.ok_or_else(|| format!("No meeting with id '{id}'"))?;
    let page = include_transcript.then(|| Page::new(&m.lines, offset, limit.map(|n| n.max(1))));
    Ok(if markdown { meeting_markdown(&m, include_notes, crate::i18n::it(), page.as_ref()) } else { meeting_json(&m, include_notes, page.as_ref()).to_string() })
}

/// The part of the transcript a reply carries (lines `from..to` of `total`), and the time window
/// whose notes go with it: a note belongs to the page of the first line at or after its instant.
struct Page {
    from: usize,
    to: usize,
    total: usize,
    t_lo: f64,
    t_hi: f64,
}

impl Page {
    fn new(lines: &[library::Line], offset: usize, limit: Option<usize>) -> Page {
        let total = lines.len();
        let from = offset.min(total);
        let to = match limit {
            Some(n) => (from + n).min(total),
            None => {
                let (mut chars, mut to) = (0, from);
                // The whole line as the reply carries it: on short lines the times and the
                // speaker weigh more than the text, and pages came out at twice the budget.
                while to < total && (to == from || chars + line_json(&lines[to]).to_string().len() <= TRANSCRIPT_CHARS) {
                    chars += line_json(&lines[to]).to_string().len() + 1;
                    to += 1;
                }
                to
            }
        };
        Page {
            from,
            to,
            total,
            t_lo: if from == 0 { f64::NEG_INFINITY } else { lines.get(from).map_or(f64::INFINITY, |l| l.start) }, // past the end: no notes either
            t_hi: if to == total { f64::INFINITY } else { lines[to].start },
        }
    }

    fn next(&self) -> Option<usize> {
        (self.to < self.total).then_some(self.to)
    }

    fn holds(&self, n: &Note) -> bool {
        let at = n.offset_ms as f64 / 1000.0;
        self.t_lo <= at && at < self.t_hi
    }
}

fn line_json(l: &library::Line) -> Value {
    json!({"start": (l.start * 100.0).round() / 100.0, "end": (l.end * 100.0).round() / 100.0, "at": clock(l.start), "speaker": l.speaker, "text": l.text})
}

fn note_json(n: &Note) -> Value {
    json!({"id": n.id, "at": clock(n.offset_ms as f64 / 1000.0), "offset_ms": n.offset_ms, "text": n.text, "created_at": n.created_at})
}

fn meeting_json(m: &Meeting, include_notes: bool, page: Option<&Page>) -> Value {
    let mut v = brief_json(&m.brief);
    // As in markdown, a later page of the transcript does not repeat the summary.
    if page.is_none_or(|p| p.from == 0) {
        v["summary"] = json!(m.summary);
    }
    if let Some(p) = page {
        v["transcript"] = m.lines[p.from..p.to].iter().map(line_json).collect();
        v["transcript_offset"] = json!(p.from);
        v["transcript_total"] = json!(p.total);
        v["next_transcript_offset"] = json!(p.next());
    }
    if include_notes {
        v["notes"] = m.notes.iter().filter(|n| page.is_none_or(|p| p.holds(n))).map(note_json).collect();
    }
    v
}

/// Wiki-ready markdown: header, summary, then the transcript by turn with the notes in between.
fn meeting_markdown(m: &Meeting, include_notes: bool, it: bool, page: Option<&Page>) -> String {
    let tr = |a: &'static str, b: &'static str| if it { a } else { b };
    let b = &m.brief;
    // A later page of the transcript is only its lines: pages joined one after the other make
    // one document, with the header and the summary once.
    let first_page = page.is_none_or(|p| p.from == 0);
    if !first_page {
        return transcript_markdown(m, include_notes, it, page.expect("a later page has a page"), String::new());
    }
    let mut md = format!("# {}\n\n", b.title.trim());
    md.push_str(&format!("- **{}:** {}\n", tr("Data", "Date"), b.created_at.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
    if b.duration_secs >= 1.0 {
        md.push_str(&format!("- **{}:** {}\n", tr("Durata", "Duration"), clock(b.duration_secs)));
    }
    if !b.participants.is_empty() {
        md.push_str(&format!("- **{}:** {}\n", tr("Partecipanti", "Participants"), b.participants.join(", ")));
    }
    if let Some(t) = &b.meeting_type {
        md.push_str(&format!("- **{}:** {}\n", tr("Tipo", "Type"), t));
    }
    md.push_str(&format!("- **ID:** {}\n", b.id));
    if let Some(summary) = &m.summary {
        md.push_str(&format!("\n## {}\n\n{}\n", tr("Riassunto", "Summary"), summary.trim()));
    }
    let Some(page) = page else {
        // No transcript asked for: the notes still make a section of their own.
        if include_notes && !m.notes.is_empty() {
            md.push_str(&format!("\n## {}\n\n", tr("Note", "Notes")));
            for n in &m.notes {
                md.push_str(&format!("- [{}] {}\n", clock(n.offset_ms as f64 / 1000.0), n.text.split_whitespace().collect::<Vec<_>>().join(" ")));
            }
        }
        return md;
    };
    md.push_str(&format!("\n## {}\n", tr("Trascrizione", "Transcript")));
    transcript_markdown(m, include_notes, it, page, md)
}

/// Appends the turns of the page, with the notes at their instant, to `md`.
fn transcript_markdown(m: &Meeting, include_notes: bool, it: bool, page: &Page, mut md: String) -> String {
    let tr = |a: &'static str, b: &'static str| if it { a } else { b };
    let notes: Vec<&Note> = if include_notes { m.notes.iter().filter(|n| page.holds(n)).collect() } else { vec![] };
    let mut notes = notes.into_iter().peekable();
    let write_notes_before = |md: &mut String, notes: &mut std::iter::Peekable<std::vec::IntoIter<&Note>>, at: f64| {
        while let Some(n) = notes.next_if(|n| n.offset_ms as f64 / 1000.0 <= at) {
            md.push_str(&format!("\n> {} [{}] {}\n", tr("Nota", "Note"), clock(n.offset_ms as f64 / 1000.0), n.text.split_whitespace().collect::<Vec<_>>().join(" ")));
        }
    };
    let mut turn: Option<(f64, Option<&str>, String)> = None; // (start, speaker, text)
    let mut last_end = f64::MIN;
    let flush = |md: &mut String, turn: &mut Option<(f64, Option<&str>, String)>| {
        if let Some((start, speaker, text)) = turn.take() {
            match speaker {
                Some(s) => md.push_str(&format!("\n[{}] **{}:** {}\n", clock(start), s, text)),
                None => md.push_str(&format!("\n[{}] {}\n", clock(start), text)),
            }
        }
    };
    for l in m.lines[page.from..page.to].iter().filter(|l| !l.text.trim().is_empty()) {
        let text = l.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let breaks = l.start - last_end > TURN_GAP_SECS || notes.peek().is_some_and(|n| n.offset_ms as f64 / 1000.0 <= l.start);
        last_end = l.end;
        match &mut turn {
            Some((_, speaker, t)) if *speaker == l.speaker.as_deref() && !breaks => {
                t.push(' ');
                t.push_str(&text);
            }
            _ => {
                flush(&mut md, &mut turn);
                write_notes_before(&mut md, &mut notes, l.start);
                turn = Some((l.start, l.speaker.as_deref(), text));
            }
        }
    }
    flush(&mut md, &mut turn);
    write_notes_before(&mut md, &mut notes, f64::MAX);
    if let Some(next) = page.next() {
        md.push_str(&format!(
            "\n---\n{} {}–{} {} {}. next_transcript_offset: {next}\n",
            tr("Trascrizione parziale: righe", "Partial transcript: lines"),
            page.from + 1,
            page.to,
            tr("di", "of"),
            page.total
        ));
    }
    md
}

/// The index of the transcript line a hit starts at, as `get_meeting` counts them (None for a
/// summary). A note sits between two lines and a page holds the notes from its first line on: for
/// a note it is the line before.
pub(crate) async fn transcript_offset(pool: &SqlitePool, h: &Hit) -> Result<Option<i64>, sqlx::Error> {
    let Some(ms) = h.start_ms else { return Ok(None) };
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcripts WHERE meeting_id = ? AND ROUND(COALESCE(audio_start_time, 0) * 1000) < ?")
        .bind(&h.meeting_id)
        .bind(ms)
        .fetch_one(pool)
        .await?;
    Ok(Some((before - i64::from(h.kind == "note")).max(0)))
}

/// `line` is the index of the transcript line the hit starts at (None for a summary).
fn hit_json(h: &Hit, meetings: &[Brief], line: Option<i64>) -> Value {
    let b = meetings.iter().find(|b| b.id == h.meeting_id);
    json!({
        "transcript_offset": line,
        "meeting_id": h.meeting_id,
        "meeting_title": b.map(|b| b.title.as_str()),
        "meeting_date": b.map(|b| b.created_at.to_rfc3339()),
        "kind": h.kind,
        "at": h.start_ms.map(|ms| clock(ms as f64 / 1000.0)),
        "start_ms": h.start_ms,
        "excerpt": h.excerpt,
        "score": (h.score * 1e4).round() / 1e4,
        "matched_by": h.matched_by,
    })
}

async fn embed_query(q: &str) -> Result<Vec<f32>, String> {
    let dir = search::model_dir().ok_or("the embedding model is not installed")?;
    let q = q.to_string();
    tokio::task::spawn_blocking(move || crate::embedding::with_embedder(&dir, |e| e.embed_query(&q)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

async fn search_transcripts(pool: &SqlitePool, args: &Value) -> Result<String, String> {
    let q = arg_str(args, "query")?.map(str::trim).filter(|s| !s.is_empty()).ok_or("`query` is required")?;
    let mode = arg_str(args, "mode")?.unwrap_or("hybrid");
    if !["classic", "smart", "hybrid"].contains(&mode) {
        return Err(format!("`mode` must be classic, smart or hybrid, got '{mode}'"));
    }
    let limit = arg_count(args, "limit", DEFAULT_HITS, MAX_HITS)?;
    let meeting = arg_str(args, "meeting_id")?.filter(|s| !s.is_empty());
    if let Some(id) = meeting {
        // Without this an id that does not exist read as "nothing was said about it".
        let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM meetings WHERE id = ?").bind(id).fetch_optional(pool).await.map_err(db_err)?;
        known.ok_or_else(|| format!("No meeting with id '{id}'"))?;
    }
    let query_vec = if mode == "classic" { Err(String::new()) } else { embed_query(q).await };
    run_search(pool, q, mode, limit, meeting, query_vec).await
}

/// The search itself, behind the MCP tool and the app's sidebar: the hits, best first, and a
/// warning when hybrid had to do without the semantic half.
/// `query_vec` is the embedding of the query, or why there is none (not needed in classic mode).
async fn find_hits(pool: &SqlitePool, q: &str, mode: &str, limit: usize, meeting: Option<&str>, query_vec: Result<Vec<f32>, String>) -> Result<(Vec<Hit>, Option<String>), String> {
    let mut warning = None;
    let wide = (limit * 3).max(30) as i64; // each list is longer than the final one, so the fusion has material
    let classic = if mode == "smart" { vec![] } else { search::search_classic(pool, q, wide, meeting, true).await.map_err(db_err)? };
    let smart = match (mode, query_vec) {
        ("classic", _) => vec![],
        (_, Ok(v)) => search::search_smart(pool, &v, wide as usize, meeting).await.map_err(db_err)?,
        ("smart", Err(e)) => return Err(format!("Semantic search unavailable: {e}")),
        (_, Err(e)) => {
            warning = Some(format!("Semantic search unavailable ({e}); showing exact matches only"));
            vec![]
        }
    };
    let hits = match mode {
        "classic" => classic.into_iter().take(limit).collect(),
        "smart" => smart.into_iter().take(limit).collect(),
        _ => search::fuse(vec![classic, smart], limit),
    };
    Ok((hits, warning))
}

/// No cap on the chunks read for the sidebar: a meeting left out would vanish from the list
/// without a sign («test» is in 2349 chunks of 266 meetings; reading them all takes 16 ms).
const SIDEBAR_HITS: i64 = 100_000;
/// With fewer meetings than this the sidebar adds the ones that say it in other words…
const SIDEBAR_FEW: usize = 5;
/// …at most this many.
const SIDEBAR_BY_MEANING: usize = 8;

/// The sidebar's search, on the same path as the `search_transcripts` tool: one hit per meeting,
/// the best one. It finds words in any order, in notes and summaries too; all the words must be
/// there (the tool falls back on any of them, the sidebar on the meaning or on nothing).
/// The sidebar shows the meetings by date, not by score, and searches at every keystroke, so:
/// - the meetings that hold the words all come back, and the ones found by meaning only fill in
///   when the words found few (mixed in by date, dozens of loosely related meetings hide the rest);
/// - it never waits for the embedding model: until it is in memory the answer is the words only,
///   and the model loads on the side for the next keystrokes.
/// ponytail: the meaning half reads every vector (about 0.1 s on 19k chunks, release build
/// estimate); sqlite-vec when it gets slow to type.
pub async fn sidebar_search(pool: &SqlitePool, q: &str) -> Result<Vec<Hit>, String> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(vec![]);
    }
    let by_words = sidebar_hits(pool, q, None).await?;
    if by_words.len() >= SIDEBAR_FEW {
        return Ok(by_words);
    }
    if !crate::embedding::is_loaded() {
        if let Some(dir) = search::model_dir() {
            tokio::task::spawn_blocking(move || crate::embedding::with_embedder(&dir, |_| Ok(())));
        }
        return Ok(by_words);
    }
    match embed_query(q).await {
        Ok(v) => sidebar_hits(pool, q, Some(v)).await,
        Err(_) => Ok(by_words),
    }
}

async fn sidebar_hits(pool: &SqlitePool, q: &str, query_vec: Option<Vec<f32>>) -> Result<Vec<Hit>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut hits = search::search_classic(pool, q, SIDEBAR_HITS, None, false).await.map_err(db_err)?;
    hits.retain(|h| seen.insert(h.meeting_id.clone()));
    if let Some(v) = query_vec.filter(|_| hits.len() < SIDEBAR_FEW) {
        let (by_meaning, _) = find_hits(pool, q, "smart", SIDEBAR_BY_MEANING * 3, None, Ok(v)).await?;
        hits.extend(by_meaning.into_iter().filter(|h| seen.insert(h.meeting_id.clone())).take(SIDEBAR_BY_MEANING));
    }
    Ok(hits)
}

async fn run_search(pool: &SqlitePool, q: &str, mode: &str, limit: usize, meeting: Option<&str>, query_vec: Result<Vec<f32>, String>) -> Result<String, String> {
    let (hits, warning) = find_hits(pool, q, mode, limit, meeting, query_vec).await?;
    let meetings = library::briefs(pool).await.map_err(db_err)?;
    let mut results = Vec::with_capacity(hits.len());
    for h in &hits {
        let line = transcript_offset(pool, h).await.map_err(db_err)?;
        results.push(hit_json(h, &meetings, line));
    }
    Ok(json!({"mode": mode, "warning": warning, "results": results}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::fixtures::*;
    use crate::embedding;

    #[test]
    fn bounds_accept_offsetless_date_times_as_local() {
        let naive = parse_bound("from", "2026-10-23T09:30:00", false).unwrap();
        let day = parse_bound("from", "2026-10-23", false).unwrap();
        assert_eq!(naive - day, Duration::minutes(570));
        assert!(parse_bound("from", "ieri", false).is_err());
    }

    #[tokio::test]
    async fn wrong_arguments_are_errors_not_silently_ignored() {
        let p = fixture().await;
        let err = |name: &'static str, args: Value| {
            let p = p.clone();
            async move { call(&p, name, &args).await.unwrap().unwrap_err() }
        };
        assert!(err("list_meetings", json!({"limit": "10"})).await.contains("`limit` must be a whole number"));
        assert!(err("list_meetings", json!({"offset": -1})).await.contains("`offset`"));
        assert!(err("list_meetings", json!({"from": 20261023})).await.contains("`from` must be a string"));
        assert!(err("list_meetings", json!({"from": "2026-10-25", "to": "2026-10-23"})).await.contains("`from` must be before `to`"));
        assert!(err("get_meeting", json!({"id": "m1", "include_transcript": "no"})).await.contains("`include_transcript` must be true or false"));
        assert!(err("get_meeting", json!({"id": "m1", "transcript_limit": 1.5})).await.contains("`transcript_limit`"));
        assert!(err("search_transcripts", json!({"query": "lento", "mode": "classic", "meeting_id": "nope"})).await.contains("No meeting with id 'nope'"));
        assert!(err("search_transcripts", json!({"query": "lento", "mode": "classic", "limit": "3"})).await.contains("`limit`"));
        // the same day as `from` and `to` is that whole day
        assert!(call(&p, "list_meetings", &json!({"from": "2026-10-23", "to": "2026-10-23"})).await.unwrap().is_ok());
    }

    async fn fixture() -> SqlitePool {
        let p = pool().await;
        meeting(&p, "m1", "Sprint review", "2026-10-23T10:00:00+00:00", &[
            (1.0, "Rossi", "Buongiorno a tutti."),
            (4.0, "Rossi", "Partiamo dal rilascio."),
            (9.0, "Bianchi", "Il sistema è lento"),
            (3700.0, "Bianchi", "Chiudiamo qui"),
        ]).await;
        meeting(&p, "m2", "Daily", "2026-10-25T10:00:00+00:00", &[(2.0, "", "Pranzo insieme")]).await;
        sqlx::query("INSERT INTO meeting_note_entries VALUES ('n1', 'm1', 'chiedere   il budget', 6000, 'a', '2026-10-26T08:00:00+00:00')").execute(&p).await.unwrap();
        sqlx::query("INSERT INTO summary_processes VALUES ('m1', 'completed', '2026-10-24T08:00:00+00:00', ?)")
            .bind(r##"{"markdown": "**Decisioni**\n\nSi rilascia a luglio."}"##).execute(&p).await.unwrap();
        search::sync_text(&p).await.unwrap();
        p
    }

    fn parse(r: Option<Result<String, String>>) -> Value {
        serde_json::from_str(&r.unwrap().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn list_filters_by_period_and_updated_since_and_paginates() {
        let p = fixture().await;
        let all = parse(call(&p, "list_meetings", &json!({})).await);
        assert_eq!(all["total"], 2);
        assert_eq!(all["meetings"][0]["id"], "m2"); // newest first
        let m1 = &all["meetings"][1];
        assert_eq!((m1["participants"].clone(), m1["notes_count"].clone(), m1["has_summary"].clone()), (json!(["Bianchi", "Rossi"]), json!(1), json!(true)));
        assert_eq!(m1["updated_at"], "2026-10-26T08:00:00+00:00"); // the note is the latest change

        let ids = |v: &Value| v["meetings"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&parse(call(&p, "list_meetings", &json!({"from": "2026-10-24T00:00:00Z"})).await)), ["m2"]);
        assert_eq!(ids(&parse(call(&p, "list_meetings", &json!({"to": "2026-10-23T12:00:00Z"})).await)), ["m1"]);
        // a date-only `to` includes that whole (local) day
        assert_eq!(ids(&parse(call(&p, "list_meetings", &json!({"from": "2026-10-23", "to": "2026-10-25"})).await)).len(), 2);
        // ingest: only what changed after the last seen update
        assert_eq!(ids(&parse(call(&p, "list_meetings", &json!({"updated_since": "2026-10-26T08:00:00Z"})).await)), Vec::<String>::new());
        assert_eq!(ids(&parse(call(&p, "list_meetings", &json!({"updated_since": "2026-10-25T12:00:00Z"})).await)), ["m1", ]);
        let page = parse(call(&p, "list_meetings", &json!({"limit": 1})).await);
        assert_eq!((page["meetings"].as_array().unwrap().len(), page["next_offset"].clone()), (1, json!(1)));
        let last = parse(call(&p, "list_meetings", &json!({"limit": 1, "offset": 1})).await);
        assert_eq!((last["meetings"][0]["id"].clone(), last["next_offset"].clone()), (json!("m1"), Value::Null));
        assert!(call(&p, "list_meetings", &json!({"from": "ieri"})).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn get_meeting_json_and_notes_switch() {
        let p = fixture().await;
        let m = parse(call(&p, "get_meeting", &json!({"id": "m1"})).await);
        assert_eq!(m["title"], "Sprint review");
        assert_eq!(m["transcript"][2], json!({"start": 9.0, "end": 12.0, "at": "00:09", "speaker": "Bianchi", "text": "Il sistema è lento"}));
        assert_eq!(m["summary"], "**Decisioni**\n\nSi rilascia a luglio.");
        assert_eq!((m["notes"][0]["at"].clone(), m["notes"][0]["text"].clone()), (json!("00:06"), json!("chiedere   il budget")));
        let m = parse(call(&p, "get_meeting", &json!({"id": "m1", "include_notes": false})).await);
        assert!(m.get("notes").is_none());
        assert!(call(&p, "get_meeting", &json!({"id": "nope"})).await.unwrap().is_err());
        assert!(call(&p, "get_meeting", &json!({})).await.unwrap().is_err());
        assert!(call(&p, "get_meeting", &json!({"id": "m1", "format": "xml"})).await.unwrap().is_err());
        assert!(call(&p, "non_existent", &json!({})).await.is_none());
    }

    #[tokio::test]
    async fn get_meeting_markdown_is_wiki_ready() {
        let p = fixture().await;
        let md = call(&p, "get_meeting", &json!({"id": "m1", "format": "markdown"})).await.unwrap().unwrap();
        let body = md.split("## Trascrizione\n").nth(1).unwrap();
        // consecutive lines of a speaker are one turn; the note (6 s) splits Rossi's turn at 4 s? no: it falls between 4 s and 9 s
        assert_eq!(
            body,
            "\n[00:01] **Rossi:** Buongiorno a tutti. Partiamo dal rilascio.\n\
             \n> Nota [00:06] chiedere il budget\n\
             \n[00:09] **Bianchi:** Il sistema è lento\n\
             \n[1:01:40] **Bianchi:** Chiudiamo qui\n"
        );
        assert!(md.starts_with("# Sprint review\n\n- **Data:** 2026-10-23 "), "{md}");
        assert!(md.contains("- **Partecipanti:** Bianchi, Rossi\n- **ID:** m1\n\n## Riassunto\n\n**Decisioni**\n\nSi rilascia a luglio.\n"));
        let without = call(&p, "get_meeting", &json!({"id": "m1", "format": "markdown", "include_notes": false})).await.unwrap().unwrap();
        assert!(!without.contains("Nota"));
        // the English labels
        assert!(meeting_markdown(&library::load(&p, "m1").await.unwrap().unwrap(), true, false, Some(&Page::new(&library::load(&p, "m1").await.unwrap().unwrap().lines, 0, None))).contains("## Transcript\n"));
    }

    /// Short lines: the times and the speaker of each one count towards the page, and in
    /// markdown the header and the summary come once.
    #[tokio::test]
    async fn pages_stay_within_the_budget_and_markdown_pages_join_into_one_document() {
        let p = pool().await;
        let lines: Vec<(f64, &str, &str)> = (0..900).map(|i| (i as f64 * 2.0, if i % 2 == 0 { "Rossi" } else { "Bianchi" }, "sì")).collect();
        meeting(&p, "m1", "Lunga", "2026-10-23T10:00:00+00:00", &lines).await;
        sqlx::query("INSERT INTO summary_processes (meeting_id, status, result) VALUES ('m1', 'completed', ?)")
            .bind(json!({"markdown": "**Decisioni**\n\nSi rilascia."}).to_string())
            .execute(&p)
            .await
            .unwrap();
        let (mut offset, mut pages, mut document) = (0, 0, String::new());
        loop {
            let args = json!({"id": "m1", "transcript_offset": offset});
            let reply = call(&p, "get_meeting", &args).await.unwrap().unwrap();
            let m: Value = serde_json::from_str(&reply).unwrap();
            assert!(m["transcript"].to_string().len() <= TRANSCRIPT_CHARS, "page of {} characters", m["transcript"].to_string().len());
            let mut args = args;
            args["format"] = json!("markdown");
            let md = call(&p, "get_meeting", &args).await.unwrap().unwrap();
            assert_eq!(md.starts_with("# Lunga"), offset == 0);
            document.push_str(&md);
            pages += 1;
            match m["next_transcript_offset"].as_u64() {
                Some(n) => offset = n,
                None => break,
            }
        }
        assert!(pages > 2, "{pages} pages");
        assert_eq!((document.matches("# Lunga").count(), document.matches("Si rilascia.").count(), document.matches("## Trascrizione").count()), (1, 1, 1));
        assert_eq!(document.matches("sì").count(), 900);
    }

    #[test]
    fn markdown_puts_a_note_inside_a_turn_when_its_instant_falls_between_lines() {
        let line = |start: f64, text: &str| library::Line { start, end: start + 1.0, speaker: Some("Rossi".into()), text: text.into() };
        let mut m = Meeting {
            brief: Brief { id: "m".into(), title: "T".into(), created_at: Default::default(), updated_at: Default::default(), duration_secs: 0.0, participants: vec![], line_count: 2, notes_count: 1, has_summary: false, meeting_type: None },
            lines: vec![line(1.0, "uno"), line(10.0, "due")],
            notes: vec![Note::new("in mezzo", 5_000)],
            summary: None,
        };
        let md = meeting_markdown(&m, true, true, Some(&Page::new(&m.lines, 0, None)));
        assert!(md.ends_with("\n[00:01] **Rossi:** uno\n\n> Nota [00:05] in mezzo\n\n[00:10] **Rossi:** due\n"), "{md}");
        m.notes[0].offset_ms = 99_000; // after everything: goes last
        assert!(meeting_markdown(&m, true, true, Some(&Page::new(&m.lines, 0, None))).ends_with("due\n\n> Nota [01:39] in mezzo\n"));
    }

    /// The sidebar used to look for the whole phrase in one transcript line (`LIKE '%…%'`).
    #[tokio::test]
    async fn the_sidebar_finds_words_apart_and_in_notes_one_hit_per_meeting() {
        let p = pool().await;
        meeting(&p, "a", "SAL portale", "2026-10-20T09:00:00Z", &[(1.0, "Rossi", "Siamo in ritardo per le credenziali di produzione"), (5.0, "Rossi", "Le credenziali arrivano lunedì")]).await;
        meeting(&p, "b", "Analisi", "2026-10-21T09:00:00Z", &[(1.0, "Bianchi", "Parliamo del tracciato")]).await;
        sqlx::query("INSERT INTO meeting_note_entries (id, meeting_id, text, offset_ms, created_at, updated_at) VALUES ('n1', 'b', 'chiedere le credenziali del collaudo', 2000, '2026-10-21T09:00:02Z', '2026-10-21T09:00:02Z')").execute(&p).await.unwrap();
        search::sync_text(&p).await.unwrap();
        let hits = sidebar_hits(&p, "credenziali produzione", None).await.unwrap();
        assert_eq!(hits.iter().map(|h| h.meeting_id.as_str()).collect::<Vec<_>>(), ["a"]);
        let hits = sidebar_hits(&p, "collaudo", None).await.unwrap();
        assert_eq!(hits.iter().map(|h| (h.meeting_id.as_str(), h.kind.as_str())).collect::<Vec<_>>(), [("b", "note")]);
        // two lines of "a" and the note of "b" hold the word: one hit each
        let mut ids: Vec<String> = sidebar_hits(&p, "credenziali", None).await.unwrap().into_iter().map(|h| h.meeting_id).collect();
        ids.sort();
        assert_eq!(ids, ["a", "b"]);
        // few meetings by the words: the ones found by meaning fill in, without repeating a meeting
        sqlx::query("UPDATE search_chunks SET embedding = ? WHERE meeting_id = 'b' AND kind = 'transcript'").bind(embedding::to_blob(&[1.0, 0.0])).execute(&p).await.unwrap();
        let hits = sidebar_hits(&p, "produzione", Some(vec![1.0, 0.0])).await.unwrap();
        assert_eq!(hits.iter().map(|h| h.meeting_id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(sidebar_search(&p, "  ").await.unwrap().is_empty());
        // no meeting holds all the words: nothing (the MCP tool answers with any of them)
        assert!(sidebar_hits(&p, "credenziali xyzzy", None).await.unwrap().is_empty());
        assert_eq!(find_hits(&p, "credenziali xyzzy", "classic", 10, None, Err(String::new())).await.unwrap().0.len(), 2);
        // what the command gives the sidebar: the title, the excerpt as plain text
        let results = crate::api::search_results(&p, "credenziali produzione").await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!((results[0].id.as_str(), results[0].title.as_str()), ("a", "SAL portale"));
        assert!(results[0].match_context.contains("credenziali di produzione") && !results[0].match_context.contains("**"), "{}", results[0].match_context);
        // where to open the meeting: the line the excerpt starts at; a summary has none
        assert_eq!(results[0].transcript_offset, Some(0));
        assert_eq!(serde_json::to_value(&results[0]).unwrap()["transcriptOffset"], 0);
        sqlx::query("INSERT INTO summary_processes (meeting_id, status, updated_at, result) VALUES ('b', 'completed', '2026-10-22T08:00:00+00:00', ?)")
            .bind(json!({"markdown": "**Decisioni**\n\nSi passa al tracciato xml."}).to_string()).execute(&p).await.unwrap();
        search::sync_text(&p).await.unwrap();
        let results = crate::api::search_results(&p, "xml").await.unwrap();
        assert_eq!(results[0].transcript_offset, None);
        assert!(serde_json::to_value(&results[0]).unwrap().get("transcriptOffset").is_none());
    }

    #[tokio::test]
    async fn json_pages_after_the_first_do_not_repeat_the_summary() {
        let p = fixture().await;
        let first = parse(call(&p, "get_meeting", &json!({"id": "m1", "transcript_limit": 1})).await);
        assert!(first["summary"].as_str().is_some_and(|s| !s.is_empty()), "{first}");
        let later = parse(call(&p, "get_meeting", &json!({"id": "m1", "transcript_offset": 1})).await);
        assert!(later.get("summary").is_none() && later["transcript"].as_array().is_some_and(|t| !t.is_empty()), "{later}");
        let no_transcript = parse(call(&p, "get_meeting", &json!({"id": "m1", "include_transcript": false})).await);
        assert!(no_transcript["summary"].as_str().is_some());
    }

    #[tokio::test]
    async fn search_modes_and_degradation_without_a_model() {
        let p = fixture().await;
        let none = || Err::<Vec<f32>, String>("the embedding model is not installed".into());
        // classic: finds the transcript line, the note and the summary
        let r: Value = serde_json::from_str(&run_search(&p, "budget", "classic", 10, None, none()).await.unwrap()).unwrap();
        assert_eq!(r["results"][0]["kind"], "note");
        assert_eq!((r["results"][0]["meeting_title"].clone(), r["results"][0]["at"].clone()), (json!("Sprint review"), json!("00:06")));
        let r: Value = serde_json::from_str(&run_search(&p, "luglio", "classic", 10, None, none()).await.unwrap()).unwrap();
        assert_eq!((r["results"][0]["kind"].clone(), r["results"][0]["at"].clone()), (json!("summary"), Value::Null));
        assert_eq!(r["results"][0]["transcript_offset"], Value::Null);
        // a hit says where to open the transcript: the note (6 s) is in the page that starts at the line before it
        let r: Value = serde_json::from_str(&run_search(&p, "budget", "classic", 10, None, none()).await.unwrap()).unwrap();
        assert_eq!(r["results"][0]["transcript_offset"], 1);
        let m = parse(call(&p, "get_meeting", &json!({"id": "m1", "transcript_offset": 1})).await);
        assert!(m["notes"].as_array().unwrap().iter().any(|n| n["text"].as_str().unwrap().contains("budget")), "{m}");
        let r: Value = serde_json::from_str(&run_search(&p, "lento", "classic", 10, None, none()).await.unwrap()).unwrap();
        let at = r["results"][0]["transcript_offset"].as_u64().unwrap();
        let m = parse(call(&p, "get_meeting", &json!({"id": "m1", "transcript_offset": at})).await);
        assert!(m["transcript"].as_array().unwrap().iter().any(|l| l["text"] == "Il sistema è lento"));
        // hybrid degrades to classic with a warning; smart refuses
        let r: Value = serde_json::from_str(&run_search(&p, "sistema", "hybrid", 10, None, none()).await.unwrap()).unwrap();
        assert_eq!(r["results"].as_array().unwrap().len(), 1);
        assert!(r["warning"].as_str().unwrap().contains("not installed"));
        assert!(run_search(&p, "sistema", "smart", 10, None, none()).await.unwrap_err().contains("unavailable"));
        // smart with a vector: the stored one decides
        sqlx::query("UPDATE search_chunks SET embedding = ? WHERE text LIKE '%sistema%'").bind(embedding::to_blob(&[1.0, 0.0])).execute(&p).await.unwrap();
        let r: Value = serde_json::from_str(&run_search(&p, "problemi di performance", "smart", 10, None, Ok(vec![1.0, 0.0])).await.unwrap()).unwrap();
        assert_eq!(r["results"][0]["matched_by"], json!(["smart"]));
        assert!(r["results"][0]["excerpt"].as_str().unwrap().contains("sistema è lento"));
        assert!(call(&p, "search_transcripts", &json!({"query": "  "})).await.unwrap().is_err());
        assert!(call(&p, "search_transcripts", &json!({"query": "x", "mode": "fuzzy"})).await.unwrap().is_err());
    }

    /// A long meeting in pages: nothing lost, nothing repeated, notes follow their lines.
    #[tokio::test]
    async fn transcript_comes_in_pages_with_their_notes() {
        let p = pool().await;
        let lines: Vec<(f64, &str, &str)> = (0..10).map(|i| (i as f64 * 10.0, if i % 2 == 0 { "Rossi" } else { "Bianchi" }, "riga")).collect();
        meeting(&p, "m1", "Lunga", "2026-10-23T10:00:00+00:00", &lines).await;
        for (id, ms) in [("n1", 5_000), ("n2", 40_000), ("n3", 95_000)] {
            sqlx::query("INSERT INTO meeting_note_entries VALUES (?, 'm1', ?, ?, 'a', 'b')").bind(id).bind(format!("nota {id}")).bind(ms).execute(&p).await.unwrap();
        }
        let get = |args: Value| {
            let p = p.clone();
            async move { parse(call(&p, "get_meeting", &args).await) }
        };
        let (mut seen, mut notes, mut offset) = (0, vec![], 0);
        loop {
            let m = get(json!({"id": "m1", "transcript_offset": offset, "transcript_limit": 4})).await;
            assert_eq!((m["transcript_offset"].clone(), m["transcript_total"].clone()), (json!(offset), json!(10)));
            seen += m["transcript"].as_array().unwrap().len();
            notes.extend(m["notes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap().to_string()));
            match m["next_transcript_offset"].as_u64() {
                Some(n) => offset = n as usize,
                None => break,
            }
        }
        assert_eq!(seen, 10);
        assert_eq!(notes, ["n1", "n2", "n3"]); // each note on exactly one page, the last one after the last line

        // markdown: the footer names the next offset only while there is more
        let md = text_of(call(&p, "get_meeting", &json!({"id": "m1", "format": "markdown", "transcript_limit": 4})).await);
        assert!(md.contains("nota n1") && !md.contains("nota n2") && md.trim_end().ends_with("lines 1–4 of 10. next_transcript_offset: 4") || md.contains("righe 1–4 di 10. next_transcript_offset: 4"), "{md}");
        let last = text_of(call(&p, "get_meeting", &json!({"id": "m1", "format": "markdown", "transcript_offset": 8})).await);
        assert!(!last.contains("next_transcript_offset") && last.contains("nota n3"), "{last}");

        // default page fits the budget; an offset past the end is an empty last page
        let big: Vec<(f64, &str, &str)> = (0..400).map(|i| (i as f64, "Rossi", "una frase abbastanza lunga da occupare un po' di spazio nella trascrizione di prova")).collect();
        meeting(&p, "m2", "Enorme", "2026-10-24T10:00:00+00:00", &big).await;
        let md = text_of(call(&p, "get_meeting", &json!({"id": "m2", "format": "markdown"})).await);
        assert!(md.len() < 25_000 && md.contains("next_transcript_offset: "), "{}", md.len());
        let end = get(json!({"id": "m2", "transcript_offset": 9999})).await;
        assert_eq!((end["transcript"].as_array().unwrap().len(), end["next_transcript_offset"].clone()), (0, Value::Null));

        // metadata only: no transcript keys, every note, markdown without a transcript section
        let meta = get(json!({"id": "m1", "include_transcript": false})).await;
        assert!(meta.get("transcript").is_none() && meta.get("next_transcript_offset").is_none());
        assert_eq!(meta["notes"].as_array().unwrap().len(), 3);
        let md = text_of(call(&p, "get_meeting", &json!({"id": "m1", "format": "markdown", "include_transcript": false})).await);
        assert!(!md.contains("Trascrizione") && md.contains("## Note\n\n- [00:05] nota n1"), "{md}");
    }

    fn text_of(r: Option<Result<String, String>>) -> String {
        r.unwrap().unwrap()
    }
}

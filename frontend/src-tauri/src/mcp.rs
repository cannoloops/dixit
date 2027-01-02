//! Dixit MCP server: lets local agents (Claude, Codex, Antigravity, Cursor…) read the live transcript and
//! the saved meetings (list, full meeting, search), and transcribe an audio or video file into a new
//! meeting. Streamable HTTP on 127.0.0.1, JSON responses only (no SSE stream).
// ponytail: hand-rolled HTTP/JSON-RPC for six tools; switch to the `rmcp` crate if they multiply.

use crate::teams::captions::Turn;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Manager, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const ADDR: &str = "127.0.0.1:7337";

/// `DIXIT_MCP_ADDR` overrides the address (a second instance, tests with a real client).
fn addr() -> String {
    std::env::var("DIXIT_MCP_ADDR").unwrap_or_else(|_| ADDR.to_string())
}
/// Upper bound on what one request may send (headers + body).
const MAX_REQUEST: u64 = 1 << 20;

/// Where the tools get the database: it may not exist yet when the server starts (first launch).
pub type PoolSource = Arc<dyn Fn() -> Option<SqlitePool> + Send + Sync>;

static POOL_SOURCE: OnceLock<PoolSource> = OnceLock::new();

pub fn set_pool_source<R: Runtime>(app: AppHandle<R>) {
    let importer = app.clone();
    let _ = IMPORTER.set(Arc::new(move |path, title, language| {
        tauri::async_runtime::spawn(transcribe(importer.clone(), path, title, language));
    }));
    let _ = POOL_SOURCE.set(Arc::new(move || app.try_state::<crate::state::AppState>().map(|s| s.db_manager.pool().clone())));
}

/// Starts `transcribe_file` in the background: (absolute path, title, language).
type Importer = Arc<dyn Fn(String, String, Option<String>) + Send + Sync>;
static IMPORTER: OnceLock<Importer> = OnceLock::new();
/// The last `transcribe_file` job (none since Dixit started: None).
static JOB: Lazy<Mutex<Option<Value>>> = Lazy::new(|| Mutex::new(None));

static SERVER: Lazy<Mutex<Option<JoinHandle<()>>>> = Lazy::new(|| Mutex::new(None));
static BIND_ERROR: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

/// Starts or stops the server to match the setting (no-op when already in that state).
pub async fn apply(enabled: bool) {
    if !enabled {
        let handle = SERVER.lock().unwrap().take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await; // the listener is dropped (port freed) once this returns
            log::info!("MCP server stopped");
        }
        *BIND_ERROR.lock().unwrap() = None;
        return;
    }
    if SERVER.lock().unwrap().is_some() {
        return;
    }
    let addr = addr();
    match TcpListener::bind(&addr).await {
        Ok(listener) => {
            *BIND_ERROR.lock().unwrap() = None;
            let source = POOL_SOURCE.get().cloned().unwrap_or_else(|| Arc::new(|| None));
            *SERVER.lock().unwrap() = Some(tauri::async_runtime::spawn(serve(listener, source)));
            log::info!("MCP server listening on http://{addr}/mcp");
        }
        Err(e) => {
            log::warn!("MCP server not started on {addr}: {e}");
            *BIND_ERROR.lock().unwrap() = Some(format!("{addr}: {e}"));
        }
    }
}

/// Ok(listening) or the error that kept the server from starting.
#[tauri::command]
pub fn mcp_status() -> Result<bool, String> {
    if let Some(e) = BIND_ERROR.lock().unwrap().clone() {
        return Err(e);
    }
    Ok(SERVER.lock().unwrap().is_some())
}

async fn serve(listener: TcpListener, source: PoolSource) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let source = source.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = handle(stream, &source).await {
                        log::debug!("MCP connection error: {e}");
                    }
                });
            }
            Err(e) => log::warn!("MCP accept failed: {e}"),
        }
    }
}

/// How long a client may take to send its request (headers, then body). A connection that opens
/// and sends nothing would otherwise hold its task and socket for as long as Dixit runs.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 300 } else { 10_000 });

async fn in_time<T>(read: impl std::future::Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    tokio::time::timeout(READ_TIMEOUT, read).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// One request per connection (`Connection: close`).
async fn handle(stream: TcpStream, source: &PoolSource) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream).take(MAX_REQUEST);
    let (method, path, len, has_origin) = in_time(async {
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
        let (mut len, mut has_origin) = (0usize, false);
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "content-length" => len = value.trim().parse().unwrap_or(0),
                    "origin" => has_origin = true,
                    _ => {}
                }
            }
        }
        Ok((method, path, len, has_origin))
    })
    .await?;

    // Browsers always send Origin on these requests, local agents don't: refusing it keeps web
    // pages (DNS rebinding included) from reading the transcript.
    let (status, body) = if has_origin {
        ("403 Forbidden", String::new())
    } else if path.split('?').next() != Some("/mcp") {
        ("404 Not Found", String::new())
    } else if method != "POST" {
        ("405 Method Not Allowed", String::new())
    } else if len as u64 > MAX_REQUEST {
        ("413 Payload Too Large", String::new())
    } else {
        let mut body = vec![0; len];
        in_time(reader.read_exact(&mut body)).await?;
        match respond(&body, source).await {
            Some(reply) => ("200 OK", reply.to_string()),
            None => ("202 Accepted", String::new()),
        }
    };

    let mut stream = reader.into_inner().into_inner();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAllow: POST\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

/// JSON-RPC reply, or None for a notification (no id).
async fn respond(body: &[u8], source: &PoolSource) -> Option<Value> {
    let Ok(req) = serde_json::from_slice::<Value>(body) else {
        return Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}));
    };
    if req.is_array() {
        // Batches left the protocol in 2025-06-18; answered with nothing, the client waited for good.
        return Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Batch requests are not supported: send one request per POST"}}));
    }
    let id = req.get("id")?.clone();
    let result = match req["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "dixit", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => {
            let mut tools = vec![json!({
                "name": "live_transcript",
                "description": "What was said in the last N minutes of the call Dixit is recording right now, \
                    one line per turn: [mm:ss] Speaker: text (mm:ss from recording start). Speaker names are \
                    available live only on Teams calls with captions; on other calls (Google Meet included) lines have \
                    no speaker here, and the names arrive with the saved meeting (get_meeting). Fast live \
                    transcript: expect recognition errors.",
                "inputSchema": {"type": "object", "properties": {
                    "minutes": {"type": "number", "description": "How many minutes back (default 5)"}
                }},
                "annotations": {"readOnlyHint": true},
            }), json!({
                "name": "transcribe_file",
                "description": "Transcribes an audio or video file on this Mac (mp4, m4a, wav, mp3, mkv, webm, ...) into a new \
                    Dixit meeting, with the configured final model (Whisper large-v3), then writes its automatic summary. \
                    Runs in the background, one file at a time: follow it with transcription_status, then read the \
                    meeting with get_meeting. No speaker names: the file has no separate tracks per speaker.",
                "inputSchema": {"type": "object", "properties": {
                    "path": {"type": "string", "description": "Absolute path of the file (it is copied into the meeting folder, the original is left alone)"},
                    "title": {"type": "string", "description": "Meeting title (default: the file name)"},
                    "language": {"type": "string", "description": "Spoken language code, e.g. it, en (default: detected)"}
                }, "required": ["path"]},
                "annotations": {"readOnlyHint": false, "destructiveHint": false},
            }), json!({
                "name": "transcription_status",
                "description": "State of the last transcribe_file job: running (with stage and percentage), done (with \
                    meeting_id; the summary may still be on its way) or failed (with the error).",
                "inputSchema": {"type": "object", "properties": {}},
                "annotations": {"readOnlyHint": true},
            })];
            tools.extend(crate::mcp_tools::definitions());
            Ok(json!({ "tools": tools }))
        }
        "tools/call" if req["params"]["name"] == "live_transcript" => {
            let minutes = match &req["params"]["arguments"]["minutes"] {
                Value::Null => Ok(5.0),
                v => v.as_f64().ok_or_else(|| format!("`minutes` must be a number, got {v}")),
            };
            match minutes {
                Ok(minutes) => Ok(json!({"content": [{"type": "text", "text": live_transcript(minutes.clamp(0.5, 240.0)).await}]})),
                Err(text) => Ok(json!({"content": [{"type": "text", "text": text}], "isError": true})),
            }
        }
        "tools/call" if req["params"]["name"] == "transcribe_file" => Ok(match start_transcription(&req["params"]["arguments"]).await {
            Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
            Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
        }),
        "tools/call" if req["params"]["name"] == "transcription_status" => {
            Ok(json!({"content": [{"type": "text", "text": transcription_status()}]}))
        }
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let args = &req["params"]["arguments"];
            let outcome = match source() {
                Some(pool) => crate::mcp_tools::call(&pool, name, args).await,
                None if crate::mcp_tools::definitions().iter().any(|d| d["name"] == name) => {
                    Some(Err("Dixit's database is not ready yet; try again in a moment".to_string()))
                }
                None => None,
            };
            match outcome {
                // Tool failures are results with isError, so the agent can read and correct them.
                Some(Ok(text)) => Ok(json!({"content": [{"type": "text", "text": text}]})),
                Some(Err(text)) => Ok(json!({"content": [{"type": "text", "text": text}], "isError": true})),
                None => Err((-32602, "Unknown tool".to_string())),
            }
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

async fn live_transcript(minutes: f64) -> String {
    use crate::audio::recording_commands as rc;
    if !rc::is_recording().await {
        return "No call in progress: Dixit is not recording.".to_string();
    }
    // Turn times do not run during a pause, so "now" is the time recorded, not the time since the
    // start: after a 10-minute pause the last 5 minutes came out empty.
    let state = rc::get_recording_state().await;
    let now = state["active_duration"].as_f64().or_else(|| state["recording_duration"].as_f64()).unwrap_or(f64::MAX);
    let captions = crate::teams::live_captions();
    let segments: Vec<Turn> = rc::get_transcript_history()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| Turn { name: String::new(), text: s.text, start: s.audio_start_time, end: s.audio_end_time })
        .collect();
    if captions_are_live(&captions, &segments) {
        return render(&captions, now, minutes);
    }
    format!("(No speaker names during the call: they are live only on Teams calls with captions. The saved meeting has them when Dixit could tell the speakers.)\n{}", render(&segments, now, minutes))
}

async fn start_transcription(args: &Value) -> Result<String, String> {
    let path = args["path"].as_str().map(str::trim).filter(|p| !p.is_empty()).ok_or("`path` is required")?.to_string();
    if !std::path::Path::new(&path).is_absolute() {
        return Err(format!("`path` must be absolute, got '{path}'"));
    }
    let checked = path.clone();
    let info = tauri::async_runtime::spawn_blocking(move || crate::audio::import::validate_audio_file(std::path::Path::new(&checked)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let importer = IMPORTER.get().ok_or("Dixit is not ready yet; try again in a moment")?;
    let title = args["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&info.filename).to_string();
    let language = args["language"].as_str().map(str::trim).filter(|l| !l.is_empty()).map(String::from);
    {
        let mut job = JOB.lock().unwrap();
        if crate::audio::import::is_import_in_progress() || job.as_ref().is_some_and(|j| j["state"] == "running") {
            return Err("Another file is being transcribed: wait for it (transcription_status) and try again".to_string());
        }
        *job = Some(json!({"state": "running", "path": path, "title": title, "started_at": chrono::Utc::now().to_rfc3339()}));
    }
    importer(path, title.clone(), language);
    Ok(format!(
        "Started transcribing '{title}' ({:.0} minutes of audio). Follow it with transcription_status.",
        info.duration_seconds / 60.0
    ))
}

/// Imports the file as a new meeting, then the automatic summary as after a recording (no speaker
/// attribution: an imported file has one mixed track, not one per side of the call).
async fn transcribe<R: Runtime>(app: AppHandle<R>, path: String, title: String, language: Option<String>) {
    let started = chrono::Utc::now();
    let running = Running(&JOB);
    let finish = |fields: Value| {
        if let Some(job) = JOB.lock().unwrap().as_mut() {
            for (key, value) in fields.as_object().unwrap() {
                job[key] = value.clone();
            }
        }
    };
    let imported = match crate::audio::import::start_import(app.clone(), path, title, language, None, None).await {
        Ok(imported) => imported,
        Err(e) => return finish(json!({"state": "failed", "error": e.to_string()})),
    };
    finish(json!({"state": "done", "meeting_id": imported.meeting_id, "duration_seconds": imported.duration_seconds.round(), "segments": imported.segments_count}));
    drop(running); // the summary below may still be running when the next file starts: that job is not this one's to fail
    let pool = app.state::<crate::state::AppState>().db_manager.pool().clone();
    if let Ok(Some(folder)) = crate::database::repositories::transcript::TranscriptsRepository::folder_for_meeting(&pool, &imported.meeting_id).await {
        let folder = std::path::PathBuf::from(folder);
        let _pending = crate::summary::auto::Pending::start(&folder);
        let _in_use = crate::meeting_folder::InUse::start(&folder);
        crate::summary::auto::after_final_transcript(&app, &folder, started).await;
    }
}

/// Held while a `transcribe_file` job imports its file: if the import ends without a result (a
/// panic), the job is marked failed. Left "running", it refused every later file until Dixit restarted.
struct Running(&'static Mutex<Option<Value>>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(job) = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            if job["state"] == "running" {
                job["state"] = json!("failed");
                job["error"] = json!("The transcription stopped unexpectedly; try again");
            }
        }
    }
}

fn transcription_status() -> String {
    let Some(mut job) = JOB.lock().unwrap().clone() else {
        return "No file transcribed through MCP since Dixit started.".to_string();
    };
    if job["state"] == "running" {
        if let Some(p) = crate::audio::import::last_progress() {
            job["stage"] = json!(p.stage);
            job["progress_percentage"] = json!(p.progress_percentage);
        }
    }
    job.to_string()
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Captions that stopped (turned off in Teams, window closed) while Dixit's own transcription
/// goes on are a thing of the past: the reply comes from the transcription again.
/// ponytail: all or nothing; splice captions up to their last turn and the transcription after it
/// if the names of the earlier part turn out to matter.
const CAPTIONS_STALE_SECS: f64 = 90.0;

fn captions_are_live(captions: &[Turn], segments: &[Turn]) -> bool {
    let last = |turns: &[Turn]| turns.iter().map(|t| t.end).fold(f64::MIN, f64::max);
    !captions.is_empty() && last(captions) + CAPTIONS_STALE_SECS >= last(segments)
}

/// Turns that end within the last `minutes` before `now` (seconds from recording start).
fn render(turns: &[Turn], now: f64, minutes: f64) -> String {
    let from = now - minutes * 60.0;
    let lines: Vec<String> = turns
        .iter()
        .filter(|t| t.end >= from && !t.text.trim().is_empty())
        .map(|t| match t.name.as_str() {
            "" => format!("[{}] {}", clock(t.start), t.text.trim()),
            name => format!("[{}] {}: {}", clock(t.start), name, t.text.trim()),
        })
        .collect();
    if lines.is_empty() {
        return format!("Nothing transcribed in the last {minutes} minutes.");
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(name: &str, text: &str, start: f64, end: f64) -> Turn {
        Turn { name: name.into(), text: text.into(), start, end }
    }

    #[test]
    fn stale_captions_give_way_to_the_transcription() {
        let captions = [turn("Rossi Mario", "con i sottotitoli", 10.0, 600.0)];
        assert!(captions_are_live(&captions, &[])); // nothing else to show
        assert!(captions_are_live(&captions, &[turn("", "in pari", 640.0, 650.0)]));
        assert!(!captions_are_live(&captions, &[turn("", "sottotitoli spenti da un pezzo", 900.0, 910.0)]));
        assert!(!captions_are_live(&[], &[turn("", "solo trascrizione", 1.0, 2.0)]));
    }

    #[test]
    fn render_keeps_only_the_window() {
        let turns = [
            turn("Rossi Mario", "vecchio", 10.0, 20.0),
            turn("Rossi Mario", "a cavallo", 290.0, 310.0),
            turn("", "senza nome", 3700.0, 3705.0),
        ];
        assert_eq!(render(&turns, 3720.0, 5.0), "[61:40] senza nome");
        assert_eq!(render(&turns[..2], 600.0, 5.0), "[04:50] Rossi Mario: a cavallo");
        assert_eq!(render(&turns, 10_000.0, 5.0), "Nothing transcribed in the last 5 minutes.");
    }

    #[tokio::test]
    async fn a_job_that_dies_is_marked_failed() {
        let job: &'static Mutex<Option<Value>> = Box::leak(Box::new(Mutex::new(Some(json!({"state": "running"})))));
        let died = tokio::spawn(async move {
            let _running = Running(job);
            panic!("import blew up");
        });
        assert!(died.await.is_err());
        assert_eq!(job.lock().unwrap().as_ref().unwrap()["state"], "failed");

        // a job that finished keeps its result
        *job.lock().unwrap() = Some(json!({"state": "done"}));
        drop(Running(job));
        assert_eq!(job.lock().unwrap().as_ref().unwrap()["state"], "done");
    }

    async fn post(addr: std::net::SocketAddr, extra: &str, body: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("POST /mcp HTTP/1.1\r\nHost: x\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len());
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn a_client_that_sends_nothing_is_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Arc::new(|| None)));
        for sent in ["", "POST /mcp HTTP/1.1\r\nContent-Length: 50\r\n\r\n{\"half\":"] {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(sent.as_bytes()).await.unwrap();
            let mut out = String::new();
            // the server closes the connection instead of waiting forever
            let closed = tokio::time::timeout(std::time::Duration::from_secs(3), s.read_to_string(&mut out)).await;
            assert!(closed.is_ok(), "still open after {sent:?}");
        }
    }

    #[tokio::test]
    async fn speaks_mcp_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Arc::new(|| None)));

        let init = post(addr, "", r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).await;
        assert!(init.starts_with("HTTP/1.1 200"), "{init}");
        assert!(init.contains(r#""protocolVersion":"2025-06-18""#), "{init}");

        let note = post(addr, "", r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(note.starts_with("HTTP/1.1 202"), "{note}");

        let list = post(addr, "", r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        assert!(list.contains("live_transcript"), "{list}");

        let call = post(addr, "", r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"live_transcript","arguments":{}}}"#).await;
        assert!(call.contains("No call in progress"), "{call}");

        let minutes = post(addr, "", r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"live_transcript","arguments":{"minutes":"dieci"}}}"#).await;
        assert!(minutes.contains(r#""isError":true"#) && minutes.contains("`minutes` must be a number"), "{minutes}");

        let relative = post(addr, "", r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"transcribe_file","arguments":{"path":"call.mp4"}}}"#).await;
        assert!(relative.contains(r#""isError":true"#) && relative.contains("must be absolute"), "{relative}");
        let missing = post(addr, "", r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"transcribe_file","arguments":{"path":"/nope/call.mp4"}}}"#).await;
        assert!(missing.contains(r#""isError":true"#) && missing.contains("does not exist"), "{missing}");
        let status = post(addr, "", r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"transcription_status","arguments":{}}}"#).await;
        assert!(status.contains("No file transcribed"), "{status}");

        let batch = post(addr, "", r#"[{"jsonrpc":"2.0","id":9,"method":"ping"}]"#).await;
        assert!(batch.starts_with("HTTP/1.1 200") && batch.contains("-32600") && batch.contains("Batch requests are not supported"), "{batch}");

        let web = post(addr, "Origin: http://evil.example\r\n", r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#).await;
        assert!(web.starts_with("HTTP/1.1 403"), "{web}");
    }

    /// The saved-meeting tools through the real HTTP server, with a database behind it.
    #[tokio::test]
    async fn serves_the_meeting_tools_over_http() {
        use crate::library::fixtures::{meeting, pool};
        let p = pool().await;
        meeting(&p, "m1", "Sprint review", "2026-10-23T10:00:00+00:00", &[(1.0, "Rossi", "Il rilascio slitta a luglio"), (9.0, "Bianchi", "Perché il sistema è lento")]).await;
        sqlx::query("INSERT INTO meeting_note_entries VALUES ('n1', 'm1', 'chiedere il budget', 6000, 'a', '2026-10-26T08:00:00+00:00')").execute(&p).await.unwrap();
        crate::search::sync_text(&p).await.unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pool = p.clone();
        tokio::spawn(serve(listener, Arc::new(move || Some(pool.clone()))));

        // The reply's body is JSON-RPC; the tool's own text sits in result.content[0].text.
        let call = |name: &str, args: Value| {
            let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string();
            async move {
                let raw = post(addr, "", &body).await;
                serde_json::from_str::<Value>(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap()
            }
        };
        let text = |v: &Value| v["result"]["content"][0]["text"].as_str().unwrap().to_string();

        let tools = post(addr, "", r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        for name in ["live_transcript", "transcribe_file", "transcription_status", "list_meetings", "get_meeting", "search_transcripts"] {
            assert!(tools.contains(name), "{name} missing: {tools}");
        }

        let list = call("list_meetings", json!({"updated_since": "2026-10-01"})).await;
        let list: Value = serde_json::from_str(&text(&list)).unwrap();
        assert_eq!((list["total"].clone(), list["meetings"][0]["id"].clone()), (json!(1), json!("m1")));

        let md = text(&call("get_meeting", json!({"id": "m1", "format": "markdown"})).await);
        assert!(md.starts_with("# Sprint review") && md.contains("**Rossi:** Il rilascio slitta a luglio") && md.contains("> Nota [00:06] chiedere il budget"), "{md}");

        let found = call("search_transcripts", json!({"query": "perche", "mode": "classic"})).await;
        let found: Value = serde_json::from_str(&text(&found)).unwrap();
        assert_eq!((found["results"][0]["meeting_id"].clone(), found["results"][0]["at"].clone()), (json!("m1"), json!("00:01"))); // the passage starts at 00:01 (both lines are one chunk)

        // a bad argument is a tool error (isError), not a protocol error
        let bad = call("get_meeting", json!({"id": "nope"})).await;
        assert_eq!(bad["result"]["isError"], true);
        assert!(text(&bad).contains("No meeting"));
        assert!(call("nope", json!({})).await["error"]["code"] == -32602);
    }
}

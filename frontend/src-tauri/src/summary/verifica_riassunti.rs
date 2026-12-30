//! Dixit: classification and summary of every meeting in a copy of the DB, with the local LLM.
//!
//! DIXIT_DB_COPY=/path/copy.sqlite DIXIT_OUT=/path/out \
//!   cargo test --lib -p meetily verifica_riassunti -- --ignored --nocapture
//! Optional: DIXIT_MODEL (default gemma4:latest, via Ollama), DIXIT_ONLY (meeting id prefix),
//! DIXIT_IDS (meeting ids, comma-separated), DIXIT_TEMPLATE (this template instead of the one of
//! the meeting's type, e.g. project_sync, which is never picked automatically).
//! With the app's own engine, as the colleagues run it: DIXIT_PROVIDER=builtin-ai
//! DIXIT_MODEL=gemma4:e4b DIXIT_APP_DATA=<dir with models/summary/*.gguf>.
//! The run goes on after a meeting with missing sections and fails at the end, report written.
//! Notes in meeting_note_entries (if the copy has the table) go to <user_notes> as in the app.

use crate::summary::auto::transcript_text;
use crate::summary::classification::classify_meeting;
use crate::summary::llm_client::LLMProvider;
use crate::summary::processor::generate_meeting_summary;
use crate::summary::service::format_user_notes;
use crate::summary::templates;
use sqlx::SqlitePool;

/// Numbers in the summary that never appear in the transcript: candidates for invented facts.
fn numbers_not_in(summary: &str, transcript: &str) -> Vec<String> {
    let numbers = |s: &str| {
        s.split(|c: char| !c.is_ascii_digit())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let known = numbers(transcript);
    let mut missing: Vec<String> = numbers(summary).into_iter().filter(|n| !known.contains(n)).collect();
    missing.dedup();
    missing
}

#[tokio::test]
#[ignore]
async fn verifica_riassunti() {
    let Ok(db) = std::env::var("DIXIT_DB_COPY") else {
        return eprintln!("DIXIT_DB_COPY not set, skipping");
    };
    let out = std::path::PathBuf::from(std::env::var("DIXIT_OUT").expect("DIXIT_OUT"));
    std::fs::create_dir_all(&out).unwrap();
    let model = std::env::var("DIXIT_MODEL").unwrap_or_else(|_| "gemma4:latest".into());
    let pool = SqlitePool::connect(&format!("sqlite://{db}?mode=ro")).await.unwrap();
    let meetings: Vec<(String, String)> =
        sqlx::query_as("SELECT id, title FROM meetings ORDER BY created_at").fetch_all(&pool).await.unwrap();
    let client = reqwest::Client::new();
    let provider: LLMProvider = std::env::var("DIXIT_PROVIDER").map_or(LLMProvider::Ollama, |p| LLMProvider::from_str(&p).expect("DIXIT_PROVIDER"));
    let app_data = std::env::var("DIXIT_APP_DATA").ok().map(std::path::PathBuf::from);
    // The built-in engine's real room for the transcript (Gemma 4 E4B: 32768 tokens of context).
    let threshold = if provider == LLMProvider::BuiltInAI { crate::summary::service::builtin_token_threshold(32768) } else { 130_000 };
    let ids: Vec<String> = std::env::var("DIXIT_IDS").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let mut report = Vec::new();
    let mut failures = Vec::new();

    let only = std::env::var("DIXIT_ONLY").unwrap_or_default();
    for (id, title) in meetings.into_iter().filter(|(id, _)| id.starts_with(&only) && (ids.is_empty() || ids.contains(id))) {
        let text = transcript_text(&pool, &id).await.unwrap();
        let notes = format_user_notes(&crate::notes::list(&pool, &id).await.unwrap_or_default());
        let class = classify_meeting(&client, &provider, &model, "", &text, None, None, app_data.as_ref(), None)
            .await
            .unwrap();
        let template_id = std::env::var("DIXIT_TEMPLATE").unwrap_or_else(|_| class.kind.template_id().to_string());
        // In the app the templates outside the built-in five come from the bundle's resources: here, from the repo.
        let template = templates::get_template(&template_id).unwrap_or_else(|_| {
            let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates").join(format!("{template_id}.json"));
            serde_json::from_str(&std::fs::read_to_string(file).expect("template file")).expect("template json")
        });
        let started = std::time::Instant::now();
        let summary = generate_meeting_summary(
            &client, &provider, &model, "", &text, "", &notes, &template_id, &template,
            threshold, None, None, None, None, None, app_data.as_ref(), None, Some("it"), Some("it"), None,
        )
        .await
        .unwrap();
        let missing_sections: Vec<&str> = template
            .sections
            .iter()
            .map(|s| s.title.as_str())
            .filter(|t| !summary.english_markdown.contains(t))
            .collect();
        // An Italian summary carries the template's Italian titles, whatever the model translated.
        let missing_italian_titles: Vec<&str> =
            template.sections.iter().filter_map(|s| s.title_it.as_deref()).filter(|t| !summary.final_markdown.contains(t)).collect();
        let suspicious = numbers_not_in(&summary.final_markdown, &text);
        eprintln!("{id} {title}: {} ({:?}) missing sections {missing_sections:?}", class.kind.id(), class.reason);
        std::fs::write(out.join(format!("{id}.md")), &summary.final_markdown).unwrap();
        std::fs::write(out.join(format!("{id}.en.md")), &summary.english_markdown).unwrap();
        std::fs::write(out.join(format!("{id}.transcript.txt")), &text).unwrap();
        report.push(serde_json::json!({
            "id": id, "title": title, "chars": text.chars().count(), "type": class.kind.id(),
            "reason": class.reason, "template": template_id,
            "missing_sections": missing_sections, "missing_italian_titles": missing_italian_titles,
            "numbers_not_in_transcript": suspicious,
            "seconds": started.elapsed().as_secs(), "notes": notes,
        }));
        if !missing_sections.is_empty() {
            failures.push(format!("{id}: missing sections {missing_sections:?}"));
        }
        std::fs::write(out.join("report.json"), serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
    let _ = crate::summary::summary_engine::shutdown_sidecar_gracefully().await;
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn numbers_not_in_transcript_are_flagged() {
    assert_eq!(numbers_not_in("Stima 3350 giorni, 12 persone", "secondo me 3350 ci potrebbe stare"), vec!["12"]);
}

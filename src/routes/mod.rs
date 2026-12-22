use askama::Template;
use axum::{
    extract::{ConnectInfo, Form, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
};
use chrono::Utc;
use std::net::SocketAddr;

use crate::db;
use crate::generation::format_retry_display;
use crate::models::{BrowseParams, SearchForm, SubmitForm, SubmitRatingForm, ThinkingPreference};
use crate::services::embedding::EmbeddingService;
use crate::services::rate_limiter::RateLimiter;
use crate::state::AppState;
use crate::tasks;
use crate::templates::{
    BrowseSummaryItem, BrowseTemplate, EntriesTemplate, EntryDetailTemplate, EntryItem,
    GenerationPartialTemplate, IndexTemplate, RatingPartialTemplate, SearchResultItem,
    SearchResultsTemplate,
};
use crate::utils::cost_format::cost_display;
use crate::utils::markdown_renderer::render_markdown_to_html;
use crate::utils::timestamp_linker::replace_timestamps_in_html;

/// Helper function to extract client IP address from request headers or socket address.
pub fn extract_client_ip(headers: &HeaderMap, addr: &SocketAddr) -> String {
    if let Some(forwarded) = headers.get("x-forwarded-for").and_then(|h| h.to_str().ok())
        && let Some(first_ip) = forwarded.split(',').next()
    {
        let trimmed = first_ip.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|h| h.to_str().ok()) {
        let trimmed = real_ip.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    addr.ip().to_string()
}

fn render_template<T: Template>(template: &T) -> Html<String> {
    match template.render() {
        Ok(html) => Html(html),
        Err(e) => {
            tracing::error!("Template render failed: {e}");
            Html("<p>Internal rendering error</p>".into())
        }
    }
}

/// Builds the "Für YouTube kopieren" clipboard payload: the YouTube-format
/// summary plus a model/cost/version attribution footer at the bottom.
///
/// Returns an empty string when there is no YouTube text to copy, in which
/// case templates hide the copy button.
fn youtube_clipboard_text(
    youtube_text: &str,
    model: &str,
    cost_display: &str,
    app_version: &str,
) -> String {
    let body = youtube_text.trim_end();
    if body.is_empty() {
        return String::new();
    }
    let mut footer = String::new();
    if !model.is_empty() {
        footer.push_str(model);
        if !cost_display.is_empty() {
            footer.push_str(&format!(" (cost: {cost_display})"));
        }
    } else if !cost_display.is_empty() {
        footer.push_str(&format!("(cost: {cost_display})"));
    }
    if !app_version.is_empty() {
        if !footer.is_empty() {
            footer.push('\n');
        }
        footer.push_str(&format!("rocketrecap-dot-com v{app_version}"));
    }
    if footer.is_empty() {
        return body.to_string();
    }
    format!("{body}\n\n{footer}")
}

fn validate_thinking_preference(
    model_name: &str,
    preference: ThinkingPreference,
) -> Result<(), &'static str> {
    if crate::state::supported_thinking_levels(model_name).contains(&preference) {
        Ok(())
    } else {
        Err("This model does not support the selected thinking level.")
    }
}

/// GET / — renders the index page with the submission form.
pub async fn index(State(app): State<AppState>) -> impl IntoResponse {
    let template = IndexTemplate {
        models: app.model_options.as_ref().clone(),
        app_version: app.app_version,
        auto_model: crate::tasks::AUTO_MODEL,
    };
    render_template(&template)
}

/// POST /process_transcript — accepts a form submission, checks for duplicates,
/// spawns a background summarization task, and returns an HTMX polling partial.
pub async fn process_transcript(
    State(app): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(input): Form<SubmitForm>,
) -> impl IntoResponse {
    // Find the model option
    let model = app.model_options.iter().find(|m| m.name == input.model);
    let model = match model {
        Some(m) => m.clone(),
        None => return Html("<p>Invalid model selected.</p>".to_string()),
    };

    if let Err(message) = validate_thinking_preference(&input.model, input.thinking_level) {
        return Html(format!("<p>Invalid thinking preference: {message}</p>"));
    }

    // Resolve `auto` before quota checks so the effective model is rated.
    let mut effective_model = model.clone();
    if effective_model.name == "auto" {
        let resolved = crate::tasks::resolve_auto_model().to_string();
        if let Some(concrete) = app.model_options.iter().find(|m| m.name == resolved) {
            effective_model = concrete.clone();
        }
    }

    // Check the whole fallback chain: reject only when every candidate
    // model exhausted its daily quota, not at the first tired primary.
    let chain = crate::tasks::get_fallback_chain(&effective_model.name);
    let allowed = RateLimiter::check_chain_available(
        &chain,
        &app.model_options,
        &app.db,
        &app.model_counts,
        &app.last_reset_day,
    )
    .await;
    if !allowed {
        return Html(
            "<p>Rate limit exceeded for this model. Please try again later.</p>".to_string(),
        );
    }

    // Check at least one of original_source_link or transcript is provided
    let url_empty = input.original_source_link.trim().is_empty();
    let transcript_empty = input
        .transcript
        .as_ref()
        .is_none_or(|t| t.trim().is_empty());
    if url_empty && transcript_empty {
        return Html(
            "<p>Error: Please provide either a YouTube URL, Hacker News URL, or paste content.</p>"
                .to_string(),
        );
    }

    // Split, validate, and normalize input URLs/IDs
    let mut normalized_links = Vec::new();
    if !url_empty {
        let items = crate::utils::url_validator::split_urls(&input.original_source_link);
        for item in &items {
            match crate::utils::url_validator::parse_source_url(item) {
                crate::utils::url_validator::ParsedSource::YouTube(norm) => {
                    normalized_links.push(norm);
                }
                crate::utils::url_validator::ParsedSource::HackerNews(_, norm) => {
                    normalized_links.push(norm);
                }
                crate::utils::url_validator::ParsedSource::Unknown(u) => {
                    return Html(format!(
                        "<p>Error: The provided value '{}' is neither a valid YouTube URL, video ID, nor a Hacker News URL.</p>",
                        u
                    ));
                }
            }
        }
    }
    // Create items to process individually
    let items_to_process: Vec<(String, Option<String>)> = if normalized_links.is_empty() {
        vec![(String::new(), input.transcript.clone())]
    } else {
        normalized_links
            .into_iter()
            .enumerate()
            .map(|(idx, link)| {
                let transcript_for_link = if idx == 0 {
                    input.transcript.clone()
                } else {
                    None
                };
                (link, transcript_for_link)
            })
            .collect()
    };

    let mut html_results = Vec::new();

    for (link, transcript) in items_to_process {
        let single_input = SubmitForm {
            original_source_link: link,
            transcript,
            model: input.model.clone(),
            google_search_grounding: input.google_search_grounding,
            url_context: input.url_context,
            include_glossary: input.include_glossary,
            output_language: input.output_language.clone(),
            thinking_level: input.thinking_level,
        };

        // Check for duplicates using state's DeduplicationService
        let mut duplicate_id = None;

        if let Some(ref transcript_str) = single_input.transcript {
            let trimmed_transcript = transcript_str.trim();
            if !trimmed_transcript.is_empty()
                && let Ok(Some(existing_id)) = app
                    .dedup_service
                    .check_duplicate_by_transcript(&app.db, trimmed_transcript, &single_input.model)
                    .await
            {
                duplicate_id = Some(existing_id);
            }
        }

        if duplicate_id.is_none()
            && !single_input.original_source_link.trim().is_empty()
            && let Ok(Some(existing_id)) = app
                .dedup_service
                .check_duplicate(
                    &app.db,
                    single_input.original_source_link.trim(),
                    &single_input.model,
                )
                .await
        {
            duplicate_id = Some(existing_id);
        }

        let item_id = if let Some(existing_id) = duplicate_id {
            existing_id
        } else {
            // Insert new row
            let timestamp_start = Utc::now().to_rfc3339();
            let new_id = match db::insert_new_summary(
                &app.db,
                &single_input,
                &addr.to_string(),
                &timestamp_start,
                app.app_version,
            )
            .await
            {
                Ok(id) => id,
                Err(e) => return Html(format!("<p>Error: {}</p>", e)),
            };

            // Spawn background task
            let app_clone = app.clone();
            let db_clone = app.db.clone();
            tokio::spawn(async move {
                tasks::process_summary(db_clone, new_id, app_clone).await;
            });

            new_id
        };

        let partial_html = render_generation_partial(&app, item_id, None).await;
        html_results.push(partial_html.0);
    }

    Html(html_results.join("\n"))
}

/// POST /generations/{identifier} — polling endpoint that returns the current
/// partial summary or final result for a given generation.
pub async fn get_generation(
    State(app): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(identifier): Path<i64>,
) -> impl IntoResponse {
    let client_ip = extract_client_ip(&headers, &addr);
    render_generation_partial(&app, identifier, Some(&client_ip)).await
}

/// Explicitly retry a terminal generation. The compare-and-set is idempotent:
/// repeated clicks or requests while a worker owns it do not start extra work.
pub async fn retry_generation(
    State(app): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(identifier): Path<i64>,
) -> impl IntoResponse {
    let client_ip = extract_client_ip(&headers, &addr);
    match db::retry_generation(&app.db, identifier).await {
        Ok(true) => {
            let app_clone = app.clone();
            let db_clone = app.db.clone();
            tokio::spawn(async move {
                tasks::process_summary(db_clone, identifier, app_clone).await;
            });
            render_generation_partial(&app, identifier, Some(&client_ip)).await
        }
        Ok(false) => render_generation_partial(&app, identifier, Some(&client_ip)).await,
        Err(_) => Html("<p>Unable to schedule retry.</p>".into()),
    }
}

/// GET /browse — paginated browse page showing summaries from the database.
pub async fn browse_summaries(
    State(app): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<BrowseParams>,
) -> impl IntoResponse {
    let client_ip = extract_client_ip(&headers, &addr);

    let page = params.page.unwrap_or(0);
    let page_size = 20;
    let summaries = db::fetch_browse_page(&app.db, page, page_size)
        .await
        .unwrap_or_default();
    let has_next = summaries.len() == page_size as usize;

    let mut items = Vec::new();
    for s in summaries {
        // The summary is rendered exactly once; timestamps inside it link to YouTube.
        let summary_html = replace_timestamps_in_html(
            &render_markdown_to_html(&s.summary),
            &s.original_source_link,
        );
        let rating_stats = db::fetch_rating_stats(&app.db, s.identifier, Some(&client_ip))
            .await
            .unwrap_or_default();
        let cost = cost_display(s.cost);
        let clipboard_text = youtube_clipboard_text(
            &s.timestamped_summary_in_youtube_format,
            &s.model,
            &cost,
            app.app_version,
        );

        items.push(BrowseSummaryItem {
            identifier: s.identifier,
            model: s.model,
            rs_summarizer_version: s.rs_summarizer_version,
            cost_display: cost,
            original_source_link: s.original_source_link,
            title: s.title,
            summary_html,
            clipboard_text,
            rating_stats,
        });
    }

    let template = BrowseTemplate {
        summaries: items,
        app_version: app.app_version,
        page,
        has_next,
    };
    render_template(&template)
}

/// Shorten a source link for the entries overview table.
fn short_link(link: &str) -> String {
    const MAX_CHARS: usize = 60;
    let chars: Vec<char> = link.chars().collect();
    if chars.len() <= MAX_CHARS {
        link.to_string()
    } else {
        chars[..MAX_CHARS].iter().collect::<String>() + "…"
    }
}

/// Page size of the all-entries browser. 50 metadata rows stay light because
/// the overview query loads no transcripts, summaries, or embeddings.
pub const ENTRIES_PAGE_SIZE: u32 = 50;

/// GET /entries — paginated overview of ALL database entries.
///
/// Renders only metadata (link, request datetime, model, cost). Summaries
/// are lazy-loaded per row via [`entry_detail`]; the transcript (Volltext)
/// never leaves the server.
pub async fn entries_page(
    State(app): State<AppState>,
    Query(params): Query<BrowseParams>,
) -> impl IntoResponse {
    let page = params.page.unwrap_or(0);
    let rows = db::fetch_entries_page(&app.db, page, ENTRIES_PAGE_SIZE)
        .await
        .unwrap_or_default();
    let has_next = rows.len() == ENTRIES_PAGE_SIZE as usize;

    let entries = rows
        .into_iter()
        .map(|row| EntryItem {
            identifier: row.identifier,
            model: row.model,
            short_link: short_link(&row.original_source_link),
            original_source_link: row.original_source_link,
            title: row.title,
            timestamp_start: row.summary_timestamp_start,
            cost_display: cost_display(row.cost),
        })
        .collect();

    let template = EntriesTemplate {
        entries,
        app_version: app.app_version,
        page,
        has_next,
    };
    render_template(&template)
}

/// GET /entries/{identifier}/detail — lazy-loaded detail fragment for one
/// entry: rendered summary plus metadata, rating, and copy button.
///
/// The transcript (Volltext) is never selected from the database and can
/// therefore not leak into the response. Unknown identifiers yield 404.
pub async fn entry_detail(
    State(app): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(identifier): Path<i64>,
) -> impl IntoResponse {
    let client_ip = extract_client_ip(&headers, &addr);
    let detail = db::fetch_entry_detail(&app.db, identifier)
        .await
        .ok()
        .flatten();
    let Some(d) = detail else {
        return (
            StatusCode::NOT_FOUND,
            Html("<p>Eintrag nicht gefunden.</p>".to_string()),
        )
            .into_response();
    };

    let summary_html = replace_timestamps_in_html(
        &render_markdown_to_html(&d.summary),
        &d.original_source_link,
    );
    let rating_stats = db::fetch_rating_stats(&app.db, d.identifier, Some(&client_ip))
        .await
        .unwrap_or_default();
    let cost = cost_display(d.cost);
    let clipboard_text = youtube_clipboard_text(
        &d.timestamped_summary_in_youtube_format,
        &d.model,
        &cost,
        app.app_version,
    );

    let template = EntryDetailTemplate {
        identifier: d.identifier,
        model: d.model,
        rs_summarizer_version: d.rs_summarizer_version,
        cost_display: cost,
        timestamp_start: d.summary_timestamp_start,
        original_source_link: d.original_source_link,
        title: d.title,
        summary_html,
        clipboard_text,
        rating_stats,
    };
    render_template(&template).into_response()
}

/// POST /summaries/{identifier}/rate — rate a summary or article content (1-5 stars).
pub async fn submit_rating(
    State(app): State<AppState>,
    Path(identifier): Path<i64>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(input): Form<SubmitRatingForm>,
) -> impl IntoResponse {
    let client_ip = extract_client_ip(&headers, &addr);

    // Verify summary exists
    let summary = db::fetch_summary(&app.db, identifier).await.ok().flatten();
    if summary.is_none() {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Html("<p>Summary not found.</p>".to_string()),
        )
            .into_response();
    }

    if let Err(e) = db::upsert_rating(
        &app.db,
        identifier,
        &client_ip,
        input.summary_rating,
        input.content_rating,
    )
    .await
    {
        tracing::error!("Failed to submit rating: {e}");
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Html(format!("<p>Error submitting rating: {e}</p>")),
        )
            .into_response();
    }

    let rating_stats = db::fetch_rating_stats(&app.db, identifier, Some(&client_ip))
        .await
        .unwrap_or_default();

    let template = RatingPartialTemplate {
        identifier,
        rating_stats,
    };
    render_template(&template).into_response()
}

/// POST /search — similarity search endpoint using embeddings.
pub async fn search_similar(
    State(app): State<AppState>,
    Form(query): Form<SearchForm>,
) -> impl IntoResponse {
    let embedding_svc =
        EmbeddingService::new(app.gemini_api_key.clone(), "gemini-embedding-001", 3072);

    let results = match embedding_svc.embed_text(&query.query).await {
        Ok(query_embedding) => {
            match embedding_svc
                .find_similar(&app.db, &query_embedding, 10)
                .await
            {
                Ok(similar) => {
                    let mut full_results = Vec::new();
                    for (id, score) in similar {
                        if let Ok(Some(summary)) = db::fetch_summary(&app.db, id).await {
                            let summary_html = render_markdown_to_html(&summary.summary);
                            full_results.push(SearchResultItem {
                                identifier: summary.identifier,
                                model: summary.model,
                                score,
                                summary_html,
                                original_source_link: summary.original_source_link,
                            });
                        }
                    }
                    full_results
                }
                Err(_) => Vec::new(),
            }
        }
        Err(_) => Vec::new(),
    };

    let template = SearchResultsTemplate { results };
    render_template(&template)
}

/// Helper to render the generation partial for a given identifier.
///
/// `client_ip` personalizes the rating component; `None` renders anonymous
/// aggregate stats (used for the initial submission response before polling).
async fn render_generation_partial(
    app: &AppState,
    identifier: i64,
    client_ip: Option<&str>,
) -> Html<String> {
    let summary = db::fetch_summary(&app.db, identifier).await.ok().flatten();

    match summary {
        Some(s) => {
            // Render markdown summary as HTML with clickable YouTube timestamps.
            let summary_html = replace_timestamps_in_html(
                &render_markdown_to_html(&s.summary),
                &s.original_source_link,
            );
            let rating_stats = db::fetch_rating_stats(&app.db, s.identifier, client_ip)
                .await
                .unwrap_or_default();
            let cost = cost_display(s.cost);
            let clipboard_text = youtube_clipboard_text(
                &s.timestamped_summary_in_youtube_format,
                &s.model,
                &cost,
                app.app_version,
            );

            let template = GenerationPartialTemplate {
                identifier: s.identifier,
                summary: summary_html,
                summary_done: s.summary_done,
                generation_status: s.generation_status,
                error_message: s.generation_error_message,
                retry_display: format_retry_display(&s.next_retry_at),
                model: s.model,
                cost_display: cost,
                original_source_link: s.original_source_link,
                clipboard_text,
                rating_stats,
            };
            render_template(&template)
        }
        None => Html("<p>Summary not found.</p>".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    async fn build_test_state() -> AppState {
        let db_pool = db::init_db("sqlite::memory:")
            .await
            .expect("Failed to init in-memory DB for route tests");

        let model = crate::state::ModelOption {
            name: "gemini-3.5-flash-lite".to_string(),
            input_price_per_mtoken: 0.30,
            output_price_per_mtoken: 2.50,
            context_window: 1_048_576,
            rpm_limit: 15,
            tpm_limit: 250_000,
            rpd_limit: 500,
            architecture: crate::state::ModelArchitecture::Gemini,
        };

        AppState {
            app_version: crate::APP_VERSION,
            db: db_pool,
            model_options: Arc::new(vec![model]),
            model_counts: Arc::new(RwLock::new(HashMap::new())),
            last_reset_day: Arc::new(RwLock::new(None)),
            tpm_tracker: Arc::new(tokio::sync::Mutex::new(
                crate::services::rate_limiter::TpmTracker::new(),
            )),
            gemini_api_key: "dummy_key".to_string(),
            #[cfg(feature = "nn-mapper")]
            nn_mapper: None,
            viz_data: None,
            model_locks: Arc::new(RwLock::new(HashMap::new())),
            dedup_service: crate::services::deduplication::DeduplicationService::new(
                std::time::Duration::from_secs(300),
            ),
            download_limiter: Arc::new(
                crate::services::download_limiter::DownloadLimiter::from_env(),
            ),
        }
    }

    #[tokio::test]
    async fn test_process_transcript_multi_url_splitting() {
        let state = build_test_state().await;
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let input = SubmitForm {
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ https://news.ycombinator.com/item?id=40000000".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
        thinking_level: Default::default(),
        };

        let response = process_transcript(State(state.clone()), ConnectInfo(addr), Form(input))
            .await
            .into_response();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body_bytes.to_vec()).unwrap();

        // Verify HTML output contains polling partials for both generated IDs
        assert!(
            html.contains("id=\"generation-1\""),
            "Should contain partial for ID 1: {}",
            html
        );
        assert!(
            html.contains("id=\"generation-2\""),
            "Should contain partial for ID 2: {}",
            html
        );

        // Verify database contains 2 distinct rows with individual links
        let row1 = db::fetch_summary(&state.db, 1).await.unwrap().unwrap();
        let row2 = db::fetch_summary(&state.db, 2).await.unwrap().unwrap();

        assert_eq!(
            row1.original_source_link,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(
            row2.original_source_link,
            "https://news.ycombinator.com/item?id=40000000"
        );
    }

    #[tokio::test]
    async fn test_process_transcript_multi_url_deduplication() {
        let state = build_test_state().await;
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        // First submission: single URL
        let input1 = SubmitForm {
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
            thinking_level: Default::default(),
        };
        let _ = process_transcript(State(state.clone()), ConnectInfo(addr), Form(input1)).await;

        // Second submission: multi-URL with 1 existing and 1 new link
        let input2 = SubmitForm {
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ https://news.ycombinator.com/item?id=40000000".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
        thinking_level: Default::default(),
        };
        let response = process_transcript(State(state.clone()), ConnectInfo(addr), Form(input2))
            .await
            .into_response();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body_bytes.to_vec()).unwrap();

        // Should return existing ID 1 for duplicate link and new ID 2 for new link
        assert!(html.contains("id=\"generation-1\""));
        assert!(html.contains("id=\"generation-2\""));

        // Only 2 total rows should exist in database
        let row3 = db::fetch_summary(&state.db, 3).await.unwrap();
        assert!(
            row3.is_none(),
            "Row 3 should not exist due to deduplication of item 1"
        );
    }

    #[tokio::test]
    async fn test_process_transcript_invalid_url_rejection() {
        let state = build_test_state().await;
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let input = SubmitForm {
            original_source_link: "not_a_valid_link".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
            thinking_level: Default::default(),
        };

        let response = process_transcript(State(state.clone()), ConnectInfo(addr), Form(input))
            .await
            .into_response();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body_bytes.to_vec()).unwrap();

        assert!(html.contains(
            "Error: The provided value 'not_a_valid_link' is neither a valid YouTube URL"
        ));
        assert!(db::fetch_summary(&state.db, 1).await.unwrap().is_none());
    }

    #[test]
    fn named_thinking_levels_are_limited_to_gemini_3() {
        use ThinkingPreference::*;
        // Gemini 3.x supports its documented matrix, including xhigh clamps.
        assert!(validate_thinking_preference("gemini-3.8-flash", Medium).is_ok());
        assert!(validate_thinking_preference("gemini-3.8-flash", Minimal).is_err());
        assert!(validate_thinking_preference("gemini-3.6-flash", Minimal).is_ok());
        assert!(validate_thinking_preference("gemini-3-flash-preview", XHigh).is_err());
        // Helium and Hydrogen accept xhigh; only Helium also takes minimal.
        assert!(validate_thinking_preference("gemini-helium", XHigh).is_ok());
        assert!(validate_thinking_preference("gemini-helium", Minimal).is_ok());
        assert!(validate_thinking_preference("gemini-4-hydrogen", XHigh).is_ok());
        assert!(validate_thinking_preference("gemini-4-hydrogen", Minimal).is_err());
        // "auto" delegates to the AUTO_MODEL matrix.
        assert!(validate_thinking_preference("auto", High).is_ok());
        assert!(validate_thinking_preference("auto", XHigh).is_err());
        assert!(validate_thinking_preference("auto", Auto).is_ok());
        // Gemini 2.5, Gemma, and Hetzner only accept auto.
        assert!(validate_thinking_preference("gemini-2.5-flash-lite", Medium).is_err());
        assert!(validate_thinking_preference("hetzner-qwen-3.8-27b", High).is_err());
        assert!(validate_thinking_preference("gemma-4-31b-it", Low).is_err());
        assert!(validate_thinking_preference("gemini-2.5-flash-lite", Auto).is_ok());
    }

    #[tokio::test]
    async fn multi_url_submission_preserves_thinking_level() {
        let state = build_test_state().await;
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let input = SubmitForm {
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ https://news.ycombinator.com/item?id=40000000".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
            thinking_level: ThinkingPreference::Medium,
        };

        let _ = process_transcript(State(state.clone()), ConnectInfo(addr), Form(input)).await;
        assert_eq!(
            db::fetch_summary(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .thinking_level,
            ThinkingPreference::Medium
        );
        assert_eq!(
            db::fetch_summary(&state.db, 2)
                .await
                .unwrap()
                .unwrap()
                .thinking_level,
            ThinkingPreference::Medium
        );
    }

    #[tokio::test]
    async fn unsupported_model_rejects_named_thinking_level_before_insertion() {
        let mut state = build_test_state().await;
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let input = SubmitForm {
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            transcript: None,
            model: "gemini-3.5-flash-lite".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
            thinking_level: ThinkingPreference::Medium,
        };
        state.model_options = Arc::new(vec![crate::state::ModelOption {
            name: "gemini-2.5-flash-lite".to_string(),
            input_price_per_mtoken: 0.10,
            output_price_per_mtoken: 0.40,
            context_window: 1_048_576,
            rpm_limit: 10,
            tpm_limit: 250_000,
            rpd_limit: 20,
            architecture: crate::state::ModelArchitecture::Gemini,
        }]);

        let response = process_transcript(
            State(state.clone()),
            ConnectInfo(addr),
            Form(SubmitForm {
                model: "gemini-2.5-flash-lite".to_string(),
                ..input
            }),
        )
        .await
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8(body.to_vec())
                .unwrap()
                .contains("Invalid thinking preference")
        );
        assert!(db::fetch_summary(&state.db, 1).await.unwrap().is_none());
    }

    #[test]
    fn index_template_exposes_accessible_thinking_selector() {
        let html = IndexTemplate {
            models: crate::state::get_default_models(),
            app_version: crate::APP_VERSION,
            auto_model: crate::tasks::AUTO_MODEL,
        }
        .render()
        .unwrap();
        assert!(html.contains("<label for=\"thinking_level\">Thinking effort</label>"));
        assert!(html.contains("id=\"thinking-level-help\""));
        for value in ["auto", "minimal", "low", "medium", "high", "xhigh"] {
            assert!(html.contains(&format!("value=\"{value}\"")));
        }
        assert!(html.contains("value=\"high\" selected"));
        // Capability attributes drive the thinking UI; no prefix sniffing.
        assert!(!html.contains("startsWith('gemini-3.')"));
        assert!(html.contains("data-thinking-levels=\"auto,low,medium,high,xhigh\""));
        assert!(html.contains("data-default-thinking=\"xhigh\""));
        assert!(html.contains("data-thinking-levels=\"auto,minimal,low,medium,high\""));
        assert!(html.contains("Auto (gemini-3.5-flash-lite)"));
        assert!(html.contains(&format!("rs-summarizer v{}", crate::APP_VERSION)));
    }

    #[tokio::test]
    async fn browse_shows_runtime_and_persisted_summary_versions() {
        let state = build_test_state().await;
        sqlx::query(
            "INSERT INTO summaries (model, summary, summary_done, rs_summarizer_version) VALUES (?, ?, ?, ?)",
        )
        .bind("test-model")
        .bind("completed")
        .bind(true)
        .bind("1.2.3")
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO summaries (model, summary_done) VALUES (?, ?)")
            .bind("legacy-model")
            .bind(true)
            .execute(&state.db)
            .await
            .unwrap();

        let response = browse_summaries(
            State(state.clone()),
            ConnectInfo("127.0.0.1:8080".parse().unwrap()),
            HeaderMap::new(),
            Query(crate::models::BrowseParams { page: None }),
        )
        .await
        .into_response();
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();

        assert!(html.contains(&format!("rs-summarizer v{}", crate::APP_VERSION)));
        assert!(html.contains("Generated by rs-summarizer v1.2.3"));
        assert!(html.contains("Generated by rs-summarizer Version unbekannt"));
    }

    #[test]
    fn generation_partial_polls_only_active_states_and_exposes_retry() {
        let active = GenerationPartialTemplate {
            identifier: 7,
            summary: String::new(),
            summary_done: false,
            generation_status: "retry_wait".into(),
            error_message: String::new(),
            retry_display: "Wiederholung in ca. 1 Minute (geplant um 12:01 Uhr)".into(),
            model: "gemini-3.6-flash".into(),
            cost_display: String::new(),
            original_source_link: String::new(),
            clipboard_text: String::new(),
            rating_stats: crate::models::RatingStats::default(),
        }
        .render()
        .unwrap();
        assert!(active.contains("hx-trigger=\"every 1s\""));
        assert!(active.contains("Wiederholung in ca. 1 Minute"));

        let failed = GenerationPartialTemplate {
            identifier: 7,
            summary: "<p>partial</p>".into(),
            summary_done: true,
            generation_status: "partial_failed".into(),
            error_message: "The model stopped before completing the summary.".into(),
            retry_display: String::new(),
            model: "gemini-3.6-flash".into(),
            cost_display: String::new(),
            original_source_link: String::new(),
            clipboard_text: String::new(),
            rating_stats: crate::models::RatingStats::default(),
        }
        .render()
        .unwrap();
        assert!(!failed.contains("hx-trigger=\"every 1s\""));
        assert!(failed.contains("role=\"alert\""));
        assert!(failed.contains("Retry summary"));
        assert!(failed.contains("incomplete and was not published"));
    }

    #[test]
    fn generation_partial_succeeded_shows_source_rating_and_copy_button() {
        let html = GenerationPartialTemplate {
            identifier: 7,
            summary: "<p><strong>1:23 Intro</strong></p>".into(),
            summary_done: true,
            generation_status: "succeeded".into(),
            error_message: String::new(),
            retry_display: String::new(),
            model: "gemini-3.6-flash".into(),
            cost_display: "$0.04".into(),
            original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            clipboard_text: format!(
                "*Intro* 1:23\n\ngemini-3.6-flash (cost: $0.04)\nrocketrecap-dot-com v{}",
                crate::APP_VERSION
            ),
            rating_stats: crate::models::RatingStats::default(),
        }
        .render()
        .unwrap();
        assert!(html.contains("Summary Complete"));
        assert!(html.contains("gemini-3.6-flash"));
        assert!(html.contains("$0.04"));
        assert!(html.contains("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(html.contains(">Source</a>"));
        assert!(html.contains("rating-container-7"));
        assert!(html.contains("Für YouTube kopieren"));
        assert!(html.contains("data-clipboard"));
        assert!(!html.contains("<footer>"));
        // Model and cost stay at the top; the clipboard payload carries them
        // as a footer at the bottom.
        let body_pos = html.find("Intro").unwrap();
        assert!(html.find("gemini-3.6-flash").unwrap() < body_pos);
        assert!(html.find("$0.04").unwrap() < body_pos);
        let clipboard_pos = html.find("data-clipboard").unwrap();
        assert!(clipboard_pos < html.rfind("gemini-3.6-flash").unwrap());
        assert!(clipboard_pos < html.rfind("(cost: $0.04)").unwrap());
        assert!(clipboard_pos < html.rfind("rocketrecap-dot-com").unwrap());
    }

    #[test]
    fn youtube_clipboard_appends_model_cost_footer() {
        assert_eq!(
            youtube_clipboard_text("*Intro* 1:23\nBody", "gemini-3.6-flash", "$0.04", "1.8.4"),
            "*Intro* 1:23\nBody\n\ngemini-3.6-flash (cost: $0.04)\nrocketrecap-dot-com v1.8.4"
        );
        // Trailing newlines are normalized to a single blank line.
        assert_eq!(
            youtube_clipboard_text("Body\n\n", "gemini-3.6-flash", "$0.04", "1.8.4"),
            "Body\n\ngemini-3.6-flash (cost: $0.04)\nrocketrecap-dot-com v1.8.4"
        );
        // Free models: model only, no cost part.
        assert_eq!(
            youtube_clipboard_text("Body", "hetzner-qwen-3.6-35b", "", "1.8.4"),
            "Body\n\nhetzner-qwen-3.6-35b\nrocketrecap-dot-com v1.8.4"
        );
        // No YouTube text: empty payload so templates hide the button.
        assert_eq!(
            youtube_clipboard_text("", "gemini-3.6-flash", "$0.04", "1.8.4"),
            ""
        );
        assert_eq!(
            youtube_clipboard_text("  \n ", "gemini-3.6-flash", "$0.04", "1.8.4"),
            ""
        );
        // No attribution available at all: plain body.
        assert_eq!(youtube_clipboard_text("Body", "", "", ""), "Body");
        // Version attribution survives a missing model.
        assert_eq!(
            youtube_clipboard_text("Body", "", "", "1.8.4"),
            "Body\n\nrocketrecap-dot-com v1.8.4"
        );
    }

    #[test]
    fn browse_renders_summary_once_with_linked_timestamps_and_copy_button() {
        let summary_html = replace_timestamps_in_html(
            &render_markdown_to_html("**1:23 Intro**\n\nBody text"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        );
        let html = BrowseTemplate {
            summaries: vec![BrowseSummaryItem {
                identifier: 1,
                model: "gemini-3.6-flash".into(),
                rs_summarizer_version: "1.8.0".into(),
                cost_display: "$0.04".into(),
                original_source_link: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                title: "Test Video Title".into(),
                summary_html,
                clipboard_text: format!(
                    "*Intro* 1:23\n\ngemini-3.6-flash (cost: $0.04)\nrocketrecap-dot-com v{}",
                    crate::APP_VERSION
                ),
                rating_stats: crate::models::RatingStats::default(),
            }],
            app_version: crate::APP_VERSION,
            page: 0,
            has_next: false,
        }
        .render()
        .unwrap();
        // Body text is visible exactly once; "Intro" appears twice: once visibly
        // in the summary and once in the hidden clipboard payload.
        assert_eq!(html.matches("Body text").count(), 1);
        assert_eq!(html.matches("Intro").count(), 2);
        assert!(html.contains("t=83s"));
        assert!(html.contains("Für YouTube kopieren"));
        assert!(html.contains("data-clipboard"));
        assert!(html.contains("$0.04"));
        assert!(!html.contains("<footer>"));
        // Model and cost stay in the header; the clipboard payload carries
        // them as a footer at the bottom.
        let body_pos = html.find("Body text").unwrap();
        assert!(html.find("gemini-3.6-flash").unwrap() < body_pos);
        assert!(html.find("$0.04").unwrap() < body_pos);
        let clipboard_pos = html.find("data-clipboard").unwrap();
        assert!(clipboard_pos < html.rfind("gemini-3.6-flash").unwrap());
        assert!(clipboard_pos < html.rfind("(cost: $0.04)").unwrap());
        assert!(clipboard_pos < html.rfind("rocketrecap-dot-com").unwrap());
    }
}

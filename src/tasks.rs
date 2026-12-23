use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;
use tokio::time::sleep;
use tracing;

use crate::db;
use crate::errors::{ProcessError, SummaryError, TranscriptError};
use crate::generation::{GenerationStatus, MAX_RETRY_ATTEMPTS, PublicErrorCode, retry_delay};
use crate::models::Summary;
use crate::services::embedding::{EmbeddingService, embedding_to_bytes};
use crate::services::summary::SummaryService;
use crate::services::transcript::TranscriptService;
use crate::state::{AppState, ModelOption};
use crate::utils::markdown_converter::convert_markdown_to_youtube_format;
use crate::utils::url_validator::split_urls;

/// Core background task that orchestrates the full summarization pipeline.
/// Spawned by tokio after a new summary row is inserted.
pub async fn process_summary(db_pool: SqlitePool, identifier: i64, app: AppState) {
    // Claim queued work atomically. A duplicate spawn or retry request cannot
    // create a second live stream for the same row.
    match db::transition_generation(
        &db_pool,
        identifier,
        GenerationStatus::Queued,
        GenerationStatus::Running,
        None,
        None,
        true,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::error!(identifier, %error, "Failed to claim generation");
            return;
        }
    }
    if let Err(e) = process_summary_inner(&db_pool, identifier, &app).await {
        tracing::error!(identifier = identifier, error = %e, "Processing failed");
        mark_error(&db_pool, identifier, &e).await;
    }
}

/// Model backing the `auto` selection. `auto` deliberately performs no
/// heuristic (no transcript-duration or word-count branching); it always
/// resolves to this model and its regular fallback chain applies.
pub const AUTO_MODEL: &str = "gemini-3.5-flash-lite";

/// Resolves the `auto` pseudo-model to the concrete model name.
pub fn resolve_auto_model() -> &'static str {
    AUTO_MODEL
}

/// Formats a ProcessError into a user-friendly raw error message.
fn format_process_error(e: &ProcessError) -> String {
    match e {
        ProcessError::Summary(SummaryError::ApiError(msg)) => msg.clone(),
        ProcessError::Transcript(TranscriptError::YtDlpFailed(msg)) => msg.clone(),
        other => other.to_string(),
    }
}

/// Maps a pipeline failure to an actionable German message for the end user.
///
/// Unknown errors fall back to a generic German message so technical API or
/// yt-dlp internals never leak into the UI.
pub fn user_facing_error_message(error: &ProcessError) -> String {
    match error {
        ProcessError::Transcript(TranscriptError::NoSubtitles) => {
            "Für dieses Video sind keine Untertitel verfügbar. Du kannst das Transkript unter ‚Erweiterte Optionen‘ manuell einfügen."
                .to_string()
        }
        ProcessError::Transcript(TranscriptError::YtDlpFailed(_))
        | ProcessError::Transcript(TranscriptError::Timeout(_)) => {
            "YouTube blockiert derzeit den automatischen Untertitel-Abruf. Bitte füge das Transkript unter ‚Erweiterte Optionen‘ manuell ein oder versuche es später noch einmal."
                .to_string()
        }
        ProcessError::TranscriptTooShort
        | ProcessError::Summary(SummaryError::TranscriptTooShort) => {
            "Das Transkript ist zu kurz für eine Zusammenfassung (mindestens 30 Wörter erforderlich)."
                .to_string()
        }
        ProcessError::Summary(summary_error) if is_model_overloaded(summary_error) => {
            "Das ausgewählte KI-Modell ist momentan ausgelastet. Ein automatischer Neuversuch läuft, oder du kannst ein anderes Modell auswählen."
                .to_string()
        }
        ProcessError::Summary(SummaryError::TpmLimitExceeded {
            estimated,
            limit,
            model,
        }) => {
            format!(
                "Das Transkript ist zu groß für das Minuten-Limit von {model} (ca. {estimated} Tokens, Limit: {limit} Tokens pro Minute). Bitte wähle ein Modell mit höherem Minuten-Limit oder kürze das Transkript."
            )
        }
        _ => "Die Zusammenfassung konnte nicht erstellt werden. Bitte versuche es später noch einmal oder wähle ein anderes Modell."
            .to_string(),
    }
}

/// Detects model-overload failures (HTTP 503 / 429 / quota exhaustion / high demand).
fn is_model_overloaded(error: &SummaryError) -> bool {
    if is_summary_rate_limited(error) {
        return true;
    }
    match error {
        SummaryError::ApiError(message) => {
            message.contains("503")
                || message.contains("high demand")
                || message.contains("overloaded")
                || message.contains("Overloaded")
        }
        _ => false,
    }
}

/// Helper to construct the daily rate limit fallback chain for a starting model.
///
/// Invariant: a cheap or free model never falls back onto an expensive-tier
/// model, and no model ever falls back onto a strictly more expensive one
/// (see `ModelOption::is_expensive`). Gemma models deliberately appear in no
/// chain: their 16K TPM cap makes them unsuitable as automatic fallbacks.
pub(crate) fn get_fallback_chain(model_name: &str) -> Vec<&str> {
    match model_name {
        "gemini-helium" => vec![
            "gemini-helium",
            "gemini-4-hydrogen",
            "gemini-3.8-flash",
            "gemini-3.6-flash",
            "gemini-3-flash-preview",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-4-hydrogen" => vec![
            "gemini-4-hydrogen",
            "gemini-helium",
            "gemini-3.8-flash",
            "gemini-3.6-flash",
            "gemini-3-flash-preview",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-3.8-flash" => vec![
            "gemini-3.8-flash",
            "gemini-3.6-flash",
            "gemini-3-flash-preview",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-3.6-flash" => vec![
            "gemini-3.6-flash",
            "gemini-3.8-flash",
            "gemini-3-flash-preview",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-3-flash-preview" => vec![
            "gemini-3-flash-preview",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-3.5-flash-lite" => vec![
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-3.1-flash-lite" => vec![
            "gemini-3.1-flash-lite",
            "gemini-3.5-flash-lite",
            "gemini-2.5-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "gemini-2.5-flash-lite" => vec![
            "gemini-2.5-flash-lite",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
        ],
        "hetzner-qwen-3.8-27b" => vec![
            "hetzner-qwen-3.8-27b",
            "hetzner-qwen-3.6-35b",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
        ],
        "hetzner-qwen-3.6-35b" => vec![
            "hetzner-qwen-3.6-35b",
            "hetzner-qwen-3.8-27b",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-flash-lite",
        ],
        other => vec![other],
    }
}

/// Resolves the model name to use, falling back to alternatives if a model's daily rate limit has been hit.
#[allow(dead_code)]
async fn resolve_model_with_fallback(
    initial_model_name: &str,
    app: &AppState,
) -> Result<String, ProcessError> {
    let chain = get_fallback_chain(initial_model_name);
    for model_name in chain {
        if let Some(model) = app.model_options.iter().find(|m| m.name == model_name) {
            let allowed = crate::services::rate_limiter::RateLimiter::check_rate_limit(
                model,
                &app.model_counts,
                &app.last_reset_day,
            )
            .await;
            if allowed {
                return Ok(model_name.to_string());
            }
        }
    }
    // Default to the initial model if all are exhausted
    Ok(initial_model_name.to_string())
}

/// Global rate limiter implementation to ensure requests to a specific model do not exceed its RPM limit.
async fn enforce_rpm_limit(model_name: &str, rpm_limit: u32, app: &AppState) {
    if rpm_limit == 0 {
        return;
    }
    let delay_per_request = Duration::from_secs_f64(60.0 / (rpm_limit as f64));
    let lock = app.get_model_lock(model_name).await;
    let mut last_request_time = lock.lock().await;
    let now = std::time::Instant::now();
    if let Some(last_time) = *last_request_time
        && let Some(elapsed) = now.checked_duration_since(last_time)
        && elapsed < delay_per_request
    {
        let sleep_dur = delay_per_request - elapsed;
        tracing::info!(
            model = model_name,
            sleep_ms = sleep_dur.as_millis(),
            "RPM limit delay active, sleeping"
        );
        tokio::time::sleep(sleep_dur).await;
    }
    *last_request_time = Some(std::time::Instant::now());
}

use crate::services::hacker_news::HackerNewsService;

/// Represents the aggregated output of the model pipeline run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SummaryOutput {
    pub summary_text: String,
    pub thinking_text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cost: f64,
}

/// Extracts YouTube transcript for a given URL using TranscriptService.
pub async fn fetch_youtube_content(
    url: &str,
    identifier: i64,
    app: &AppState,
) -> Result<String, ProcessError> {
    let _permit = app.download_limiter.acquire_yt_dlp_permit().await;
    let transcript_svc = TranscriptService::new("/dev/shm");
    tracing::info!(
        identifier = identifier,
        url = %url,
        "Downloading transcript for video"
    );

    let text = transcript_svc.download_transcript(url, identifier).await?;

    let size_bytes = text.len();
    let word_count = text.split_whitespace().count();

    tracing::info!(
        identifier = identifier,
        url = %url,
        size_bytes = size_bytes,
        word_count = word_count,
        "Downloaded transcript successfully"
    );

    // Best-effort: title the row right away; failures leave the title empty
    // for the backfill worker. Never fails the summarization itself.
    match transcript_svc.fetch_title(url).await {
        Ok(title) => {
            if let Err(e) = db::update_title(&app.db, identifier, &title).await {
                tracing::debug!(identifier = identifier, error = %e, "Could not store video title");
            }
        }
        Err(e) => {
            tracing::debug!(identifier = identifier, error = %e, "Could not fetch video title");
        }
    }

    Ok(text)
}

/// Fetched Hacker News content plus the post title (free from the HN API).
pub struct HnContent {
    pub text: String,
    pub title: String,
}

/// Fetches Hacker News submission, comments, and linked article content.
pub async fn fetch_hn_content(
    hn_id: u64,
    user_pasted: Option<&str>,
    hn_svc: &HackerNewsService,
    app: &AppState,
) -> Result<HnContent, ProcessError> {
    let _permit = app.download_limiter.acquire_hn_permit().await;
    tracing::info!(story_id = hn_id, "Fetching Hacker News submission");

    let hn_res = hn_svc
        .fetch_hn_submission(hn_id, user_pasted)
        .await
        .map_err(|e| ProcessError::Summary(SummaryError::ApiError(e)))?;

    let text = hn_res.combined_text;
    let size_bytes = text.len();
    let word_count = text.split_whitespace().count();

    tracing::info!(
        story_id = hn_id,
        size_bytes = size_bytes,
        word_count = word_count,
        "Fetched Hacker News submission successfully"
    );

    Ok(HnContent {
        text,
        title: hn_res.title,
    })
}

/// Budget source keys for the title backfill worker.
pub const TITLE_SOURCE_YOUTUBE: &str = "youtube";
pub const TITLE_SOURCE_HN: &str = "hackernews";

/// Titles longer than this are truncated before storing (display safety).
const MAX_TITLE_CHARS: usize = 500;

fn title_backfill_allowance(source: &str) -> u32 {
    let (var, default) = if source == TITLE_SOURCE_YOUTUBE {
        ("TITLE_YT_PER_DAY", 100)
    } else {
        ("TITLE_HN_PER_DAY", 1000)
    };
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn title_backfill_batch() -> u32 {
    std::env::var("TITLE_BACKFILL_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
}

fn title_backfill_interval() -> Duration {
    std::env::var("TITLE_BACKFILL_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(600))
}

fn truncate_title(title: &str) -> String {
    let trimmed = title.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= MAX_TITLE_CHARS {
        trimmed.to_string()
    } else {
        chars[..MAX_TITLE_CHARS].iter().collect::<String>() + "…"
    }
}

/// Classify an untitled URL for the backfill worker.
fn classify_title_url(url: &str) -> Option<&'static str> {
    if crate::utils::url_validator::validate_youtube_url(url).is_some() {
        Some(TITLE_SOURCE_YOUTUBE)
    } else if crate::utils::url_validator::validate_hn_url(url).is_some() {
        Some(TITLE_SOURCE_HN)
    } else {
        None
    }
}

/// One backfill step: title up to `batch` distinct URLs, honoring the daily
/// per-source budgets. Returns `(youtube_titled, hn_titled)`.
///
/// Every attempt consumes budget (success or failure) so persistently failing
/// URLs cannot hammer the remotes; failures are counted per URL and retried
/// with quadratic backoff (`title_backfill_failures`, migration 012).
pub async fn title_backfill_once(db_pool: &SqlitePool, app: &AppState, batch: u32) -> (u32, u32) {
    let urls = match db::fetch_untitled_urls(db_pool, batch).await {
        Ok(urls) => urls,
        Err(e) => {
            tracing::warn!(error = %e, "Title backfill: cannot list untitled URLs");
            return (0, 0);
        }
    };
    let transcript_svc = TranscriptService::new("/dev/shm");
    let hn_svc = HackerNewsService::new();
    let (mut yt_done, mut hn_done) = (0, 0);
    let mut yt_exhausted = false;
    let mut hn_exhausted = false;
    for url in &urls {
        let Some(source) = classify_title_url(url) else {
            tracing::debug!(url = %url, "Title backfill: skipping unclassifiable URL");
            continue;
        };
        if (source == TITLE_SOURCE_YOUTUBE && yt_exhausted)
            || (source == TITLE_SOURCE_HN && hn_exhausted)
        {
            continue;
        }
        let remaining =
            db::title_budget_remaining(db_pool, source, title_backfill_allowance(source))
                .await
                .unwrap_or(0);
        if remaining == 0 {
            tracing::info!(source = source, "Title backfill: daily budget exhausted");
            if source == TITLE_SOURCE_YOUTUBE {
                yt_exhausted = true;
            } else {
                hn_exhausted = true;
            }
            continue;
        }
        if let Err(e) = db::title_budget_consume(db_pool, source).await {
            tracing::warn!(error = %e, "Title backfill: cannot consume budget");
            continue;
        }
        let fetched: Result<String, String> = if source == TITLE_SOURCE_YOUTUBE {
            let _permit = app.download_limiter.acquire_yt_dlp_permit().await;
            transcript_svc
                .fetch_title(url)
                .await
                .map_err(|e| e.to_string())
        } else {
            let hn_id = crate::utils::url_validator::validate_hn_url(url).unwrap_or(0);
            let _permit = app.download_limiter.acquire_hn_permit().await;
            hn_svc.fetch_story_title(hn_id).await
        };
        match fetched {
            Ok(title) => {
                let title = truncate_title(&title);
                match db::update_title_for_url(db_pool, url, &title).await {
                    Ok(rows) => {
                        tracing::info!(url = %url, rows = rows, title = %title, "Title backfill: titled");
                        db::clear_title_failures(db_pool, url).await;
                        if source == TITLE_SOURCE_YOUTUBE {
                            yt_done += 1;
                        } else {
                            hn_done += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(url = %url, error = %e, "Title backfill: cannot store title");
                    }
                }
            }
            Err(e) => {
                db::record_title_failure(db_pool, url).await;
                tracing::warn!(url = %url, error = %e, "Title backfill: fetch failed, backing off");
            }
        }
    }
    (yt_done, hn_done)
}

/// Background loop filling in missing titles day after day. Idempotent and
/// safe to abort at any point: untitled URLs are simply retried later.
pub async fn title_backfill_loop(db_pool: SqlitePool, app: AppState) {
    // Let startup (migrations, resume) settle before the first sweep.
    sleep(Duration::from_secs(60)).await;
    loop {
        let (yt, hn) = title_backfill_once(&db_pool, &app, title_backfill_batch()).await;
        if yt + hn > 0 {
            tracing::info!(youtube = yt, hackernews = hn, "Title backfill step done");
        }
        sleep(title_backfill_interval()).await;
    }
}

/// Validates transcript text length and returns it if within bounds (30 to 280,000 words).
pub fn process_pasted_transcript(raw_text: &str) -> Result<String, ProcessError> {
    let word_count = raw_text.split_whitespace().count();
    if word_count < 30 {
        return Err(ProcessError::TranscriptTooShort);
    }
    if word_count > 280_000 {
        return Err(ProcessError::TranscriptTooLong(word_count));
    }
    Ok(raw_text.to_string())
}

/// Encapsulates model resolution, fallback chain execution, rate limiting, and streaming summary generation.
#[allow(clippy::too_many_arguments)]
/// Helper to detect if a SummaryError represents a rate limit / 429 / quota error.
fn is_summary_rate_limited(err: &SummaryError) -> bool {
    match err {
        SummaryError::RateLimited => true,
        SummaryError::ApiError(msg) => {
            msg.contains("ResourceExhausted")
                || msg.contains("429")
                || msg.contains("RESOURCE_EXHAUSTED")
                || msg.contains("quota")
                || msg.contains("Quota")
        }
        _ => false,
    }
}

fn fallback_downgrades_thinking_level(
    initial_model_name: &str,
    fallback_model_name: &str,
    preference: crate::models::ThinkingPreference,
) -> bool {
    initial_model_name != fallback_model_name
        && preference != crate::models::ThinkingPreference::Auto
        && crate::services::summary::effective_thinking_level(initial_model_name, preference)
            != crate::services::summary::effective_thinking_level(fallback_model_name, preference)
}

/// Encapsulates model resolution, fallback chain execution, rate limiting, and streaming summary generation.
#[allow(clippy::too_many_arguments)]
pub async fn run_model_pipeline(
    db_pool: &SqlitePool,
    identifier: i64,
    app: &AppState,
    input_text: &str,
    initial_model_name: &str,
    google_search_grounding: bool,
    url_context: bool,
    include_glossary: bool,
    output_language: &str,
    thinking_preference: crate::models::ThinkingPreference,
) -> Result<SummaryOutput, ProcessError> {
    let summary_svc = SummaryService::new(app.gemini_api_key.clone());

    let mut model_name = initial_model_name.to_string();
    if model_name == "auto" {
        model_name = resolve_auto_model().to_string();
    }

    let fallback_chain = get_fallback_chain(&model_name);
    let mut last_error = None;
    let mut tpm_error: Option<ProcessError> = None;
    let prompt_estimate =
        crate::services::rate_limiter::RateLimiter::estimate_prompt_tokens(input_text.len());

    for candidate_name in fallback_chain {
        let model = match parse_model_option(candidate_name, &app.model_options) {
            Ok(m) => m,
            Err(_) => continue,
        };

        // TPM pre-check: skip candidates whose per-minute budget cannot fit
        // this prompt even on an empty window; remember the first error in
        // case no candidate can take the prompt. A temporarily exhausted
        // window backs off once, then yields to the next fallback candidate.
        let tpm_decision = crate::services::rate_limiter::RateLimiter::check_tpm_capacity(
            &app.tpm_tracker,
            &model.name,
            model.tpm_limit,
            prompt_estimate,
        )
        .await;
        let tpm_decision =
            if let crate::services::rate_limiter::TpmDecision::Wait(wait) = tpm_decision {
                tracing::info!(
                    model = %model.name,
                    wait_secs = wait.as_secs(),
                    "TPM window temporarily exhausted, waiting for budget"
                );
                tokio::time::sleep(wait.min(Duration::from_secs(60))).await;
                crate::services::rate_limiter::RateLimiter::check_tpm_capacity(
                    &app.tpm_tracker,
                    &model.name,
                    model.tpm_limit,
                    prompt_estimate,
                )
                .await
            } else {
                tpm_decision
            };
        match tpm_decision {
            crate::services::rate_limiter::TpmDecision::Allowed => {}
            crate::services::rate_limiter::TpmDecision::OverLimit => {
                tracing::warn!(
                    model = %model.name,
                    estimated_tokens = prompt_estimate,
                    tpm_limit = model.tpm_limit,
                    "Candidate model TPM limit too small for prompt, skipping to next fallback"
                );
                if tpm_error.is_none() {
                    tpm_error = Some(ProcessError::Summary(SummaryError::TpmLimitExceeded {
                        model: model.name.clone(),
                        estimated: prompt_estimate,
                        limit: model.tpm_limit,
                    }));
                }
                continue;
            }
            crate::services::rate_limiter::TpmDecision::Wait(_) => {
                tracing::warn!(
                    model = %model.name,
                    "TPM window still exhausted after backoff, skipping to next fallback"
                );
                continue;
            }
        }

        if fallback_downgrades_thinking_level(&model_name, &model.name, thinking_preference) {
            tracing::warn!(
                identifier,
                selected_thinking_level = %thinking_preference,
                fallback_model = %model.name,
                "Fallback model does not support the saved Gemini 3 thinking level; omitting it"
            );
        }

        // Check daily rate limit for candidate model (persistent: reloads
        // from `model_daily_usage` on LA day rollover)
        let allowed = crate::services::rate_limiter::RateLimiter::check_rate_limit_persistent(
            &model,
            &app.db,
            &app.model_counts,
            &app.last_reset_day,
        )
        .await;

        if !allowed {
            tracing::warn!(
                model = %model.name,
                "Candidate model daily rate limit exceeded, skipping to next fallback"
            );
            continue;
        }

        // Increment candidate model's counter (persistent write-through to
        // `model_daily_usage`, so a restart keeps the spent quota)
        crate::services::rate_limiter::RateLimiter::increment_counter_persistent(
            &app.db,
            &model.name,
            &app.model_counts,
        )
        .await;

        // Update database model name to the candidate model being attempted
        if let Err(e) = db::update_model(db_pool, identifier, &model.name).await {
            tracing::warn!(identifier = identifier, error = %e, "Failed to update DB model name");
        }

        let mut attempts = 0;
        let mut model_succeeded = false;
        let mut model_output = SummaryOutput::default();

        loop {
            attempts += 1;

            // Enforce RPM limit for candidate model
            enforce_rpm_limit(&model.name, model.rpm_limit, app).await;

            match summary_svc
                .generate_summary(
                    db_pool,
                    identifier,
                    input_text,
                    &model,
                    google_search_grounding,
                    url_context,
                    include_glossary,
                    output_language,
                    thinking_preference,
                )
                .await
            {
                Ok(res) => {
                    model_output = SummaryOutput {
                        summary_text: res.summary_text,
                        thinking_text: res.thinking_text,
                        input_tokens: res.input_tokens,
                        output_tokens: res.output_tokens,
                        thinking_tokens: res.thinking_tokens,
                        cost: res.cost,
                    };
                    model_succeeded = true;
                    break;
                }
                Err(e) => {
                    let err_str = e.to_string();
                    if (err_str.contains("experiencing high demand")
                        || err_str.contains("high demand")
                        || err_str.contains("503")
                        || err_str.contains("connection")
                        || err_str.contains("timed out")
                        || err_str.contains("stream ended")
                        || err_str.contains("provider stream error"))
                        && attempts < MAX_RETRY_ATTEMPTS
                    {
                        let sleep_dur = if std::env::var("INTEGRATION_TEST").is_ok()
                            || std::env::var("TEST_MODE").is_ok()
                        {
                            Duration::from_millis(10)
                        } else {
                            retry_delay(attempts)
                        };
                        let retry_at = (Utc::now()
                            + chrono::Duration::from_std(sleep_dur).unwrap_or_default())
                        .to_rfc3339();
                        let _ = db::transition_generation(
                            db_pool,
                            identifier,
                            GenerationStatus::Running,
                            GenerationStatus::RetryWait,
                            Some((
                                PublicErrorCode::Unavailable,
                                PublicErrorCode::Unavailable.message(),
                            )),
                            Some(&retry_at),
                            false,
                        )
                        .await;
                        tracing::warn!(
                            model = %model.name,
                            attempt = attempts,
                            sleep_secs = sleep_dur.as_secs(),
                            error = %e,
                            "Retryable Gemini generation failure, retrying later"
                        );
                        tokio::time::sleep(sleep_dur).await;
                        if !db::transition_generation(
                            db_pool,
                            identifier,
                            GenerationStatus::RetryWait,
                            GenerationStatus::Running,
                            None,
                            None,
                            true,
                        )
                        .await
                        .unwrap_or(false)
                        {
                            return Err(ProcessError::Summary(SummaryError::ApiError(
                                "retry ownership lost".into(),
                            )));
                        }
                        continue;
                    }

                    if is_summary_rate_limited(&e) {
                        tracing::warn!(
                            model = %model.name,
                            error = %err_str,
                            "Gemini API rate limited during generation, attempting next model in fallback chain"
                        );
                        last_error = Some(ProcessError::Summary(e));
                        break; // Try next model in fallback_chain
                    }

                    return Err(ProcessError::Summary(e));
                }
            }
        }

        if model_succeeded {
            return Ok(model_output);
        }
    }

    Err(last_error
        .or(tpm_error)
        .unwrap_or(ProcessError::Summary(SummaryError::RateLimited)))
}

/// Saves final summary state to database, converts markdown for YouTube format, and generates vector embeddings.
pub async fn finalize_and_embed(
    db_pool: &SqlitePool,
    app: &AppState,
    identifier: i64,
    summary: &SummaryOutput,
) -> Result<(), ProcessError> {
    let timestamp_end = Utc::now().to_rfc3339();
    db::mark_summary_done(
        db_pool,
        identifier,
        summary.input_tokens as i64,
        summary.output_tokens as i64,
        summary.thinking_tokens as i64,
        &summary.thinking_text,
        summary.cost,
        &timestamp_end,
    )
    .await?;

    let youtube_text = convert_markdown_to_youtube_format(&summary.summary_text);
    db::mark_timestamps_done(db_pool, identifier, &youtube_text).await?;

    let embedding_svc =
        EmbeddingService::new(app.gemini_api_key.clone(), "gemini-embedding-001", 3072);

    match embedding_svc.embed_text(&summary.summary_text).await {
        Ok(embedding) => {
            let bytes = embedding_to_bytes(&embedding);
            if let Err(e) =
                db::store_embedding(db_pool, identifier, &bytes, "gemini-embedding-001").await
            {
                tracing::warn!(identifier = identifier, error = %e, "Failed to store embedding");
            }
        }
        Err(e) => {
            tracing::warn!(identifier = identifier, error = %e, "Failed to compute embedding");
        }
    }

    Ok(())
}

/// Inner implementation that returns Result for clean error handling.
async fn process_summary_inner(
    db_pool: &SqlitePool,
    identifier: i64,
    app: &AppState,
) -> Result<(), ProcessError> {
    // Step 1: Ensure row exists (retry with backoff)
    let summary =
        wait_until_row_exists(db_pool, identifier, Duration::from_millis(100), 400).await?;

    let urls = split_urls(&summary.original_source_link);
    let first_url = urls.first().cloned().unwrap_or_default();
    let is_hn_url = crate::utils::url_validator::validate_hn_url(&first_url).is_some();

    let mut combined_output = SummaryOutput::default();
    let hn_svc = HackerNewsService::new();

    if summary.transcript.is_empty() {
        // Sequential download and summarization loop
        let mut downloaded_transcripts = Vec::new();

        for url in &urls {
            let is_hn = crate::utils::url_validator::validate_hn_url(url).is_some();
            let process_result = async {
                let raw_transcript = if is_hn {
                    let hn_id = crate::utils::url_validator::validate_hn_url(url).unwrap();
                    let hn = fetch_hn_content(hn_id, None, &hn_svc, app).await?;
                    if let Err(e) = db::update_title(db_pool, identifier, &hn.title).await {
                        tracing::debug!(identifier = identifier, error = %e, "Could not store HN title");
                    }
                    hn.text
                } else {
                    fetch_youtube_content(url, identifier, app).await?
                };

                let transcript = process_pasted_transcript(&raw_transcript)?;

                if urls.len() > 1 {
                    let header = format!("\n\n### Summary for {}\n", url);
                    db::update_summary_chunk(db_pool, identifier, &header).await?;
                }

                let pipeline_res = run_model_pipeline(
                    db_pool,
                    identifier,
                    app,
                    &transcript,
                    &summary.model,
                    summary.google_search_grounding,
                    summary.url_context,
                    summary.include_glossary,
                    &summary.output_language,
                    summary.thinking_level,
                )
                .await?;

                Ok((transcript, pipeline_res))
            }
            .await;

            match process_result {
                Ok((transcript, res)) => {
                    downloaded_transcripts.push((url.clone(), transcript));

                    combined_output.input_tokens += res.input_tokens;
                    combined_output.output_tokens += res.output_tokens;
                    combined_output.thinking_tokens += res.thinking_tokens;
                    combined_output.cost += res.cost;

                    if !combined_output.thinking_text.is_empty() {
                        combined_output.thinking_text.push_str("\n\n");
                    }
                    combined_output
                        .thinking_text
                        .push_str(&format!("--- Thinking for {} ---\n", url));
                    combined_output.thinking_text.push_str(&res.thinking_text);
                    combined_output.summary_text.push_str(&res.summary_text);
                }
                Err(err) => {
                    tracing::error!(url = %url, error = %err, "Failed to process item");
                    // A parent with any failed item must not be published as a
                    // complete aggregate. Chunks already persisted remain a
                    // diagnostic partial draft and the supervisor marks it
                    // partial_failed.
                    return Err(err);
                }
            }
        }

        // Save the combined transcript to the DB
        let mut combined_transcript = String::new();
        for (i, (url, t)) in downloaded_transcripts.iter().enumerate() {
            if urls.len() > 1 {
                if i > 0 {
                    combined_transcript.push_str("\n\n");
                }
                combined_transcript.push_str(&format!("--- Transcript for {} ---\n", url));
            }
            combined_transcript.push_str(t);
        }
        db::update_transcript(db_pool, identifier, &combined_transcript).await?;
    } else if is_hn_url {
        let hn_id = crate::utils::url_validator::validate_hn_url(&first_url).unwrap();
        let user_pasted = if summary.transcript.trim().is_empty() {
            None
        } else {
            Some(summary.transcript.as_str())
        };

        let hn = fetch_hn_content(hn_id, user_pasted, &hn_svc, app).await?;
        db::update_transcript(db_pool, identifier, &hn.text).await?;
        if let Err(e) = db::update_title(db_pool, identifier, &hn.title).await {
            tracing::debug!(identifier = identifier, error = %e, "Could not store HN title");
        }
        let transcript = hn.text;

        combined_output = run_model_pipeline(
            db_pool,
            identifier,
            app,
            &transcript,
            &summary.model,
            summary.google_search_grounding,
            summary.url_context,
            summary.include_glossary,
            &summary.output_language,
            summary.thinking_level,
        )
        .await?;
    } else {
        // Paste mode: transcript is already in DB
        let url = urls.first().cloned().unwrap_or_default();
        let process_video_result = async {
            let transcript = process_pasted_transcript(&summary.transcript)?;

            let res = run_model_pipeline(
                db_pool,
                identifier,
                app,
                &transcript,
                &summary.model,
                summary.google_search_grounding,
                summary.url_context,
                summary.include_glossary,
                &summary.output_language,
                summary.thinking_level,
            )
            .await?;

            Ok(res)
        }
        .await;

        match process_video_result {
            Ok(res) => {
                combined_output = res;
            }
            Err(err) => {
                tracing::error!(url = %url, error = %err, "Failed to process video");
                return Err(err);
            }
        }
    }

    // Step 5b, 6 & 7: Finalize database records, formatting, and generate embeddings
    finalize_and_embed(db_pool, app, identifier, &combined_output).await?;

    Ok(())
}

/// Polls the database until the row with the given identifier exists.
/// Returns the Summary once found, or ProcessError::RowNotFound after max attempts.
async fn wait_until_row_exists(
    db_pool: &SqlitePool,
    identifier: i64,
    interval: Duration,
    max_attempts: u32,
) -> Result<Summary, ProcessError> {
    for _ in 0..max_attempts {
        if let Some(summary) = db::fetch_summary(db_pool, identifier).await? {
            return Ok(summary);
        }
        sleep(interval).await;
    }
    Err(ProcessError::RowNotFound)
}

/// Finds the matching ModelOption by name from the configured options.
fn parse_model_option(
    model_name: &str,
    model_options: &[ModelOption],
) -> Result<ModelOption, ProcessError> {
    model_options
        .iter()
        .find(|m| m.name == model_name)
        .cloned()
        .ok_or_else(|| {
            ProcessError::Summary(crate::errors::SummaryError::ApiError(format!(
                "Unknown model: {}",
                model_name
            )))
        })
}

async fn mark_error(db_pool: &SqlitePool, identifier: i64, error: &ProcessError) {
    let raw = format_process_error(error);
    let code = if raw.contains("rate limited") || raw.contains("429") {
        PublicErrorCode::RateLimited
    } else if raw.contains("incomplete") {
        PublicErrorCode::IncompleteOutput
    } else if raw.contains("terminal") || raw.contains("ended without") {
        PublicErrorCode::ProviderAborted
    } else {
        PublicErrorCode::Internal
    };
    let message = user_facing_error_message(error);
    let has_partial = db::fetch_summary(db_pool, identifier)
        .await
        .ok()
        .flatten()
        .is_some_and(|s| !s.summary.trim().is_empty());
    let status = if has_partial {
        GenerationStatus::PartialFailed
    } else {
        GenerationStatus::Failed
    };
    let _ = db::transition_generation(
        db_pool,
        identifier,
        GenerationStatus::Running,
        status,
        Some((code, &message)),
        None,
        false,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_model_always_resolves_to_flash_lite() {
        assert_eq!(resolve_auto_model(), "gemini-3.5-flash-lite");
        assert_eq!(resolve_auto_model(), AUTO_MODEL);
        // The resolved model must be a registered default with a fallback chain.
        let chain = get_fallback_chain(resolve_auto_model());
        assert_eq!(chain[0], "gemini-3.5-flash-lite");
        assert!(
            crate::state::get_default_models()
                .iter()
                .any(|m| m.name == AUTO_MODEL),
            "AUTO_MODEL must be a registered default model"
        );
    }

    #[test]
    fn test_format_process_error_rate_limit() {
        let err = ProcessError::Summary(SummaryError::RateLimited);
        let formatted = format_process_error(&err);
        assert!(formatted.contains("rate limited"));
    }

    #[test]
    fn test_format_process_error_quota() {
        let err = ProcessError::Summary(SummaryError::ApiError(
            "You exceeded your current quota, please check your plan and billing details."
                .to_string(),
        ));
        let formatted = format_process_error(&err);
        assert_eq!(
            formatted,
            "You exceeded your current quota, please check your plan and billing details."
        );
    }

    #[test]
    fn test_user_facing_message_no_subtitles() {
        let err = ProcessError::Transcript(TranscriptError::NoSubtitles);
        assert_eq!(
            user_facing_error_message(&err),
            "Für dieses Video sind keine Untertitel verfügbar. Du kannst das Transkript unter ‚Erweiterte Optionen‘ manuell einfügen."
        );
    }

    #[test]
    fn test_user_facing_message_youtube_blocked() {
        let download_err = ProcessError::Transcript(TranscriptError::YtDlpFailed(
            "yt-dlp failed: Sign in to confirm you are not a bot (cmd: `uvx yt-dlp`)".to_string(),
        ));
        let expected = "YouTube blockiert derzeit den automatischen Untertitel-Abruf. Bitte füge das Transkript unter ‚Erweiterte Optionen‘ manuell ein oder versuche es später noch einmal.";
        assert_eq!(user_facing_error_message(&download_err), expected);
        // Technical command details must not leak into the user message.
        assert!(!user_facing_error_message(&download_err).contains("uvx"));

        let timeout_err = ProcessError::Transcript(TranscriptError::Timeout(120));
        assert_eq!(user_facing_error_message(&timeout_err), expected);
    }

    #[test]
    fn test_user_facing_message_model_overloaded() {
        let expected = "Das ausgewählte KI-Modell ist momentan ausgelastet. Ein automatischer Neuversuch läuft, oder du kannst ein anderes Modell auswählen.";
        assert_eq!(
            user_facing_error_message(&ProcessError::Summary(SummaryError::RateLimited)),
            expected
        );
        for raw in [
            "503 Service Unavailable",
            "ResourceExhausted: quota exceeded",
            "RESOURCE_EXHAUSTED",
            "code 429; description: Quota exceeded",
            "The model is experiencing high demand",
            "The model is overloaded",
        ] {
            let err = ProcessError::Summary(SummaryError::ApiError(raw.to_string()));
            assert_eq!(user_facing_error_message(&err), expected, "raw: {raw}");
        }
    }

    #[test]
    fn test_user_facing_message_transcript_too_short() {
        let expected = "Das Transkript ist zu kurz für eine Zusammenfassung (mindestens 30 Wörter erforderlich).";
        assert_eq!(
            user_facing_error_message(&ProcessError::TranscriptTooShort),
            expected
        );
        assert_eq!(
            user_facing_error_message(&ProcessError::Summary(SummaryError::TranscriptTooShort)),
            expected
        );
    }

    #[test]
    fn test_user_facing_message_falls_back_to_generic_german() {
        let err = ProcessError::Summary(SummaryError::ApiError(
            "provider terminal status: cancelled".to_string(),
        ));
        let message = user_facing_error_message(&err);
        assert!(message.contains("konnte nicht erstellt werden"));
        assert!(!message.contains("cancelled"));

        let err = ProcessError::RowNotFound;
        assert!(user_facing_error_message(&err).contains("konnte nicht erstellt werden"));
    }

    #[test]
    fn test_get_fallback_chain_new_models() {
        let chain_helium = get_fallback_chain("gemini-helium");
        assert_eq!(
            chain_helium,
            vec![
                "gemini-helium",
                "gemini-4-hydrogen",
                "gemini-3.8-flash",
                "gemini-3.6-flash",
                "gemini-3-flash-preview",
                "gemini-3.5-flash-lite",
                "gemini-3.1-flash-lite",
                "gemini-2.5-flash-lite",
                "hetzner-qwen-3.8-27b",
                "hetzner-qwen-3.6-35b",
            ]
        );

        let chain_hydrogen = get_fallback_chain("gemini-4-hydrogen");
        assert_eq!(
            chain_hydrogen,
            vec![
                "gemini-4-hydrogen",
                "gemini-helium",
                "gemini-3.8-flash",
                "gemini-3.6-flash",
                "gemini-3-flash-preview",
                "gemini-3.5-flash-lite",
                "gemini-3.1-flash-lite",
                "gemini-2.5-flash-lite",
                "hetzner-qwen-3.8-27b",
                "hetzner-qwen-3.6-35b",
            ]
        );

        let chain_36_flash = get_fallback_chain("gemini-3.6-flash");
        assert_eq!(chain_36_flash[0], "gemini-3.6-flash");
        assert!(chain_36_flash.contains(&"gemini-3.8-flash"));
        assert!(chain_36_flash.contains(&"gemini-3-flash-preview"));
        assert!(chain_36_flash.contains(&"gemini-3.5-flash-lite"));
        assert!(chain_36_flash.contains(&"hetzner-qwen-3.8-27b"));
        assert!(chain_36_flash.contains(&"hetzner-qwen-3.6-35b"));

        let chain_35_lite = get_fallback_chain("gemini-3.5-flash-lite");
        assert_eq!(
            chain_35_lite,
            vec![
                "gemini-3.5-flash-lite",
                "gemini-3.1-flash-lite",
                "gemini-2.5-flash-lite",
                "hetzner-qwen-3.8-27b",
                "hetzner-qwen-3.6-35b",
            ]
        );

        let chain_hetzner36 = get_fallback_chain("hetzner-qwen-3.6-35b");
        assert_eq!(chain_hetzner36[0], "hetzner-qwen-3.6-35b");
        assert!(chain_hetzner36.contains(&"hetzner-qwen-3.8-27b"));
        assert!(chain_hetzner36.contains(&"gemini-3.5-flash-lite"));
        assert!(chain_hetzner36.contains(&"gemini-3.1-flash-lite"));
    }

    #[test]
    fn test_fallback_chain_hetzner_qwen38() {
        let chain = get_fallback_chain("hetzner-qwen-3.8-27b");
        assert_eq!(chain[0], "hetzner-qwen-3.8-27b");
        assert!(chain.contains(&"hetzner-qwen-3.6-35b"));
        assert!(chain.contains(&"gemini-3.5-flash-lite"));
        assert!(chain.contains(&"gemini-2.5-flash-lite"));
    }

    #[test]
    fn test_gemini_chains_include_all_hetzner_models() {
        let hetzner_models = vec!["hetzner-qwen-3.8-27b", "hetzner-qwen-3.6-35b"];
        for gemini_model in &[
            "gemini-helium",
            "gemini-4-hydrogen",
            "gemini-3.6-flash",
            "gemini-3-flash-preview",
        ] {
            let chain = get_fallback_chain(gemini_model);
            for hetzner in &hetzner_models {
                assert!(
                    chain.contains(hetzner),
                    "Fallback chain for {} should contain {}",
                    gemini_model,
                    hetzner
                );
            }
        }
    }

    #[test]
    fn test_fallback_chains_never_escalate_to_expensive_models() {
        let models = crate::state::get_default_models();
        let price_of = |name: &str| {
            models
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("fallback chain references unknown model {name}"))
        };
        // Every registered concrete model resolves to its own chain head,
        // and no Gemma model appears in any automatic chain.
        for model in &models {
            if model.name == "auto" {
                continue;
            }
            let chain = get_fallback_chain(&model.name);
            if model.architecture == crate::state::ModelArchitecture::Gemma {
                assert_eq!(chain, vec![model.name.as_str()]);
                continue;
            }
            assert_eq!(chain[0], model.name.as_str());
            assert!(
                chain
                    .iter()
                    .all(|name| price_of(name).architecture
                        != crate::state::ModelArchitecture::Gemma),
                "chain for {} must not contain Gemma models",
                model.name
            );
            // Once the chain leaves the expensive tier it never re-enters:
            // a cheap/free model never falls back onto an expensive one.
            let mut seen_cheap = !price_of(chain[0]).is_expensive();
            for name in chain.iter().skip(1) {
                let expensive = price_of(name).is_expensive();
                assert!(
                    !(seen_cheap && expensive),
                    "chain for {} escalates from a cheap model to expensive {}",
                    model.name,
                    name
                );
                seen_cheap = seen_cheap || !expensive;
            }
        }
    }

    #[test]
    fn test_user_facing_message_tpm_limit() {
        let err = ProcessError::Summary(SummaryError::TpmLimitExceeded {
            model: "gemma-4-31b-it".to_string(),
            estimated: 25_000,
            limit: 16_000,
        });
        let message = user_facing_error_message(&err);
        assert!(message.contains("Minuten-Limit"));
        assert!(message.contains("gemma-4-31b-it"));
        assert!(!message.contains("tokens/minute"));
    }

    #[test]
    fn test_process_pasted_transcript_bounds() {
        let text_short = "hello world ";
        assert!(matches!(
            process_pasted_transcript(text_short),
            Err(ProcessError::TranscriptTooShort)
        ));

        let words_valid = "word ".repeat(50);
        let res = process_pasted_transcript(&words_valid);
        assert!(res.is_ok());
        assert_eq!(res.unwrap(), words_valid);

        let words_too_long = "word ".repeat(280_001);
        assert!(matches!(
            process_pasted_transcript(&words_too_long),
            Err(ProcessError::TranscriptTooLong(280001))
        ));
    }

    #[test]
    fn test_is_summary_rate_limited_variations() {
        assert!(is_summary_rate_limited(&SummaryError::RateLimited));
        assert!(is_summary_rate_limited(&SummaryError::ApiError(
            "RESOURCE_EXHAUSTED".into()
        )));
        assert!(is_summary_rate_limited(&SummaryError::ApiError(
            "code 429; description: Quota exceeded".into()
        )));
        assert!(!is_summary_rate_limited(&SummaryError::TranscriptTooShort));
    }

    #[test]
    fn fallback_to_unsupported_model_downgrades_named_thinking_level() {
        use crate::models::ThinkingPreference;

        assert!(fallback_downgrades_thinking_level(
            "gemini-3.8-flash",
            "gemini-2.5-flash-lite",
            ThinkingPreference::High
        ));
        // xhigh on hydrogen clamps to high on Gemini 3.x: still a downgrade.
        assert!(fallback_downgrades_thinking_level(
            "gemini-4-hydrogen",
            "gemini-3.6-flash",
            ThinkingPreference::XHigh
        ));
        // Helium and Hydrogen both carry xhigh natively: no downgrade.
        assert!(!fallback_downgrades_thinking_level(
            "gemini-helium",
            "gemini-4-hydrogen",
            ThinkingPreference::XHigh
        ));
        // Helium xhigh clamps to high on Gemini 3.x: a downgrade.
        assert!(fallback_downgrades_thinking_level(
            "gemini-helium",
            "gemini-3.6-flash",
            ThinkingPreference::XHigh
        ));
        assert!(!fallback_downgrades_thinking_level(
            "gemini-3.8-flash",
            "gemini-3.6-flash",
            ThinkingPreference::High
        ));
        assert!(!fallback_downgrades_thinking_level(
            "gemini-3.8-flash",
            "gemini-2.5-flash-lite",
            ThinkingPreference::Auto
        ));
    }
}

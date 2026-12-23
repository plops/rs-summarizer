use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::str::FromStr;

/// Initialize the SQLite connection pool with WAL mode and run migrations.
pub async fn init_db(database_url: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    // Run migrations
    sqlx::migrate!("./migrations").run(&pool).await?;

    Ok(pool)
}

use crate::generation::{GenerationStatus, PublicErrorCode};
use crate::models::{EntryDetail, EntryRow, RatingStats, SubmitForm, Summary};

/// Explicit read projection for `Summary` rows.
///
/// Legacy production rows predate several `NOT NULL` constraints and contain
/// NULLs (missing summaries, costs, flags). `COALESCE` keeps those rows
/// readable instead of failing the whole query with a decode error.
const SUMMARY_COLUMNS: &str = "identifier, \
    COALESCE(model, '') AS model, \
    COALESCE(transcript, '') AS transcript, \
    COALESCE(host, '') AS host, \
    COALESCE(original_source_link, '') AS original_source_link, \
    COALESCE(include_comments, 0) AS include_comments, \
    COALESCE(include_timestamps, 0) AS include_timestamps, \
    COALESCE(include_glossary, 0) AS include_glossary, \
    COALESCE(output_language, '') AS output_language, \
    COALESCE(summary, '') AS summary, \
    COALESCE(summary_done, 0) AS summary_done, \
    generation_status, generation_attempt, generation_epoch, \
    generation_started_at, generation_updated_at, next_retry_at, \
    generation_error_code, generation_error_message, provider_interaction_id, \
    COALESCE(summary_input_tokens, 0) AS summary_input_tokens, \
    COALESCE(summary_output_tokens, 0) AS summary_output_tokens, \
    COALESCE(summary_timestamp_start, '') AS summary_timestamp_start, \
    COALESCE(summary_timestamp_end, '') AS summary_timestamp_end, \
    COALESCE(timestamps, '') AS timestamps, \
    COALESCE(timestamps_done, 0) AS timestamps_done, \
    COALESCE(timestamps_input_tokens, 0) AS timestamps_input_tokens, \
    COALESCE(timestamps_output_tokens, 0) AS timestamps_output_tokens, \
    COALESCE(timestamps_timestamp_start, '') AS timestamps_timestamp_start, \
    COALESCE(timestamps_timestamp_end, '') AS timestamps_timestamp_end, \
    COALESCE(timestamped_summary_in_youtube_format, '') AS timestamped_summary_in_youtube_format, \
    COALESCE(cost, 0.0) AS cost, \
    embedding, \
    COALESCE(embedding_model, '') AS embedding_model, \
    full_embedding, \
    google_search_grounding, url_context, thinking, thinking_tokens, \
    thinking_level, rs_summarizer_version";
/// Appended to [`SUMMARY_COLUMNS`] when the connected database already has
/// the `title` column (migration 010).
const SUMMARY_COLUMNS_TITLE: &str = ", COALESCE(title, '') AS title";

/// Whether the connected database already has the `title` column.
///
/// Read-only copies of older production databases (e.g. the 2 GB
/// `summaries.db` fixture, which cannot be migrated in place for tests)
/// lack it; those keep rendering with an empty title instead of failing
/// the whole query with "no such column".
async fn has_title_column(db: &SqlitePool) -> bool {
    sqlx::query_scalar::<_, String>(
        "SELECT name FROM pragma_table_info('summaries') WHERE name = 'title'",
    )
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Insert a new summary row and return the new identifier.
pub async fn insert_new_summary(
    db: &SqlitePool,
    form: &SubmitForm,
    host: &str,
    timestamp_start: &str,
    rs_summarizer_version: &str,
) -> Result<i64, sqlx::Error> {
    let transcript = form.transcript.as_deref().unwrap_or("");
    let lang = if form.output_language.is_empty() {
        "en"
    } else {
        &form.output_language
    };

    let result = sqlx::query(
        "INSERT INTO summaries (model, original_source_link, transcript, host, summary_timestamp_start, google_search_grounding, url_context, include_glossary, output_language, thinking_level, rs_summarizer_version) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    )
    .bind(&form.model)
    .bind(&form.original_source_link)
    .bind(transcript)
    .bind(host)
    .bind(timestamp_start)
    .bind(form.google_search_grounding)
    .bind(form.url_context)
    .bind(form.include_glossary)
    .bind(lang)
    .bind(form.thinking_level)
    .bind(rs_summarizer_version)
    .execute(db)
    .await?;

    Ok(result.last_insert_rowid())
}

/// Fetch a summary by its identifier.
pub async fn fetch_summary(
    db: &SqlitePool,
    identifier: i64,
) -> Result<Option<Summary>, sqlx::Error> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT ");
    builder.push(SUMMARY_COLUMNS);
    if has_title_column(db).await {
        builder.push(SUMMARY_COLUMNS_TITLE);
    }
    builder.push(" FROM summaries WHERE identifier = ");
    builder.push_bind(identifier);
    let row = builder
        .build_query_as::<Summary>()
        .fetch_optional(db)
        .await?;

    Ok(row)
}

/// Update the transcript field for a summary.
pub async fn update_transcript(
    db: &SqlitePool,
    identifier: i64,
    transcript: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET transcript = ? WHERE identifier = ?")
        .bind(transcript)
        .bind(identifier)
        .execute(db)
        .await?;

    Ok(())
}

/// Append a chunk to the summary field (for streaming).
pub async fn update_summary_chunk(
    db: &SqlitePool,
    identifier: i64,
    chunk: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET summary = summary || ? WHERE identifier = ?")
        .bind(chunk)
        .bind(identifier)
        .execute(db)
        .await?;

    Ok(())
}

/// Append only if the caller still owns this generation epoch. This prevents a
/// late stream from a cancelled attempt corrupting a retry's body.
pub async fn append_summary_chunk_for_epoch(
    db: &SqlitePool,
    identifier: i64,
    epoch: i64,
    chunk: &str,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query("UPDATE summaries SET summary = summary || ?, generation_updated_at = ? WHERE identifier = ? AND generation_epoch = ? AND generation_status = 'running'")
        .bind(chunk).bind(chrono::Utc::now().to_rfc3339()).bind(identifier).bind(epoch).execute(db).await?.rows_affected() == 1)
}

/// Atomically transition a row, optionally beginning a fresh display epoch.
pub async fn transition_generation(
    db: &SqlitePool,
    identifier: i64,
    expected: GenerationStatus,
    next: GenerationStatus,
    error: Option<(PublicErrorCode, &str)>,
    next_retry_at: Option<&str>,
    fresh_epoch: bool,
) -> Result<bool, sqlx::Error> {
    debug_assert!(expected.can_transition_to(next));
    let now = chrono::Utc::now().to_rfc3339();
    let result = sqlx::query("UPDATE summaries SET generation_status = ?, generation_updated_at = ?, generation_started_at = CASE WHEN ? THEN ? ELSE generation_started_at END, generation_epoch = generation_epoch + CASE WHEN ? THEN 1 ELSE 0 END, generation_attempt = generation_attempt + CASE WHEN ? THEN 1 ELSE 0 END, summary = CASE WHEN ? THEN '' ELSE summary END, summary_done = CASE WHEN ? IN ('succeeded','failed','partial_failed') THEN 1 ELSE 0 END, generation_error_code = COALESCE(?, ''), generation_error_message = COALESCE(?, ''), next_retry_at = COALESCE(?, '') WHERE identifier = ? AND generation_status = ?")
        .bind(next.as_str()).bind(&now).bind(fresh_epoch).bind(&now).bind(fresh_epoch).bind(fresh_epoch).bind(fresh_epoch).bind(next.as_str()).bind(error.map(|e| e.0.as_str())).bind(error.map(|e| e.1)).bind(next_retry_at).bind(identifier).bind(expected.as_str()).execute(db).await?;
    Ok(result.rows_affected() == 1)
}

pub async fn retry_generation(db: &SqlitePool, identifier: i64) -> Result<bool, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339();
    Ok(sqlx::query("UPDATE summaries SET generation_status='queued', generation_epoch=generation_epoch+1, generation_attempt=generation_attempt+1, generation_updated_at=?, generation_started_at='', next_retry_at='', generation_error_code='', generation_error_message='', summary='', summary_done=0 WHERE identifier=? AND generation_status IN ('failed','partial_failed')")
        .bind(now).bind(identifier).execute(db).await?.rows_affected() == 1)
}

pub async fn recover_stale_generations(
    db: &SqlitePool,
    stale_before: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("UPDATE summaries SET generation_status='queued', generation_updated_at=?, generation_error_code='network_interrupted', generation_error_message='A previous generation was interrupted and will be retried.' WHERE (generation_status='running' AND generation_updated_at < ?) OR generation_status='retry_wait'")
        .bind(chrono::Utc::now().to_rfc3339()).bind(stale_before).execute(db).await?.rows_affected())
}

pub async fn fetch_queued_generations(db: &SqlitePool) -> Result<Vec<i64>, sqlx::Error> {
    // New submissions spawn their own worker. At startup, only resume rows
    // explicitly produced by stale/retry recovery; never replay an entire
    // historical queued backlog after a schema rollout.
    sqlx::query_scalar("SELECT identifier FROM summaries WHERE generation_status = 'queued' AND generation_error_code = 'network_interrupted'")
        .fetch_all(db)
        .await
}

/// Overwrite the summary field completely (e.g. for errors).
pub async fn update_summary_full(
    db: &SqlitePool,
    identifier: i64,
    summary: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET summary = ? WHERE identifier = ?")
        .bind(summary)
        .bind(identifier)
        .execute(db)
        .await?;

    Ok(())
}

/// Update the model field for a summary.
pub async fn update_model(
    db: &SqlitePool,
    identifier: i64,
    model: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET model = ? WHERE identifier = ?")
        .bind(model)
        .bind(identifier)
        .execute(db)
        .await?;

    Ok(())
}

/// Mark summary as done with token counts, cost, and end timestamp.
#[allow(clippy::too_many_arguments)]
pub async fn mark_summary_done(
    db: &SqlitePool,
    identifier: i64,
    input_tokens: i64,
    output_tokens: i64,
    thinking_tokens: i64,
    thinking: &str,
    cost: f64,
    timestamp_end: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE summaries SET summary_done = 1, generation_status = 'succeeded', generation_error_code = '', generation_error_message = '', summary_input_tokens = ?, summary_output_tokens = ?, \
         thinking_tokens = ?, thinking = ?, cost = ?, summary_timestamp_end = ? WHERE identifier = ?"
    )
    .bind(input_tokens)
    .bind(output_tokens)
    .bind(thinking_tokens)
    .bind(thinking)
    .bind(cost)
    .bind(timestamp_end)
    .bind(identifier)
    .execute(db)
    .await?;

    Ok(())
}

/// Mark timestamps as done and store the YouTube-formatted summary.
pub async fn mark_timestamps_done(
    db: &SqlitePool,
    identifier: i64,
    youtube_format: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE summaries SET timestamps_done = 1, timestamped_summary_in_youtube_format = ? \
         WHERE identifier = ?",
    )
    .bind(youtube_format)
    .bind(identifier)
    .execute(db)
    .await?;

    Ok(())
}

/// Store embedding blob for a summary.
pub async fn store_embedding(
    db: &SqlitePool,
    identifier: i64,
    embedding: &[u8],
    embedding_model: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET embedding = ?, embedding_model = ? WHERE identifier = ?")
        .bind(embedding)
        .bind(embedding_model)
        .bind(identifier)
        .execute(db)
        .await?;

    Ok(())
}

/// Fetch all embeddings (identifier + blob) for similarity search.
pub async fn fetch_all_embeddings(db: &SqlitePool) -> Result<Vec<(i64, Vec<u8>)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, Vec<u8>)>(
        "SELECT identifier, embedding FROM summaries WHERE embedding IS NOT NULL",
    )
    .fetch_all(db)
    .await?;

    Ok(rows)
}

/// Fetch a page of summaries for browsing (ordered by id DESC).
pub async fn fetch_browse_page(
    db: &SqlitePool,
    page: u32,
    page_size: u32,
) -> Result<Vec<Summary>, sqlx::Error> {
    let offset = page * page_size;

    let mut builder = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT ");
    builder.push(SUMMARY_COLUMNS);
    if has_title_column(db).await {
        builder.push(SUMMARY_COLUMNS_TITLE);
    }
    builder.push(" FROM summaries ORDER BY identifier DESC LIMIT ");
    builder.push_bind(page_size);
    builder.push(" OFFSET ");
    builder.push_bind(offset);
    let rows = builder.build_query_as::<Summary>().fetch_all(db).await?;

    Ok(rows)
}

/// Set the title of a single summary row.
pub async fn update_title(
    db: &SqlitePool,
    identifier: i64,
    title: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE summaries SET title = ? WHERE identifier = ?")
        .bind(title)
        .bind(identifier)
        .execute(db)
        .await?;
    Ok(())
}

/// Set the title for every row sharing the same source URL.
///
/// Duplicate URLs are titled once and fanned out here, so the backfill
/// worker only ever fetches one title per distinct URL.
pub async fn update_title_for_url(
    db: &SqlitePool,
    url: &str,
    title: &str,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("UPDATE summaries SET title = ? WHERE original_source_link = ? AND title = ''")
            .bind(title)
            .bind(url)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Distinct source URLs that still lack a title, oldest rows first.
///
/// Each duplicate URL appears only once; rows without a URL (pasted
/// transcripts) are skipped. URLs recorded in `title_backfill_failures`
/// (migration 012) stay hidden until their quadratic backoff window
/// (`failures^2` days, capped at 30) has passed, so permanently failing
/// URLs cannot burn the daily budget or bot-reputation every day.
pub async fn fetch_untitled_urls(db: &SqlitePool, limit: u32) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT s.original_source_link FROM summaries s \
         LEFT JOIN title_backfill_failures f ON f.url = s.original_source_link \
         WHERE s.title = '' AND s.original_source_link != '' \
           AND (f.url IS NULL \
                OR (julianday('now') - julianday(f.last_failure_day)) \
                   >= min(f.failures * f.failures, 30)) \
         GROUP BY s.original_source_link ORDER BY MIN(s.identifier) LIMIT ?",
    )
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Backoff delay in whole days after `failures` consecutive title fetch
/// failures: quadratic growth (1, 4, 9, ... days), capped at 30 days.
/// Mirrors the `min(failures * failures, 30)` window in
/// [`fetch_untitled_urls`].
pub fn title_backoff_days(failures: u32) -> i64 {
    const MAX_DAYS: i64 = 30;
    (failures as i64)
        .saturating_mul(failures as i64)
        .min(MAX_DAYS)
}

/// Record one failed title fetch for `url`: bumps the consecutive-failure
/// counter and stamps today (UTC). Best-effort persistence like
/// [`record_model_daily_usage`]: the worker flow stays authoritative.
pub async fn record_title_failure(db: &SqlitePool, url: &str) {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let _ = sqlx::query(
        "INSERT INTO title_backfill_failures (url, failures, last_failure_day) \
         VALUES (?, 1, ?) \
         ON CONFLICT(url) DO UPDATE SET failures = failures + 1, \
         last_failure_day = excluded.last_failure_day",
    )
    .bind(url)
    .bind(&today)
    .execute(db)
    .await;
}

/// Clear the failure record after a title was stored for `url`.
pub async fn clear_title_failures(db: &SqlitePool, url: &str) {
    let _ = sqlx::query("DELETE FROM title_backfill_failures WHERE url = ?")
        .bind(url)
        .execute(db)
        .await;
}

/// How many title fetches remain for `source` ("youtube"/"hackernews") today.
///
/// Budgets live in `title_fetch_budget` keyed by UTC day, so a restart does
/// not reset (and cannot double-spend) the daily allowance.
pub async fn title_budget_remaining(
    db: &SqlitePool,
    source: &str,
    daily_allowance: u32,
) -> Result<u32, sqlx::Error> {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let used: Option<i64> =
        sqlx::query_scalar("SELECT count FROM title_fetch_budget WHERE day = ? AND source = ?")
            .bind(&today)
            .bind(source)
            .fetch_optional(db)
            .await?;
    Ok(daily_allowance.saturating_sub(used.unwrap_or(0) as u32))
}

/// Record one spent title fetch for `source` today.
pub async fn title_budget_consume(db: &SqlitePool, source: &str) -> Result<(), sqlx::Error> {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    sqlx::query(
        "INSERT INTO title_fetch_budget (day, source, count) VALUES (?, ?, 1) \
         ON CONFLICT(day, source) DO UPDATE SET count = count + 1",
    )
    .bind(&today)
    .bind(source)
    .execute(db)
    .await?;
    Ok(())
}

/// Today's per-model request counts from the persistent RPD table
/// (`model_daily_usage`, created by migration 011). Missing table or rows
/// (e.g. a database that predates the migration) yield empty counts.
pub async fn load_model_daily_usage(db: &SqlitePool, day: &str) -> HashMap<String, u32> {
    sqlx::query_as::<_, (String, i64)>("SELECT model, count FROM model_daily_usage WHERE day = ?")
        .bind(day)
        .fetch_all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(model, count)| (model, count.max(0) as u32))
        .collect()
}

/// Write-through one spent request for `model` today. Failures are
/// swallowed: the in-memory counter stays authoritative and persistence is
/// best-effort (e.g. when the table is missing on a legacy database).
pub async fn record_model_daily_usage(db: &SqlitePool, day: &str, model: &str) {
    let _ = sqlx::query(
        "INSERT INTO model_daily_usage (day, model, count) VALUES (?, ?, 1) \
         ON CONFLICT(day, model) DO UPDATE SET count = count + 1",
    )
    .bind(day)
    .bind(model)
    .execute(db)
    .await;
}

/// Fetch a page of lightweight overview rows for the all-entries browser.
///
/// The projection intentionally omits `transcript`, `summary`, and embedding
/// blobs so paging through ~20k rows stays cheap. Ordered by id DESC like
/// [`fetch_browse_page`].
pub async fn fetch_entries_page(
    db: &SqlitePool,
    page: u32,
    page_size: u32,
) -> Result<Vec<EntryRow>, sqlx::Error> {
    let offset = page.saturating_mul(page_size);
    let mut builder = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT identifier, \
         COALESCE(model, '') AS model, \
         COALESCE(original_source_link, '') AS original_source_link, \
         COALESCE(summary_timestamp_start, '') AS summary_timestamp_start, \
         COALESCE(cost, 0.0) AS cost",
    );
    if has_title_column(db).await {
        builder.push(", COALESCE(title, '') AS title");
    }
    builder.push(" FROM summaries ORDER BY identifier DESC LIMIT ");
    builder.push_bind(page_size);
    builder.push(" OFFSET ");
    builder.push_bind(offset);
    builder.build_query_as::<EntryRow>().fetch_all(db).await
}

/// Fetch the detail payload for one entry without ever loading `transcript`
/// or embeddings, so the Volltext cannot leak to the browser client.
pub async fn fetch_entry_detail(
    db: &SqlitePool,
    identifier: i64,
) -> Result<Option<EntryDetail>, sqlx::Error> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT identifier, \
         COALESCE(model, '') AS model, \
         COALESCE(original_source_link, '') AS original_source_link, \
         COALESCE(summary, '') AS summary, \
         COALESCE(timestamped_summary_in_youtube_format, '') AS timestamped_summary_in_youtube_format, \
         COALESCE(cost, 0.0) AS cost, \
         COALESCE(summary_timestamp_start, '') AS summary_timestamp_start, \
         COALESCE(rs_summarizer_version, '') AS rs_summarizer_version",
    );
    if has_title_column(db).await {
        builder.push(", COALESCE(title, '') AS title");
    }
    builder.push(" FROM summaries WHERE identifier = ");
    builder.push_bind(identifier);
    builder
        .build_query_as::<EntryDetail>()
        .fetch_optional(db)
        .await
}

/// Upsert a summary rating from a client IP address.
pub async fn upsert_rating(
    db: &SqlitePool,
    summary_id: i64,
    client_ip: &str,
    summary_rating: Option<i32>,
    content_rating: Option<i32>,
) -> Result<(), sqlx::Error> {
    if let Some(r) = summary_rating
        && !(1..=5).contains(&r)
    {
        return Err(sqlx::Error::Protocol(
            "summary_rating must be between 1 and 5".into(),
        ));
    }
    if let Some(r) = content_rating
        && !(1..=5).contains(&r)
    {
        return Err(sqlx::Error::Protocol(
            "content_rating must be between 1 and 5".into(),
        ));
    }

    sqlx::query(
        "INSERT INTO summary_ratings (summary_id, client_ip, summary_rating, content_rating, created_at, updated_at) \
         VALUES (?, ?, ?, ?, datetime('now'), datetime('now')) \
         ON CONFLICT(summary_id, client_ip) DO UPDATE SET \
         summary_rating = COALESCE(excluded.summary_rating, summary_ratings.summary_rating), \
         content_rating = COALESCE(excluded.content_rating, summary_ratings.content_rating), \
         updated_at = datetime('now')"
    )
    .bind(summary_id)
    .bind(client_ip)
    .bind(summary_rating)
    .bind(content_rating)
    .execute(db)
    .await?;

    Ok(())
}

/// Fetch rating statistics (averages, counts, and user's rating) for a summary.
pub async fn fetch_rating_stats(
    db: &SqlitePool,
    summary_id: i64,
    client_ip: Option<&str>,
) -> Result<RatingStats, sqlx::Error> {
    let row = sqlx::query(
        "SELECT \
         COALESCE(AVG(summary_rating), 0.0) AS avg_summary_rating, \
         COUNT(summary_rating) AS count_summary_rating, \
         COALESCE(AVG(content_rating), 0.0) AS avg_content_rating, \
         COUNT(content_rating) AS count_content_rating \
         FROM summary_ratings WHERE summary_id = ?",
    )
    .bind(summary_id)
    .fetch_one(db)
    .await?;

    let avg_summary_rating: f64 = row.get("avg_summary_rating");
    let count_summary_rating: i64 = row.get("count_summary_rating");
    let avg_content_rating: f64 = row.get("avg_content_rating");
    let count_content_rating: i64 = row.get("count_content_rating");

    let (user_summary_rating, user_content_rating) = if let Some(ip) = client_ip {
        if let Some(user_row) = sqlx::query(
            "SELECT summary_rating, content_rating FROM summary_ratings WHERE summary_id = ? AND client_ip = ?"
        )
        .bind(summary_id)
        .bind(ip)
        .fetch_optional(db)
        .await? {
            (user_row.get("summary_rating"), user_row.get("content_rating"))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    Ok(RatingStats {
        avg_summary_rating,
        count_summary_rating,
        avg_content_rating,
        count_content_rating,
        user_summary_rating,
        user_content_rating,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn create_in_memory_db() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn test_rating_upsert_and_stats() {
        let pool = create_in_memory_db().await;

        let form = SubmitForm {
            original_source_link: "https://youtube.com/watch?v=test".to_string(),
            transcript: Some("test transcript".to_string()),
            model: "gemini-3.6-flash".to_string(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".to_string(),
            thinking_level: Default::default(),
        };
        let summary_id = insert_new_summary(
            &pool,
            &form,
            "127.0.0.1",
            "2026-01-01T00:00:00Z",
            "test-version",
        )
        .await
        .unwrap();

        // Initial stats should be empty
        let initial_stats = fetch_rating_stats(&pool, summary_id, Some("192.168.1.1"))
            .await
            .unwrap();
        assert_eq!(initial_stats.count_summary_rating, 0);
        assert_eq!(initial_stats.count_content_rating, 0);
        assert_eq!(initial_stats.user_summary_rating, None);

        // Add first rating from IP 1
        upsert_rating(&pool, summary_id, "192.168.1.1", Some(5), Some(4))
            .await
            .unwrap();

        let stats_ip1 = fetch_rating_stats(&pool, summary_id, Some("192.168.1.1"))
            .await
            .unwrap();
        assert_eq!(stats_ip1.count_summary_rating, 1);
        assert_eq!(stats_ip1.count_content_rating, 1);
        assert!((stats_ip1.avg_summary_rating - 5.0).abs() < 1e-6);
        assert!((stats_ip1.avg_content_rating - 4.0).abs() < 1e-6);
        assert_eq!(stats_ip1.user_summary_rating, Some(5));
        assert_eq!(stats_ip1.user_content_rating, Some(4));

        // Add rating from IP 2
        upsert_rating(&pool, summary_id, "192.168.1.2", Some(3), Some(2))
            .await
            .unwrap();

        let stats_ip2 = fetch_rating_stats(&pool, summary_id, Some("192.168.1.2"))
            .await
            .unwrap();
        assert_eq!(stats_ip2.count_summary_rating, 2);
        assert_eq!(stats_ip2.count_content_rating, 2);
        assert!((stats_ip2.avg_summary_rating - 4.0).abs() < 1e-6); // (5+3)/2 = 4.0
        assert!((stats_ip2.avg_content_rating - 3.0).abs() < 1e-6); // (4+2)/2 = 3.0
        assert_eq!(stats_ip2.user_summary_rating, Some(3));

        // Upsert IP 1 to change rating
        upsert_rating(&pool, summary_id, "192.168.1.1", Some(1), None)
            .await
            .unwrap();

        let stats_ip1_updated = fetch_rating_stats(&pool, summary_id, Some("192.168.1.1"))
            .await
            .unwrap();
        assert_eq!(stats_ip1_updated.count_summary_rating, 2);
        assert_eq!(stats_ip1_updated.user_summary_rating, Some(1));
        // Content rating for IP 1 remains 4 due to COALESCE
        assert_eq!(stats_ip1_updated.user_content_rating, Some(4));
    }

    #[tokio::test]
    async fn test_rating_range_validation() {
        let pool = create_in_memory_db().await;

        let err0 = upsert_rating(&pool, 1, "127.0.0.1", Some(0), Some(3)).await;
        assert!(err0.is_err());

        let err6 = upsert_rating(&pool, 1, "127.0.0.1", Some(4), Some(6)).await;
        assert!(err6.is_err());
    }

    #[tokio::test]
    async fn thinking_level_defaults_is_constrained_and_round_trips() {
        let pool = create_in_memory_db().await;
        let default_identifier = sqlx::query("INSERT INTO summaries (model) VALUES (?)")
            .bind("gemini-3.8-flash")
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let default: String =
            sqlx::query_scalar("SELECT thinking_level FROM summaries WHERE identifier = ?")
                .bind(default_identifier)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(default, "high");

        let invalid = sqlx::query("INSERT INTO summaries (model, thinking_level) VALUES (?, ?)")
            .bind("gemini-3.8-flash")
            .bind("maximum")
            .execute(&pool)
            .await;
        assert!(invalid.is_err());

        for preference in crate::models::ThinkingPreference::ALL {
            let form = SubmitForm {
                original_source_link: format!("https://example.com/{preference}"),
                transcript: None,
                model: "gemini-3.8-flash".to_string(),
                google_search_grounding: false,
                url_context: false,
                include_glossary: false,
                output_language: "en".to_string(),
                thinking_level: preference,
            };
            let identifier =
                insert_new_summary(&pool, &form, "test", "2026-01-01T00:00:00Z", "test-version")
                    .await
                    .unwrap();
            assert_eq!(
                fetch_summary(&pool, identifier)
                    .await
                    .unwrap()
                    .unwrap()
                    .thinking_level,
                preference
            );
        }
    }

    #[tokio::test]
    async fn thinking_level_migration_upgrades_a_legacy_schema() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE summaries (identifier INTEGER PRIMARY KEY, model TEXT NOT NULL DEFAULT '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO summaries (model) VALUES ('gemini-3.7-flash')")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../migrations/006_add_thinking_level.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let level: String = sqlx::query_scalar("SELECT thinking_level FROM summaries")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(level, "high");
    }

    #[tokio::test]
    async fn summary_version_round_trips_and_retry_does_not_overwrite_it() {
        let pool = create_in_memory_db().await;
        let form = SubmitForm {
            original_source_link: "https://example.com/version".into(),
            transcript: None,
            model: "gemini-3.8-flash".into(),
            google_search_grounding: false,
            url_context: false,
            include_glossary: false,
            output_language: "en".into(),
            thinking_level: Default::default(),
        };
        let identifier = insert_new_summary(&pool, &form, "test", "2026-09-04T00:00:00Z", "1.7.6")
            .await
            .unwrap();
        assert_eq!(
            fetch_summary(&pool, identifier)
                .await
                .unwrap()
                .unwrap()
                .rs_summarizer_version,
            "1.7.6"
        );

        sqlx::query("UPDATE summaries SET generation_status = 'failed' WHERE identifier = ?")
            .bind(identifier)
            .execute(&pool)
            .await
            .unwrap();
        assert!(retry_generation(&pool, identifier).await.unwrap());
        assert_eq!(
            fetch_summary(&pool, identifier)
                .await
                .unwrap()
                .unwrap()
                .rs_summarizer_version,
            "1.7.6"
        );
    }

    #[tokio::test]
    async fn version_migration_leaves_real_legacy_rows_unknown() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        for migration in [
            include_str!("../migrations/001_initial.sql"),
            include_str!("../migrations/002_add_grounding_and_url_context.sql"),
            include_str!("../migrations/003_add_dedup_time_index.sql"),
            include_str!("../migrations/004_add_ratings.sql"),
            include_str!("../migrations/005_add_glossary_and_language_options.sql"),
            include_str!("../migrations/006_add_thinking_level.sql"),
            include_str!("../migrations/007_add_generation_lifecycle.sql"),
            include_str!("../migrations/008_quarantine_legacy_queued_generations.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO summaries (model) VALUES ('legacy')")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!(
            "../migrations/009_add_rs_summarizer_version.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let version: String = sqlx::query_scalar("SELECT rs_summarizer_version FROM summaries")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(version.is_empty());
    }

    #[tokio::test]
    async fn generation_lifecycle_backfills_and_epoch_guards_chunks() {
        let pool = create_in_memory_db().await;
        let queued_id = sqlx::query("INSERT INTO summaries (model) VALUES ('m')")
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
        assert_eq!(
            fetch_summary(&pool, queued_id)
                .await
                .unwrap()
                .unwrap()
                .generation_status,
            "queued"
        );
        assert!(
            transition_generation(
                &pool,
                queued_id,
                GenerationStatus::Queued,
                GenerationStatus::Running,
                None,
                None,
                true
            )
            .await
            .unwrap()
        );
        let row = fetch_summary(&pool, queued_id).await.unwrap().unwrap();
        assert!(
            append_summary_chunk_for_epoch(&pool, queued_id, row.generation_epoch, "first")
                .await
                .unwrap()
        );
        assert!(
            !append_summary_chunk_for_epoch(&pool, queued_id, row.generation_epoch + 1, "late")
                .await
                .unwrap()
        );
        assert!(
            transition_generation(
                &pool,
                queued_id,
                GenerationStatus::Running,
                GenerationStatus::PartialFailed,
                Some((PublicErrorCode::ProviderAborted, "stopped")),
                None,
                false
            )
            .await
            .unwrap()
        );
        assert!(retry_generation(&pool, queued_id).await.unwrap());
        let retried = fetch_summary(&pool, queued_id).await.unwrap().unwrap();
        assert_eq!(retried.generation_status, "queued");
        assert!(retried.summary.is_empty());

        sqlx::query("UPDATE summaries SET generation_status='retry_wait', next_retry_at='2099-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            recover_stale_generations(&pool, "2000-01-01T00:00:00Z")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            fetch_summary(&pool, queued_id)
                .await
                .unwrap()
                .unwrap()
                .generation_status,
            "queued"
        );

        // Apply the additive migration to an actual pre-007 fixture.
        let legacy = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/001_initial.sql"))
            .execute(&legacy)
            .await
            .unwrap();
        sqlx::query("INSERT INTO summaries (model, summary_done) VALUES ('old', 1)")
            .execute(&legacy)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../migrations/007_add_generation_lifecycle.sql"
        ))
        .execute(&legacy)
        .await
        .unwrap();
        let backfilled: String = sqlx::query_scalar("SELECT generation_status FROM summaries")
            .fetch_one(&legacy)
            .await
            .unwrap();
        assert_eq!(backfilled, "succeeded");
    }

    #[tokio::test]
    async fn legacy_queued_rows_are_not_replayed_on_startup() {
        let pool = create_in_memory_db().await;
        let legacy = sqlx::query("INSERT INTO summaries (model) VALUES ('legacy')")
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::raw_sql(include_str!(
            "../migrations/008_quarantine_legacy_queued_generations.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let row = fetch_summary(&pool, legacy).await.unwrap().unwrap();
        assert_eq!(row.generation_status, "failed");
        assert!(row.summary_done);
        assert!(row.generation_error_message.contains("not resumed"));

        let recovered = sqlx::query("INSERT INTO summaries (model, generation_status, generation_error_code) VALUES ('recovered', 'queued', 'network_interrupted')")
            .execute(&pool).await.unwrap().last_insert_rowid();
        assert_eq!(
            fetch_queued_generations(&pool).await.unwrap(),
            vec![recovered]
        );
    }

    /// Legacy production rows predate several `NOT NULL` constraints: old
    /// columns are nullable and contain NULL summaries, costs and flags.
    /// Reads must decode those rows with defaults instead of failing.
    #[tokio::test]
    async fn legacy_nullable_rows_decode_with_defaults() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE summaries (\
                identifier INTEGER PRIMARY KEY, model TEXT, transcript TEXT, host TEXT, \
                original_source_link TEXT, include_comments INTEGER, include_timestamps INTEGER, \
                include_glossary INTEGER, output_language TEXT, summary TEXT, summary_done INTEGER, \
                generation_status TEXT, generation_attempt INTEGER, generation_epoch INTEGER, \
                generation_started_at TEXT, generation_updated_at TEXT, next_retry_at TEXT, \
                generation_error_code TEXT, generation_error_message TEXT, \
                provider_interaction_id TEXT, summary_input_tokens INTEGER, \
                summary_output_tokens INTEGER, summary_timestamp_start TEXT, \
                summary_timestamp_end TEXT, timestamps TEXT, timestamps_done INTEGER, \
                timestamps_input_tokens INTEGER, timestamps_output_tokens INTEGER, \
                timestamps_timestamp_start TEXT, timestamps_timestamp_end TEXT, \
                timestamped_summary_in_youtube_format TEXT, cost FLOAT, embedding BLOB, \
                embedding_model TEXT, full_embedding BLOB, google_search_grounding BOOLEAN, \
                url_context BOOLEAN, thinking TEXT, thinking_tokens INTEGER, thinking_level TEXT, \
                rs_summarizer_version TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Failed legacy row: every pre-007 column is NULL, lifecycle columns set.
        sqlx::query(
            "INSERT INTO summaries (identifier, model, generation_status, generation_attempt, \
                generation_epoch, generation_started_at, generation_updated_at, next_retry_at, \
                generation_error_code, generation_error_message, provider_interaction_id, \
                google_search_grounding, url_context, thinking, thinking_tokens, \
                thinking_level, rs_summarizer_version) \
             VALUES (1, 'legacy-model', 'failed', 0, 0, '', '', '', 'internal', 'old failure', '', \
                0, 0, '', 0, 'high', '')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let row = fetch_summary(&pool, 1).await.unwrap().unwrap();
        assert_eq!(row.summary, "");
        assert_eq!(row.cost, 0.0);
        assert!(!row.timestamps_done);
        assert!(!row.summary_done);
        assert_eq!(row.timestamped_summary_in_youtube_format, "");
        assert_eq!(row.generation_error_message, "old failure");

        let page = fetch_browse_page(&pool, 0, 20).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].identifier, 1);
    }

    #[tokio::test]
    async fn entries_page_returns_metadata_without_heavy_columns() {
        let pool = create_in_memory_db().await;
        // Distinctive sentinels: if the overview query loaded them, the
        // serialized rows would contain them.
        sqlx::query(
            "INSERT INTO summaries (model, original_source_link, transcript, summary, cost, \
             summary_timestamp_start, embedding) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("gemini-3.5-flash")
        .bind("https://www.youtube.com/watch?v=entriesoverview")
        .bind("TRANSCRIPT_SENTINEL_OVERVIEW_42")
        .bind("SUMMARY_SENTINEL_OVERVIEW_42")
        .bind(0.038_797_5_f64)
        .bind("2026-10-23T00:00:00Z")
        .bind(vec![1_u8, 2, 3])
        .execute(&pool)
        .await
        .unwrap();

        let page = fetch_entries_page(&pool, 0, 50).await.unwrap();
        assert_eq!(page.len(), 1);
        let row = &page[0];
        assert_eq!(row.model, "gemini-3.5-flash");
        assert_eq!(
            row.original_source_link,
            "https://www.youtube.com/watch?v=entriesoverview"
        );
        assert_eq!(row.summary_timestamp_start, "2026-10-23T00:00:00Z");
        assert!((row.cost - 0.038_797_5).abs() < 1e-9);

        // EntryRow has no transcript/summary/embedding fields by
        // construction; the serialized form must not contain them either.
        let serialized = serde_json::to_string(&page).unwrap();
        assert!(!serialized.contains("TRANSCRIPT_SENTINEL_OVERVIEW_42"));
        assert!(!serialized.contains("SUMMARY_SENTINEL_OVERVIEW_42"));

        // Paging beyond the data yields an empty page, newest first.
        let empty = fetch_entries_page(&pool, 1, 50).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn entry_detail_contains_summary_but_never_transcript() {
        let pool = create_in_memory_db().await;
        let id = sqlx::query(
            "INSERT INTO summaries (model, original_source_link, transcript, summary, cost, \
             summary_timestamp_start, timestamped_summary_in_youtube_format, \
             rs_summarizer_version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("gemini-3.5-flash-lite")
        .bind("https://www.youtube.com/watch?v=entrydetail")
        .bind("TRANSCRIPT_SENTINEL_DETAIL_42")
        .bind("Detail summary body.")
        .bind(0.005_578_f64)
        .bind("2026-10-23T01:00:00Z")
        .bind("*Detail* 1:23")
        .bind("9.9.9")
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let detail = fetch_entry_detail(&pool, id).await.unwrap().unwrap();
        assert_eq!(detail.summary, "Detail summary body.");
        assert_eq!(
            detail.timestamped_summary_in_youtube_format,
            "*Detail* 1:23"
        );
        assert_eq!(detail.rs_summarizer_version, "9.9.9");
        let serialized = serde_json::to_string(&detail).unwrap();
        assert!(!serialized.contains("TRANSCRIPT_SENTINEL_DETAIL_42"));

        assert!(
            fetch_entry_detail(&pool, id + 1000)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn title_defaults_to_empty_and_updates_fan_out_to_duplicates() {
        let pool = create_in_memory_db().await;
        let url = "https://www.youtube.com/watch?v=titledup123";
        let mut ids = Vec::new();
        for _ in 0..2 {
            ids.push(
                sqlx::query("INSERT INTO summaries (model, original_source_link) VALUES (?, ?)")
                    .bind("m")
                    .bind(url)
                    .execute(&pool)
                    .await
                    .unwrap()
                    .last_insert_rowid(),
            );
        }
        let other =
            sqlx::query("INSERT INTO summaries (model, original_source_link) VALUES (?, ?)")
                .bind("m")
                .bind("https://www.youtube.com/watch?v=other456789")
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_rowid();

        // Fresh rows start untitled.
        assert_eq!(
            fetch_summary(&pool, ids[0]).await.unwrap().unwrap().title,
            ""
        );

        // One fetch fans out to every row sharing the URL.
        assert_eq!(
            update_title_for_url(&pool, url, "Dup Video Title")
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            fetch_summary(&pool, ids[0]).await.unwrap().unwrap().title,
            "Dup Video Title"
        );
        assert_eq!(
            fetch_summary(&pool, ids[1]).await.unwrap().unwrap().title,
            "Dup Video Title"
        );
        assert_eq!(
            fetch_summary(&pool, other).await.unwrap().unwrap().title,
            ""
        );

        // Single-row update only touches its own row.
        update_title(&pool, other, "Other Title").await.unwrap();
        assert_eq!(
            fetch_summary(&pool, other).await.unwrap().unwrap().title,
            "Other Title"
        );
    }

    #[tokio::test]
    async fn untitled_urls_are_distinct_and_skip_empty_links() {
        let pool = create_in_memory_db().await;
        for url in [
            "https://www.youtube.com/watch?v=dupdupdup01",
            "https://www.youtube.com/watch?v=dupdupdup01",
            "https://news.ycombinator.com/item?id=40000000",
            "",
        ] {
            sqlx::query("INSERT INTO summaries (model, original_source_link) VALUES ('m', ?)")
                .bind(url)
                .execute(&pool)
                .await
                .unwrap();
        }

        let mut urls = fetch_untitled_urls(&pool, 50).await.unwrap();
        urls.sort();
        assert_eq!(
            urls,
            vec![
                "https://news.ycombinator.com/item?id=40000000".to_string(),
                "https://www.youtube.com/watch?v=dupdupdup01".to_string(),
            ]
        );

        update_title_for_url(&pool, "https://www.youtube.com/watch?v=dupdupdup01", "T")
            .await
            .unwrap();
        assert_eq!(
            fetch_untitled_urls(&pool, 50).await.unwrap(),
            vec!["https://news.ycombinator.com/item?id=40000000".to_string()]
        );
    }

    #[tokio::test]
    async fn title_backoff_skips_failing_urls_until_window_passes() {
        let pool = create_in_memory_db().await;
        assert_eq!(title_backoff_days(0), 0);
        assert_eq!(title_backoff_days(1), 1);
        assert_eq!(title_backoff_days(2), 4);
        assert_eq!(title_backoff_days(5), 25);
        assert_eq!(title_backoff_days(6), 30);
        assert_eq!(title_backoff_days(100), 30);

        let url = "https://www.youtube.com/watch?v=backofftest01";
        sqlx::query("INSERT INTO summaries (model, original_source_link) VALUES ('m', ?)")
            .bind(url)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            fetch_untitled_urls(&pool, 50).await.unwrap(),
            vec![url.to_string()]
        );

        // One failure today hides the URL for its 1-day window.
        record_title_failure(&pool, url).await;
        assert!(fetch_untitled_urls(&pool, 50).await.unwrap().is_empty());

        // An old failure is expired: the URL is listed again.
        sqlx::query(
            "UPDATE title_backfill_failures SET last_failure_day = '2020-01-01' WHERE url = ?",
        )
        .bind(url)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            fetch_untitled_urls(&pool, 50).await.unwrap(),
            vec![url.to_string()]
        );

        // Three failures need a 9-day window: yesterday's failure still hides it.
        record_title_failure(&pool, url).await;
        record_title_failure(&pool, url).await;
        let yesterday = (chrono::Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        sqlx::query("UPDATE title_backfill_failures SET last_failure_day = ? WHERE url = ?")
            .bind(&yesterday)
            .bind(url)
            .execute(&pool)
            .await
            .unwrap();
        assert!(fetch_untitled_urls(&pool, 50).await.unwrap().is_empty());

        // A stored title clears the record.
        clear_title_failures(&pool, url).await;
        assert_eq!(
            fetch_untitled_urls(&pool, 50).await.unwrap(),
            vec![url.to_string()]
        );
    }

    #[tokio::test]
    async fn title_budget_is_tracked_per_day_and_source() {
        let pool = create_in_memory_db().await;
        assert_eq!(
            title_budget_remaining(&pool, "youtube", 100).await.unwrap(),
            100
        );
        for _ in 0..100 {
            title_budget_consume(&pool, "youtube").await.unwrap();
        }
        assert_eq!(
            title_budget_remaining(&pool, "youtube", 100).await.unwrap(),
            0
        );
        // Other sources are independent.
        assert_eq!(
            title_budget_remaining(&pool, "hackernews", 1000)
                .await
                .unwrap(),
            1000
        );
        // Overspend saturates at zero instead of underflowing.
        title_budget_consume(&pool, "youtube").await.unwrap();
        assert_eq!(
            title_budget_remaining(&pool, "youtube", 100).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn pre_010_database_reads_with_empty_title() {
        // Synthetic pre-title schema: reads must degrade to "" instead of
        // failing with "no such column".
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE summaries (identifier INTEGER PRIMARY KEY, model TEXT, \
             transcript TEXT, host TEXT, original_source_link TEXT, include_comments INTEGER, \
             include_timestamps INTEGER, include_glossary INTEGER, output_language TEXT, \
             summary TEXT, summary_done INTEGER, generation_status TEXT, \
             generation_attempt INTEGER, generation_epoch INTEGER, generation_started_at TEXT, \
             generation_updated_at TEXT, next_retry_at TEXT, generation_error_code TEXT, \
             generation_error_message TEXT, provider_interaction_id TEXT, \
             summary_input_tokens INTEGER, summary_output_tokens INTEGER, \
             summary_timestamp_start TEXT, summary_timestamp_end TEXT, timestamps TEXT, \
             timestamps_done INTEGER, timestamps_input_tokens INTEGER, \
             timestamps_output_tokens INTEGER, timestamps_timestamp_start TEXT, \
             timestamps_timestamp_end TEXT, timestamped_summary_in_youtube_format TEXT, \
             cost FLOAT, embedding BLOB, embedding_model TEXT, full_embedding BLOB, \
             google_search_grounding BOOLEAN, url_context BOOLEAN, thinking TEXT, \
             thinking_tokens INTEGER, thinking_level TEXT, rs_summarizer_version TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO summaries (model, original_source_link, summary, thinking_level) \
             VALUES ('m', 'https://www.youtube.com/watch?v=oldoldold01', 's', 'high')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let row = fetch_summary(&pool, 1).await.unwrap().unwrap();
        assert_eq!(row.title, "");
        assert_eq!(fetch_entries_page(&pool, 0, 50).await.unwrap()[0].title, "");
        assert_eq!(
            fetch_entry_detail(&pool, 1).await.unwrap().unwrap().title,
            ""
        );
        let page = fetch_browse_page(&pool, 0, 20).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].title, "");
    }
}

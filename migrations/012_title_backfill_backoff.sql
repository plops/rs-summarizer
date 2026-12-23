-- Migration 012: per-URL backoff for the title backfill worker.
--
-- The worker used to retry every untitled URL every day, burning the
-- daily yt-dlp budget (and bot-reputation) on permanently failing URLs
-- such as private videos. Failures are now counted per URL in
-- `title_backfill_failures`; `fetch_untitled_urls` (src/db.rs) skips
-- URLs still inside their quadratic backoff window (n^2 days after n
-- consecutive failures, capped at 30 days). A stored title clears the
-- record via `clear_title_failures`.
CREATE TABLE IF NOT EXISTS title_backfill_failures (
    url TEXT PRIMARY KEY,
    failures INTEGER NOT NULL DEFAULT 0,
    last_failure_day TEXT NOT NULL
);

# Implementierungsplan: `rs-summarizer` Modell-Update, Titel-Backfill-Auswertung & Release (2026-12-22)

> **Anweisung an den ausführenden AI-Agenten:**  
> Arbeite die Phasen strikt der Reihe nach ab. **Rate niemals** fehlende API-IDs, Preise, Kontextfenster, `thinking_level`-Unterstützung oder Zahlen aus der Datenbank. Prüfe jede Annahme zuerst lokal im Repo, in der Datenbank oder gegen die Live-API/offizielle Dokumentation. Halte Änderungen minimal und halte dich exakt an die Guardrails.

---

## 0. Ziel, Rahmenbedingungen & kritische Vorab-Hinweise

### Aufgabenübersicht
1. **Modell-Update (`config/models.json`, `src/state.rs`, `src/tasks.rs`, …):** Abgleich aller `Text-out models` mit `RPD > 0` aus `plan/20261222_01_update/models.md` (Quelle: Google AI Studio Rate-Limits, Projekt `noted-processor-418406`) mit dem aktuellen Stand von `rs-summarizer` (`v1.11.0`) — insbesondere Verifikation und Aufnahme von **`Gemini Helium`**.
2. **Produktions-Backup auswerten:** Aus `/workspace/src/rs-summarizer/summaries_20261222.db.zst` (read-only!) bestimmen, wie viele **YouTube-Videotitel** bisher nachgetragen wurden (plus ergänzende Diagnosewerte).
3. **Bekannten Code-Bug beheben:** In `src/tasks.rs::run_model_pipeline` werden noch die **nicht-persistenten** RPD-Methoden (`check_rate_limit` / `increment_counter`) statt der persistenten Varianten aus `src/services/rate_limiter.rs` aufgerufen. Das wird über das Backup geprüft und behoben.
4. **`CHANGELOG.md` & Release-Workflow prüfen und Release veröffentlichen:** Verifizieren, dass `CHANGELOG.md` und der GitHub-Release-Workflow Release-Notes **oberhalb** der Artefakte veröffentlichen; Änderungen ergänzen und gemäß Release-Protokoll veröffentlichen.
5. **Dokumentation abschließen:** `plan/20261222_01_update/walkthrough.md` (Deutsch) und `plan/20261222_01_update/plan_effort.md` erstellen.

### Umgebung & Standards
* **Umgebung:** Ubuntu-Docker-Image laut `/workspace/src/cl-cl-generator/example/05_dockerfile_meta/source01/examples/03_ai_env/Dockerfile`. Fehlende Pakete/CLI-Tools (z. B. `zstd`, `sqlite3`) selbstständig installieren und **jedes neu installierte Paket** im Walkthrough (Abschnitt 4) dokumentieren.
* **Git-Identität:** `wol pumba <wolpumba@gmail.com>`.
* **Sprache/Stil:** Idiomatisches Rust (Edition 2024). `cargo fmt` und `cargo clippy --all-targets --all-features` müssen warnungsfrei sein.
* **Abhängigkeiten:** Keine unnötigen neuen Crates einführen. Falls dennoch eine neue Crate nötig wäre, diese in `deps.md` als `<organization>/<project>` eintragen.
* **Kontext:** Falls DeepWiki MCP verfügbar ist, nutze `plops/rs-summarizer` für Architektur-Rückfragen; maßgeblich bleibt immer der lokale Quellcode.
* **Sicherheit / Secrets:** Niemals `.env`, `$GEMINI_API_KEY`, `$HETZNER_API_KEY`, hartcodierte API-Keys aus Bestandsdateien (z. B. den Fallback-String in `src/services/summary.rs::generate_summary_hetzner`), `.db`- oder `.db.zst`-Dateien in Git committen oder in Logs/Markdown ausgeben.

### Wichtige Widersprüche & Guardrails (zuerst lesen!)
1. **Walkthrough-Pfad-Tippfehler in der Aufgabenstellung:**  
   In der ursprünglichen Aufgabenbeschreibung steht `plan/20261024_01_titles/walkthrough.md` (Altlast aus einem früheren Ticket). **Überschreibe diese Datei NICHT!** Schreibe das Walkthrough für diese Aufgabe zwingend nach **`plan/20261222_01_update/walkthrough.md`** (und halte die Abweichung kurz im Walkthrough fest).
2. **`CHANGELOG.md` & Release-Workflow existieren bereits seit `v1.11.0`:**  
   `README.md` dokumentiert bereits `./scripts/release-check.sh`, `./scripts/release.sh <version>`, `./scripts/extract-changelog.sh <version>`, `.github/workflows/release.yml` (`body_path: RELEASE_NOTES.md`) sowie die Schema-Prüfung in `staging/` für Migrationen `006`, `010`, `011`. **Überschreibe nichts blind!** Prüfe alle diese Dateien zuerst auf dem Dateisystem und ergänze/repariere nur reale Lücken.
3. **`AUTO_MODEL` NICHT umstellen:**  
   `AUTO_MODEL` bleibt `"gemini-3.5-flash-lite"` (500 RPD). `Gemini Helium` hat nur 20 RPD und eignet sich nicht als Standard-Auto-Ziel.
4. **`Gemini Embedding 2` NICHT aktivieren:**  
   Bestehende Embeddings in der Datenbank wurden mit `gemini-embedding-001` (3072 Dimensionen) erzeugt. Ein Modellwechsel würde bestehende Ähnlichkeitssuchen zerstören. Nur als zukünftige Erweiterung im Walkthrough erwähnen.
5. **Gemma 4 & Hetzner behalten:**  
   `gemma-4-31b-it`, `gemma-4-26b-a4b-it`, `hetzner-qwen-3.8-27b` und `hetzner-qwen-3.6-35b` bleiben im Katalog. Gemma bleibt wegen `tpm_limit = 16_000` außerhalb aller automatischen Fallback-Ketten.
6. **Kein neues DB-Schema / keine Migration `012` (außer im Sonderfall):**  
   `summaries.model` ist freier `TEXT`, `summaries.thinking_level` akzeptiert bereits `'auto' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh'`. Eine Migration `012` wäre **nur** nötig, falls `Gemini Helium` ein völlig neues Thinking-Level jenseits dieser 6 Werte zwingend erfordert.
7. **Tools / Search Grounding prüfen (nicht blind abschalten):**  
   In `plan/20261222_01_update/models.md` steht unter **Tools**:
   * `Gemini 3 and newer | Search grounding | - | - | 0 / 0`
   * `Default / Gemini 2 / Gemini 2.5 | Search grounding | - | - | 0 / 1.5K`
   * `Map grounding` ist bei allen Modellen `0 / 0`.
   Das bedeutet für den Agenten: **nicht** ungetestet UI-Optionen entfernen, sondern den Befund gegen die reale API prüfen und im Walkthrough dokumentieren (bzw. nur anpassen, wenn die API Grounding für Gemini 3+/4 tatsächlich ablehnt).

---

## 1. Ausgangsanalyse: `models.md` vs. aktueller Stand (`v1.11.0`)

### 1.1 Alle `Text-out models` aus `plan/20261222_01_update/models.md`

| Modell in `models.md` | Kategorie | RPM / TPM / RPD | Im Repo (`config/models.json` & `src/state.rs`) | Status / Maßnahme |
|:---|:---|:---|:---|:---|
| `Gemini 3.1 Flash Lite` | Text-out | 15 / 250K / 500 | `gemini-3.1-flash-lite` (15 / 250K / 500) | OK, unverändert |
| `Gemini 4 Hydrogen` | Text-out | 5 / 250K / 20 | `gemini-4-hydrogen` (5 / 250K / 20) | OK, unverändert |
| `Gemini 3.5 Flash Lite` | Text-out | 15 / 250K / 500 | `gemini-3.5-flash-lite` (15 / 250K / 500) | OK, bleibt `AUTO_MODEL` |
| **`Gemini Helium`** | **Text-out** | **5 / 250K / 20** | **FEHLT** | **NEU: API-ID/Preise/Thinking verifizieren & ergänzen** |
| `Gemini 3.8 Flash` | Text-out | 5 / 250K / 20 | `gemini-3.8-flash` (5 / 250K / 20) | OK, unverändert |
| `Gemini 3.6 Flash` | Text-out | 5 / 250K / 20 | `gemini-3.6-flash` (5 / 250K / 20) | OK, unverändert |
| `Gemini 3 Flash` | Text-out | 5 / 250K / 20 | `gemini-3-flash-preview` (5 / 250K / 20) | OK; prüfen, ob API-ID noch `gemini-3-flash-preview` ist (nicht blind umbenennen) |
| `Gemini 2.5 Flash Lite` | Text-out | 10 / 250K / 20 | `gemini-2.5-flash-lite` (10 / 250K / 20) | OK, unverändert |
| `Gemini 4 Neon` | Text-out | 0 / 0 / 0 | nicht enthalten | Ignorieren (`RPD = 0`) |
| `Gemini 4 Carbon` | Text-out | 0 / 0 / 0 | nicht enthalten | Ignorieren (`RPD = 0`) |
| `Gemini 3.1 Pro` | Text-out | 0 / 0 / 0 | nicht enthalten | Ignorieren (`RPD = 0`) |
| `Gemini 2 Flash` | Text-out | 0 / 0 / 0 | nicht enthalten | Ignorieren (`RPD = 0`) |
| `Gemini 2 Flash Lite` | Text-out | 0 / 0 / 0 | nicht enthalten | Ignorieren (`RPD = 0`) |

### 1.2 Weitere relevante Einträge in `models.md`
* **`Gemma 4 26B`** (`30 / 16K / 14.4K`) → bereits als `gemma-4-26b-a4b-it` vorhanden (unverändert).
* **`Gemma 4 31B`** (`30 / 16K / 14.4K`) → bereits als `gemma-4-31b-it` vorhanden (unverändert).
* **`hetzner-qwen-3.8-27b` & `hetzner-qwen-3.6-35b`** → nicht aus Google AI Studio; unverändert behalten.
* **`auto`** → Pseudo-Modell für `AUTO_MODEL = "gemini-3.5-flash-lite"`; unverändert behalten.
* **`Gemini Embedding 1`** (`100 / 30K / 1K`) → aktiv als `gemini-embedding-001` (3072 dim).
* **`Gemini Embedding 2`** (`100 / 30K / 1K`) → **nicht** umstellen (Vector-Space-Bruch!).
* Live-, Audio-, TTS-, Decisions-, Robotics- und Agent-Modelle (z. B. `Gemini Live *`, `Gemini Decision *`, `Gemini * TTS`, `Gemini Robotics ER 2 Preview`, `Antigravity`, `Lyria Realtime`) → nicht für Text-Zusammenfassungen geeignet, **nicht** aufnehmen.

### 1.3 Bereits entdeckte Code-Diskrepanzen in `v1.11.0`
1. **Persistente RPD-Zähler nicht verdrahtet:**  
   `src/services/rate_limiter.rs` definiert `check_rate_limit_persistent` und `increment_counter_persistent`, `src/main.rs` lädt `model_daily_usage` beim Start, `src/routes/mod.rs` ruft `check_chain_available` auf — aber **`src/tasks.rs::run_model_pipeline` ruft noch `check_rate_limit` und `increment_counter` auf.** Dadurch wird `db::record_model_daily_usage` im Produktivbetrieb nie aufgerufen (entgegen der Darstellung in `doc/rate_limiting_error_handling_architecture.md`).
2. **Pricing-Lookup in `src/services/summary.rs::generate_summary_xhigh`:**  
   Die Funktion sucht das `ModelOption` aktuell über `crate::state::get_default_models()` statt das bereits aufgelöste `&ModelOption` aus `generate_summary` übergeben zu bekommen. Bei abweichender `MODELS_CONFIG_PATH` oder einem neuen `xhigh`-Modell kann das zu falscher Kostenberechnung (`0.0`) führen.

---

## 2. Liste aller beteiligten Dateien

### Zwingend zu ändernde / zu erstellende Dateien

| Datei | Aktion | Geplante Änderung |
|:---|:---|:---|
| `config/models.json` | Ändern | Verifizierten Eintrag für `Gemini Helium` (exakte API-ID, Preise, `context_window`, `rpm_limit: 5`, `tpm_limit: 250000`, `rpd_limit: 20`, `architecture: "Gemini"`) an passender Tier-Position ergänzen. **Muss 1:1 mit `src/state.rs::get_default_models()` übereinstimmen** (Reihenfolge + alle Felder)! |
| `src/state.rs` | Ändern | (1) Identischen `ModelOption`-Eintrag in `get_default_models()` ergänzen. (2) `supported_thinking_levels` und `default_thinking_level` (ggf. neue Konstante) um `Gemini Helium` erweitern — gemäß verifizierter API-Matrix! (3) Tests anpassen: `test_updated_model_limits`, `test_deprecated_models_are_gone` (`models.len()` von `12` auf `13`), `test_thinking_capability_matrix`, `test_default_thinking_level_is_highest_supported`. |
| `src/tasks.rs` | Ändern | (1) `get_fallback_chain`: eigene Kette für `Gemini Helium` + Einordnung in bestehende Ketten **entsprechend seiner verifizierten Preisklasse (`ModelOption::is_expensive()`)** — keine Eskalation von günstig/kostenlos nach teuer, keine Gemma-Modelle in Ketten, Hetzner-Modelle in allen Gemini-Ketten! (2) In `run_model_pipeline`: `check_rate_limit` / `increment_counter` durch `check_rate_limit_persistent` / `increment_counter_persistent` (mit `&app.db`) ersetzen. (3) Unit-Tests aktualisieren (`test_get_fallback_chain_new_models`, `test_gemini_chains_include_all_hetzner_models` falls relevant, ggf. `fallback_to_unsupported_model_downgrades_named_thinking_level`) + neuen Test für RPD-Persistenz über Neustart ergänzen. |
| `src/services/summary.rs` | Ändern | Falls `Gemini Helium` `xhigh` unterstützt: Kommentar zu `ResolvedThinking::XHigh` aktualisieren und `model: &ModelOption` direkt an `generate_summary_xhigh` übergeben (statt `get_default_models()`-Lookup). In `tests::thinking_levels_map_only_for_gemini_3` Assertions für `Gemini Helium` ergänzen. **Keine Änderung** an `HETZNER_API_KEY`! |
| `src/routes/mod.rs` | Ändern | In `tests::named_thinking_levels_are_limited_to_gemini_3` Assertions für `Gemini Helium` ergänzen (und `index_template_exposes_accessible_thinking_selector` prüfen/grün halten). |
| `doc/rate_limiting_error_handling_architecture.md` | Ändern | Modellliste/Abschnitt 5 (Thinking Levels) um `Gemini Helium` ergänzen; Hinweis auf `Search grounding` bei Gemini 3+/4 nur aufnehmen, falls verifiziert relevant. |
| `CHANGELOG.md` | Ändern | Neue Einträge unter `## [Unreleased]` ergänzen (`Added` für `Gemini Helium`, `Fixed` für persistente RPD-Zähler in `src/tasks.rs`, ggf. `Changed`/`Fixed` für `generate_summary_xhigh` & Doku/Release-Workflow). Wird beim Release-Lauf von `./scripts/release.sh` nach `## [1.12.0] - <DATUM>` (bzw. `1.11.1`) überführt. |
| `plan/20261222_01_update/walkthrough.md` | Erstellen | Abschluss-Walkthrough **auf Deutsch** mit allen 4 Pflichtabschnitten, Mermaid-Diagrammen, Codebeispielen, Titel-Backfill-Zahlen und Dockerfile-Paketen. |
| `plan/20261222_01_update/plan_effort.md` | Erstellen | Token-, Turn- und Subagent-Aufwand der Session dokumentieren (reale Werte oder ehrlich als nicht offengelegt markiert). |

### Vorab zu prüfende Dateien (nur bei Lücken ändern!)

| Datei | Aktion | Prüfpunkt |
|:---|:---|:---|
| `.github/workflows/release.yml` | Prüfen / ggf. ändern | Extrahiert der Workflow die Version via `./scripts/extract-changelog.sh` nach `RELEASE_NOTES.md` und nutzt `body_path: RELEASE_NOTES.md` (oberhalb der Release-Artefakte)? Falls nicht: anpassen. |
| `scripts/extract-changelog.sh` | Prüfen / ggf. ändern | Liefert exakt den Abschnitt `## [<version>]` aus `CHANGELOG.md` und schlägt bei leerem/fehlendem Abschnitt mit Exit-Code ≠ 0 fehl? |
| `scripts/release.sh` | Prüfen / ggf. ändern | Promotet `## [Unreleased]` → `## [<version>] - <YYYY-MM-DD>`, ruft `extract-changelog.sh`, bumpt `Cargo.toml` + `Cargo.lock`, erstellt Commit `chore(release): ...`, Tag `v<version>` und pusht `main` + Tag? |
| `scripts/release-check.sh` | Prüfen / ggf. ändern | Führt `cargo fmt --check`, `cargo clippy --all-targets --all-features`, Tests und Changelog-Check aus? |
| `staging/` (alle Skripte darin) | Prüfen / ggf. ändern | Prüft das Packaging weiterhin Migrationen `006`, `010`, `011`? |
| `README.md` | Prüfen / ggf. ändern | Stimmt die Beschreibung des Release-Prozesses 1:1 mit den realen Skripten/Workflows überein? |
| `templates/index.html` | Prüfen / ggf. ändern | Stimmt der Hilfetext `#thinking-level-help` (`Gemini 4 and Gemini 3 models support named thinking effort…`) noch für `Gemini Helium`? Nur anpassen, falls sachlich unpassend. |
| `Cargo.toml` & `Cargo.lock` | Indirekt | Version wird **automatisch** durch `./scripts/release.sh <version>` hochgezählt (`1.11.0` → `1.12.0`, bzw. `1.11.1` falls kein neues Modell aufgenommen werden kann). |
| `deps.md` | Nur bedingt | **Nur** anlegen/ergänzen, falls unerwartet eine neue Abhängigkeit eingeführt wird. |

### Explizit NICHT ändern
* `plan/20261024_01_titles/walkthrough.md` (anderes Ticket — niemals überschreiben!)
* `src/commands/export_db.rs`, `src/services/embedding.rs`, `src/services/hacker_news.rs`, `src/services/transcript.rs`, `src/services/download_limiter.rs`, `src/services/deduplication.rs`
* `src/utils/*`, `migrations/*` (kein Schema-Umbau erforderlich, sofern `Gemini Helium` kein neues Thinking-Level jenseits `xhigh` verlangt)
* `templates/browse.html`, `templates/entries.html`, `templates/entry_detail.html`, `templates/generation_partial.html`, `templates/rating_partial.html`, `templates/search_results.html`
* `/workspace/src/rs-summarizer/summaries_20261222.db.zst` (read-only Backup — niemals verändern, verschieben oder committen!)

---

## 3. Schrittweiser Ablauf: Implementierung & Verifikation

### Phase 0: Umgebung, Git-Status & Werkzeuge prüfen
1. Prüfe Repository-Status und Branch:
   ```sh
   git status
   git branch --show-current
   git log -n 5 --oneline
   git config user.name || git config user.name "wol pumba"
   git config user.email || git config user.email "wolpumba@gmail.com"
   ```
2. Prüfe `.gitignore`, dass `*.db`, `*.db-wal`, `*.db-shm`, `*.db.zst`, `.env`, `RELEASE_NOTES.md` ignoriert werden (damit das Backup nie versehentlich gestaged wird).
3. Prüfe benötigte CLI-Tools (`zstd`, `sqlite3`, `jq`, `curl`, `rg`); installiere fehlende Pakete bei Bedarf (z. B. `apt-get update && apt-get install -y zstd sqlite3 jq`) und notiere sie für Abschnitt 4 des Walkthroughs.
4. Falls `nn-mapper` beim späteren Clippy-Lauf gepatchtes `third_party/fast-umap` benötigt, prüfe, ob `./scripts/apply_submodule_patches.sh` bereits angewendet wurde (nur ausführen, falls nötig).
5. Lies die real vorhandenen Dateien aus der „Vorab zu prüfenden Dateien“-Tabelle (`ls -la scripts/ .github/workflows/ staging/`).

### Phase 1: Produktions-Backup `/workspace/src/rs-summarizer/summaries_20261222.db.zst` auswerten
1. **Sicher nach `/tmp` entpacken** (Originaldatei bleibt unangetastet, zuerst Speicherplatz prüfen):
   ```sh
   df -h /tmp
   ls -lh /workspace/src/rs-summarizer/summaries_20261222.db.zst
   zstd -dc /workspace/src/rs-summarizer/summaries_20261222.db.zst > /tmp/summaries_20261222.db
   ls -lh /tmp/summaries_20261222.db
   ```
2. **Read-only SQL-Analyse ausführen** (`sqlite3 -readonly /tmp/summaries_20261222.db`; falls `sqlite3` nicht verfügbar ist, Python `sqlite3.connect("file:/tmp/summaries_20261222.db?mode=ro", uri=True)`):
   ```sql
   -- 1) Schema & Migrationsstand prüfen
   SELECT version, description, success, installed_on FROM _sqlx_migrations ORDER BY version;
   PRAGMA table_info(summaries);
   SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name;

   -- 2) YouTube-Videotitel: Zeilen vs. eindeutige URLs
   --    (Hinweis: update_title_for_url füllt alle Duplikat-Zeilen derselben URL.)
   SELECT
     COUNT(*) AS yt_rows_total,
     SUM(CASE WHEN COALESCE(TRIM(title), '') != '' THEN 1 ELSE 0 END) AS yt_rows_with_title,
     SUM(CASE WHEN COALESCE(TRIM(title), '') = '' THEN 1 ELSE 0 END) AS yt_rows_without_title,
     COUNT(DISTINCT original_source_link) AS yt_distinct_urls_total,
     COUNT(DISTINCT CASE WHEN COALESCE(TRIM(title), '') != '' THEN original_source_link END) AS yt_distinct_urls_with_title,
     COUNT(DISTINCT CASE WHEN COALESCE(TRIM(title), '') = '' THEN original_source_link END) AS yt_distinct_urls_without_title
   FROM summaries
   WHERE original_source_link LIKE '%youtube.com%'
      OR original_source_link LIKE '%youtu.be%';

   -- 3) Einordnung Backfill vs. Live-Abruf (v1.10.0 erschien am 2026-10-24)
   --    Alle betitelten Alt-Zeilen vor 2026-10-24 stammen sicher aus dem Backfill-Worker.
   SELECT
     CASE
       WHEN COALESCE(summary_timestamp_start, '') < '2026-10-24' THEN 'vor_2026-10-24 (sicher Backfill)'
       ELSE 'ab_2026-10-24 (Live oder Backfill)'
     END AS zeitraum,
     COUNT(*) AS yt_rows_with_title,
     COUNT(DISTINCT original_source_link) AS yt_distinct_urls_with_title
   FROM summaries
   WHERE (original_source_link LIKE '%youtube.com%' OR original_source_link LIKE '%youtu.be%')
     AND COALESCE(TRIM(title), '') != ''
   GROUP BY zeitraum;

   -- 4) Randfälle prüfen: Raw-11-Zeichen-Video-IDs & Multi-URL-Einträge
   SELECT COUNT(*) AS raw_11char_rows,
          SUM(CASE WHEN COALESCE(TRIM(title), '') != '' THEN 1 ELSE 0 END) AS raw_11char_with_title
   FROM summaries
   WHERE length(TRIM(original_source_link)) = 11
     AND TRIM(original_source_link) NOT GLOB '*[^A-Za-z0-9_-]*';

   SELECT COUNT(*) AS multi_url_yt_rows,
          SUM(CASE WHEN COALESCE(TRIM(title), '') != '' THEN 1 ELSE 0 END) AS multi_url_yt_with_title
   FROM summaries
   WHERE (original_source_link LIKE '%youtube.com%' OR original_source_link LIKE '%youtu.be%')
     AND (original_source_link LIKE '% %' OR original_source_link LIKE '%,%' OR original_source_link LIKE '%' || char(10) || '%');

   -- 5) Budget-Tabelle (ACHTUNG: count zählt ALLE Versuche inkl. Fehlversuche!)
   SELECT source, COUNT(*) AS active_days, SUM(count) AS total_attempts, MIN(day) AS first_day, MAX(day) AS last_day
   FROM title_fetch_budget
   GROUP BY source;

   SELECT day, source, count
   FROM title_fetch_budget
   ORDER BY day DESC, source
   LIMIT 20;

   -- 6) Kontext: Hacker News & Zeilen ohne URL (Paste-Mode)
   SELECT
     CASE
       WHEN COALESCE(TRIM(original_source_link), '') = '' THEN 'empty_link'
       WHEN original_source_link LIKE '%ycombinator.com%' OR original_source_link LIKE 'item?id=%' THEN 'hackernews'
       WHEN original_source_link LIKE '%youtube.com%' OR original_source_link LIKE '%youtu.be%' THEN 'youtube'
       ELSE 'other'
     END AS src,
     COUNT(*) AS rows_total,
     SUM(CASE WHEN COALESCE(TRIM(title), '') != '' THEN 1 ELSE 0 END) AS rows_with_title,
     COUNT(DISTINCT CASE WHEN COALESCE(TRIM(original_source_link), '') != '' THEN original_source_link END) AS distinct_urls
   FROM summaries
   GROUP BY src;

   -- 7) Diagnose zum RPD-Persistenz-Bug & Modell-/Thinking-Nutzung
   SELECT COUNT(*) AS rpd_rows FROM model_daily_usage;
   SELECT day, model, count FROM model_daily_usage ORDER BY day DESC LIMIT 20;
   SELECT model, COUNT(*) AS n FROM summaries GROUP BY model ORDER BY n DESC LIMIT 20;
   SELECT thinking_level, COUNT(*) AS n FROM summaries GROUP BY thinking_level ORDER BY n DESC;
   ```
   *(Falls `title_fetch_budget` oder `model_daily_usage` in der DB nicht existieren, überspringe die jeweilige Abfrage und halte das im Walkthrough fest!)*
3. **Wichtig bei der Interpretation für den Nutzer:** Unterscheide klar:
   * **Eindeutige YouTube-URLs mit Titel** (`yt_distinct_urls_with_title` — reale Anzahl betitelter Videos),
   * **YouTube-Zeilen mit Titel** (`yt_rows_with_title` — inkl. Duplikat-Zeilen durch `update_title_for_url`),
   * **Nur Alt-Bestand vor `2026-10-24`** (eindeutig nachträglich vom Backfill-Worker befüllt),
   * **Versuche laut `title_fetch_budget`** (inkl. fehlgeschlagener `yt-dlp`-Versuche),
   * **Offener Restbestand** (`yt_distinct_urls_without_title`) und geschätzte Restdauer bei `TITLE_YT_PER_DAY=100` (Standard).
4. **Aufräumen:** Nach Abschluss der Auswertung `/tmp/summaries_20261222.db` löschen (`rm -f /tmp/summaries_20261222.db`).

### Phase 2: API-Spezifikation von `Gemini Helium` (und `Gemini 3 Flash`) verifizieren
1. Prüfe die offiziellen Google-Modelldaten (via `GEMINI_API_KEY`, falls in der Umgebung vorhanden — Key niemals loggen! — und/oder offizielle Gemini-API-Doku):
   ```sh
   # Liste aller verfügbaren Modell-IDs (nur wenn GEMINI_API_KEY gesetzt ist)
   curl -sS -H "x-goog-api-key: $GEMINI_API_KEY" \
     "https://generativelanguage.googleapis.com/v1beta/models" \
     | jq -r '.models[] | select(.name | test("helium|hydrogen|flash|gemma-4"; "i")) | [.name, .inputTokenLimit, .outputTokenLimit] | @tsv'
   ```
2. Ermittle verbindlich für **`Gemini Helium`**:
   * Exakte API-Modell-ID (z. B. `gemini-helium`, `gemini-4-helium` o. ä. — **nicht raten**!).
   * `context_window` (`inputTokenLimit`).
   * Offizielle Preise: `input_price_per_mtoken` und `output_price_per_mtoken` (USD pro 1 Mio. Tokens). Bestimme daraus `is_expensive()` (Schwelle: `input > 0.30 || output > 2.50`).
   * Unterstützte `thinking_level`-Werte in der Interactions API (`auto`, `minimal`, `low`, `medium`, `high`, `xhigh`).
   * Optional (maximal 1–2 winzige Requests, um das `20 RPD`-Quota zu schonen!): Test, ob `POST .../v1beta/interactions?alt=sse` mit diesem Modell-Namen und dem ermittelten Default-Thinking-Level funktioniert, und ob `google_search` / `url_context` akzeptiert werden (wg. `Search grounding: 0 / 0` in `models.md`).
3. Prüfe außerdem kurz in der Modell-Liste:
   * Ist `gemini-3-flash-preview` noch aktiv? Falls ja: unverändert lassen (keine unnötige Umbenennung, die Alt-Daten/Dedup tangiert). Falls es ersetzt wurde: Befund dokumentieren und sorgfältig abwägen (Alias/Wechsel).
   * Sind alle übrigen eingetragenen Gemini-IDs (`gemini-4-hydrogen`, `gemini-3.8-flash`, `gemini-3.6-flash`, `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, `gemini-2.5-flash-lite`, `gemma-4-31b-it`, `gemma-4-26b-a4b-it`) weiterhin vorhanden?
4. **Stop-Bedingung:** Falls **`Gemini Helium`** weder per API-Listing noch per Doku als nutzbare Text-out-Modell-ID identifizierbar ist (oder `GEMINI_API_KEY` fehlt und keine Doku erreichbar ist):
   * **Keine erfundene Modell-ID committen!**
   * Dokumentiere exakt, welche Quellen geprüft wurden und was fehlt, führe Phasen 4, 5, 6, 7 trotzdem sauber aus (Version dann `1.11.1` statt `1.12.0`).

### Phase 3: Modell-Katalog, Thinking-Matrix & Fallback-Ketten aktualisieren
*(Nur ausführen, sofern Phase 2 die exakten Parameter von `Gemini Helium` bestätigt hat!)*

1. **`config/models.json` & `src/state.rs::get_default_models()`:**
   * Denselben Eintrag an derselben Position ergänzen (`rpm_limit: 5`, `tpm_limit: 250000`, `rpd_limit: 20`, `architecture: "Gemini"`, plus verifizierte `name`, `input_price_per_mtoken`, `output_price_per_mtoken`, `context_window`).
   * Prüfe die Invariante von `test_load_models_config`: `config/models.json` und `get_default_models()` müssen elementweise identisch sein.
2. **`src/state.rs`:**
   * `supported_thinking_levels(model_name)` und `default_thinking_level(model_name)` für die verifizierte ID erweitern (bestehende Konstante wiederverwenden oder neue anlegen, falls die Kombination noch nicht existiert).
   * Tests aktualisieren:
     * `test_updated_model_limits` (Limits, Preise, Kontextfenster, `is_expensive()` für `Gemini Helium`).
     * `test_deprecated_models_are_gone` (`assert_eq!(models.len(), 13)`).
     * `test_thinking_capability_matrix` und `test_default_thinking_level_is_highest_supported`.
3. **`src/tasks.rs::get_fallback_chain`:**
   * Eigene Kette für `Gemini Helium` ergänzen (`chain[0]` = neue Modell-ID).
   * Einordnung in bestehende Ketten anhand der verifizierten Preis-/Qualitätsstufe:
     * **Wenn teuer (`is_expensive() == true`):** nur in Ketten von gleich teuren oder teureren Modellen aufnehmen; **niemals** in `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, `gemini-2.5-flash-lite`, `hetzner-qwen-3.8-27b` oder `hetzner-qwen-3.6-35b`!
     * **Wenn günstig (`is_expensive() == false`):** hinter den 500-RPD-Modellen (oder nach verifizierter Kosten-Reihenfolge) und **vor** teuren Modellen? Nein — günstigere Modelle stehen immer **nach** teuren Modellen; in Ketten günstiger Modelle darf nie ein teures Modell folgen.
   * **Hetzner-Modelle** (`hetzner-qwen-3.8-27b`, `hetzner-qwen-3.6-35b`) müssen am Ende der neuen Gemini-Kette stehen.
   * **Keine Gemma-Modelle** in irgendeiner automatischen Kette.
   * Bestehende Tests `test_get_fallback_chain_new_models`, `test_gemini_chains_include_all_hetzner_models` und `test_fallback_chains_never_escalate_to_expensive_models` anpassen bzw. grün machen!
4. **`src/services/summary.rs`:**
   * Falls `Gemini Helium` `xhigh` unterstützt: Docstring bei `ResolvedThinking::XHigh` aktualisieren und `generate_summary_xhigh` so anpassen, dass es `model: &ModelOption` als Parameter erhält (statt `get_default_models()` zu durchsuchen).
   * `tests::thinking_levels_map_only_for_gemini_3` um `Gemini Helium` erweitern (inkl. Clamping-Verhalten bei Fallback auf Gemini 3.x / 2.5 / Hetzner).
5. **`src/routes/mod.rs`:**
   * `tests::named_thinking_levels_are_limited_to_gemini_3` um `Gemini Helium` erweitern.
6. **`templates/index.html`:**
   * Prüfen, ob `#thinking-level-help` angepasst werden muss (z. B. falls `Gemini Helium` keinen „Gemini 4“- oder „Gemini 3“-Namen trägt). Keine Logik ändern — das Frontend steuert Thinking-Levels bereits über `data-thinking-levels` / `data-default-thinking`!
7. **`doc/rate_limiting_error_handling_architecture.md`:**
   * Abschnitt 5 (`Thinking Levels`) um `Gemini Helium` aktualisieren.

### Phase 4: Persistente RPD-Zähler in `src/tasks.rs` reparieren
*(Unabhängig von `Gemini Helium` — behebt den in Abschnitt 1.3 identifizierten Bug!)*
1. In `src/tasks.rs::run_model_pipeline` die Aufrufe ersetzen:
   * `RateLimiter::check_rate_limit(&model, &app.model_counts, &app.last_reset_day)` → `RateLimiter::check_rate_limit_persistent(&model, &app.db, &app.model_counts, &app.last_reset_day)`
   * `RateLimiter::increment_counter(&model.name, &app.model_counts)` → `RateLimiter::increment_counter_persistent(&app.db, &model.name, &app.model_counts)`
2. Schreibe einen kleinen, deterministischen Unit-Test (in `src/services/rate_limiter.rs` oder `src/tasks.rs`), der mit einer In-Memory-SQLite-DB (mit Migrationen) beweist:
   * `increment_counter_persistent` schreibt in `model_daily_usage`.
   * Ein frischer `RwLock<HashMap<String, u32>>` + `last_reset_day = None` (simulierter Neustart) lädt via `check_rate_limit_persistent` den persistierten Stand und blockiert bei Erreichen von `rpd_limit`.
3. Prüfe mit `rg "check_rate_limit\(|increment_counter\(" src/`, ob weitere produktive Stellen die nicht-persistenten Methoden verwenden (`resolve_model_with_fallback` ist `#[allow(dead_code)]`; bei Bedarf unangetastet lassen oder im Walkthrough erwähnen).

### Phase 5: `CHANGELOG.md` & Release-Workflow prüfen / vervollständigen
1. Prüfe alle vorhandenen Release-Artefakte:
   * `.github/workflows/release.yml`
   * `scripts/extract-changelog.sh`
   * `scripts/release.sh`
   * `scripts/release-check.sh`
   * `staging/` (Schema-Guard für Migrationen `006`, `010`, `011`)
2. Verifiziere explizit:
   * `CHANGELOG.md` folgt *Keep a Changelog* (Englisch) und enthält `## [Unreleased]`.
   * `scripts/extract-changelog.sh` extrahiert den Release-Abschnitt fehlerfrei (z. B. Trockentest: `./scripts/extract-changelog.sh 1.11.0`).
   * `.github/workflows/release.yml` erzeugt `RELEASE_NOTES.md` daraus und setzt `body_path: RELEASE_NOTES.md` im GitHub-Release-Step, sodass die Neuerungen **über den Artefakten** angezeigt werden.
   * `README.md` beschreibt den realen Ablauf exakt.
   * Falls eine Datei fehlt oder abweicht: minimal und konsistent zur `README.md` ergänzen/korrigieren!
3. Ergänze unter `## [Unreleased]` in `CHANGELOG.md` (auf Englisch, Keep a Changelog):
   * `### Added`: `Gemini Helium` (mit exakter ID, Limits & Thinking-Support) — nur falls in Phase 3 hinzugefügt.
   * `### Fixed`: Verdrahtung von `check_rate_limit_persistent` / `increment_counter_persistent` in `src/tasks.rs::run_model_pipeline` (und ggf. direkte `&ModelOption`-Übergabe an `generate_summary_xhigh`).
   * `### Changed` / `### Docs`: Nur reale Änderungen an Doku/Workflow aufführen.

### Phase 6: Formatierung, Clippy & Tests
Führe alle Checks aus und behebe jede Warnung / jeden Fehler:
```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --all-features
./scripts/release-check.sh
```
* *Hinweis zu `--all-features` (`nn-mapper`):* Falls Systempakete für `wgpu`/`cubecl` fehlen oder `third_party/fast-umap` ungepatcht ist, prüfe zuerst `./scripts/apply_submodule_patches.sh` und die Dockerfile-Abhängigkeiten; protokolliere das exakte Ergebnis (und ggf. installierte Pakete) im Walkthrough.
* *Hinweis zu `cargo test`:* `#[ignore]`-Tests (Browser, Live-API, `yt-dlp`) bleiben ignoriert; `tests/integration_entries.rs` und `tests/integration_ui.rs` überspringen die `prod_copy_*`-Tests automatisch, wenn `summaries.db` nicht im Repo-Root liegt.
* Prüfe mit `git status` und `git diff --stat`, dass keine temporären Dateien, Backups oder Secrets im Workspace liegen.

### Phase 7: Walkthrough & Aufwands-Protokoll erstellen
1. Erstelle **`plan/20261222_01_update/walkthrough.md`** (auf **Deutsch**, didaktisch hochwertig, flüssig lesbar, Fachbegriffe kurz erklären, Code-Beispiele & **Mermaid-Diagramme**, z. B. für die Fallback-Ketten / `is_expensive()`-Invariante, den persistenten RPD-Flow und den Release-Workflow mit `CHANGELOG.md`):
   1. **Was exakt implementiert und behoben wurde** (inkl. vollständiger Tabelle der YouTube-Titel-Backfill-Zahlen aus Phase 1, `Gemini Helium`-Befund/Integration, RPD-Persistenz-Fix, Release-Workflow-Prüfung).
   2. **Architektur- und Designentscheidungen** (insbesondere Abweichungen vom ursprünglichen Prompt/Plan: z. B. Walkthrough-Pfad `20261222_01_update` statt `20261024_01_titles`, bereits bestehendes `CHANGELOG.md`, `AUTO_MODEL` nicht geändert, `Gemini Embedding 2` nicht aktiviert, `Search grounding`-Befund bei Gemini 3+).
   3. **Learnings und Vorschläge für zukünftige Erweiterungen** (z. B. `Gemini Embedding 2`-Migrationsstrategie mit Re-Embedding, Entfernung des hartcodierten `HETZNER_API_KEY`-Fallbacks aus `src/services/summary.rs` zugunsten eines Pflicht-Env-Vars, `Search grounding`-Handling für Gemini 3+/4, Multi-URL-Klassifikation in `classify_title_url`).
   4. **Liste neu benötigter Programme/Pakete für das Dockerfile** (konkret für `/workspace/src/cl-cl-generator/example/05_dockerfile_meta/source01/examples/03_ai_env/Dockerfile` — oder explizit „keine neuen Pakete erforderlich“).
2. Erstelle **`plan/20261222_01_update/plan_effort.md`**:
   * Dokumentiere Input / Output / Cached / Total Tokens, Anzahl Turns und Subagents.
   * **Ehrlichkeitsregel:** Übernimm nur real vom Runtime-Harness bereitgestellte Zahlen; markiere nicht zugängliche Metriken ausdrücklich als `nicht vom Harness offengelegt` (nichts schätzen oder erfinden!).

### Phase 8: Commits, Release & Veröffentlichung auf GitHub
1. Committe alle fachlichen Änderungen sauber gemäß Abschnitt 4 (Conventional Commits mit Body).
2. Führe das dokumentierte Release-Protokoll aus:
   * Zielversion: **`1.12.0`** (wenn `Gemini Helium` als neues Feature hinzugefügt wurde) bzw. **`1.11.1`** (wenn nur Bugfix + Analyse/Doku).
   ```sh
   ./scripts/release.sh 1.12.0
   ```
   *(Das Skript verschiebt `## [Unreleased]` → `## [1.12.0] - <DATUM>`, validiert via `extract-changelog.sh`, bumpt `Cargo.toml`/`Cargo.lock`, erstellt `chore(release): ...`, taggt `v1.12.0` und pusht `main` + Tag zu `origin`.)*
3. Prüfe (falls `gh` / Netzwerk verfügbar), dass der GitHub-Actions-Workflow `.github/workflows/release.yml` erfolgreich durchläuft und im veröffentlichten Release die Changelog-Notes **über** den Artefakten erscheinen (`gh release view v1.12.0`).
4. Falls kein Push-Zugriff / `gh`-Token vorhanden ist: **nichts vortäuschen** — halte den genauen lokalen Zustand (Commits/Tag) und die noch vom Menschen auszuführenden Push-/Release-Befehle im Walkthrough fest.

---

## 4. Git-Commit-Strategie

Alle Commits müssen als **Conventional Commits** (`<type>(<scope>): <imperative summary>`) mit **aussagekräftigem Body** (Warum, Was, Verifikation) verfasst sein. Committe **atomar** nach Themen:

1. **Modell-Update** *(falls Phase 3 ausgeführt)*:
   ```text
   feat(models): add Gemini Helium and sync AI Studio quotas

   Verified plan/20261222_01_update/models.md against config/models.json
   and src/state.rs. All existing Gemini/Gemma text-out quotas match;
   only Gemini Helium (5 RPM, 250K TPM, 20 RPD) was missing.

   - Add <verified-api-id> to config/models.json and get_default_models()
   - Register verified thinking levels and default effort
   - Add fallback chain preserving the no-expensive-escalation invariant
   - Update unit tests and rate-limiting architecture docs
   ```
2. **RPD-Persistenz-Fix** (und optionaler `xhigh`-Parameter-Fix in separatem Commit oder sauber gebündelt):
   ```text
   fix(rate-limit): persist daily RPD counters from model pipeline

   run_model_pipeline previously called the non-persistent check_rate_limit
   and increment_counter helpers, so db::record_model_daily_usage was never
   invoked during generation and server restarts still reset daily quotas.

   - Switch run_model_pipeline to check_rate_limit_persistent and
     increment_counter_persistent
   - Add regression test covering reload of persisted counters
   ```
3. *(Optional, falls geändert)* **Direct `ModelOption` in `xhigh` SSE path:**
   ```text
   fix(summary): pass active ModelOption into xhigh SSE path

   Avoid looking up pricing from get_default_models() so custom
   MODELS_CONFIG_PATH entries and newly added xhigh models are billed
   using the active catalog option.
   ```
4. *(Optional, falls Lücken gefunden)* **Release-Workflow:**
   ```text
   ci(release): ensure changelog notes render above release artifacts

   <Kurze Beschreibung der konkret behobenen Lücke in release.yml / scripts/>
   ```
5. **Plan, Changelog-Einträge, Walkthrough & Aufwands-Protokoll:**
   ```text
   docs(plan): add 2026-12-22 update plan, walkthrough, and effort log

   Document the AI Studio quota audit, production backup YouTube title
   backfill statistics, verification results, architectural decisions,
   and session effort metrics under plan/20261222_01_update/.
   ```
   *(Die Einträge unter `## [Unreleased]` in `CHANGELOG.md` können zusammen mit den Code-Commits oder in einem eigenen `docs(changelog): ...`-Commit landen — Hauptsache, sie stehen **vor** dem Lauf von `./scripts/release.sh` in `## [Unreleased]`!)*
6. **Release-Commit (automatisch durch `./scripts/release.sh`):**
   * `chore(release): 1.12.0` (bzw. `1.11.1`) mit Tag `v1.12.0` (bzw. `v1.11.1`).

**Niemals committen:** `summaries_20261222.db.zst`, `/tmp/summaries_20261222.db`, `*.db-wal`, `*.db-shm`, `.env`, `RELEASE_NOTES.md`, API-Keys.

---

## 5. Finale Checkliste (Definition of Done)

- [ ] `/workspace/src/rs-summarizer/summaries_20261222.db.zst` unverändert; `/tmp/summaries_20261222.db` nach Auswertung gelöscht.
- [ ] YouTube-Titel-Backfill-Zahlen sauber ermittelt (eindeutige URLs vs. Zeilen, Zeitraum vor/ab `2026-10-24`, `title_fetch_budget`-Versuche, Restbestand, `model_daily_usage`-Check).
- [ ] `Gemini Helium` gegen Live-API/Doku verifiziert und entweder sauber integriert (1:1 in `config/models.json`, `src/state.rs`, `src/tasks.rs`, `src/services/summary.rs`, Tests, Docs) oder begründet nicht blind eingetragen.
- [ ] `AUTO_MODEL` bleibt `gemini-3.5-flash-lite`; `Gemini Embedding 2` nicht aktiviert; Gemma nicht in automatischen Fallback-Ketten; Hetzner-Modelle in allen Gemini-Ketten.
- [ ] `src/tasks.rs::run_model_pipeline` nutzt `check_rate_limit_persistent` / `increment_counter_persistent` + Regressionstest grün.
- [ ] `CHANGELOG.md`, `scripts/extract-changelog.sh`, `scripts/release.sh`, `scripts/release-check.sh`, `.github/workflows/release.yml`, `staging/` und `README.md` verifiziert (Release-Notes erscheinen **über** den Artefakten).
- [ ] `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` und `./scripts/release-check.sh` ohne Warnings/Fehler bestanden.
- [ ] `plan/20261222_01_update/walkthrough.md` (Deutsch, Mermaid, Codebeispiele, 4 Pflichtabschnitte, Dockerfile-Pakete) erstellt; `plan/20261024_01_titles/walkthrough.md` unangetastet.
- [ ] `plan/20261222_01_update/plan_effort.md` ehrlich ausgefüllt.
- [ ] Alle Commits im Format Conventional Commits mit Body; Release via `./scripts/release.sh` erstellt (bzw. Blocker transparent dokumentiert).
- [ ] `git status` sauber; keine Secrets, Dumps oder temporären Dateien eingecheckt.
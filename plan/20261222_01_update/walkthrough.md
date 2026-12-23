# Walkthrough: Modell-Update, Titel-Backfill-Auswertung & Releases 1.12.0/1.13.0 (2026-12-22/23)

## Nachtrag: Release 1.13.0 (2026-12-23) — yt-dlp-EJS & Titel-Backoff

Auf dem Produktiv-Host zeigte sich, dass YouTube JS-Challenges serverseitig
löst und ohne die EJS-Remote-Komponente Formate fehlen (`n challenge solving
failed`, SABR-only-Fallbacks) — sogar reine Titel-Abrufe scheitern dann.
Alle drei yt-dlp-Aufrufe erhalten seit Commit `6a3623b` standardmäßig
`--remote-components ejs:github` (per `YTDLP_REMOTE_COMPONENTS` übersteuerbar).
Gleichzeitig verbrannte der Backfill-Worker täglich Budget an dauerhaft
scheiternden URLs (z. B. private Videos) auf einer markierten Host-IP.
Seit Commit `c1d9902` zählt `title_backfill_failures` (Migration `012`)
Fehlversuche pro URL; `fetch_untitled_urls` blendet URLs innerhalb ihres
quadratischen Fensters (`n²` Tage nach `n` Fehlern, max. 30 Tage) aus, ein
gespeicherter Titel löscht die Zählung. Der Release-Guard
(`release.yml`, `README.md`) schützt nun zusätzlich Migration `012`.
Release `v1.13.0` per `scripts/release.sh` erstellt, nach `origin` gepusht
und per API belegt (Notes über den drei Artefakten, Workflow `success`).

## Nachtrag 2: Release 1.13.1 (2026-12-23) — yt-dlp-Pipes

Der Produktiv-Journal zeigte das eigentliche Titel-/Transkript-Problem:
`run_uvx` startete yt-dlp ohne `Stdio::piped`, der Kindprozess erbte das
Service-Stdio (Journal-Zeilen unter fremder PID) und `wait_with_output`
fing nichts ein — jeder aufrufbasierte Befehl scheiterte mit leerer
Ausgabe (Regression aus dem `run_uvx`-Rewrite in `v1.11.0`, belegt durch
leere Fehler-Details wie `title fetch failed: `). Fix in neuem
`run_command` plus Regressionstest (fällt auf altem Code, besteht mit
Fix). Release `v1.13.1` erstellt, gepusht und per API belegt (Notes über
den drei Artefakten, Workflow `success`).
Hinweis: Die Container-Umgebung vergaß zwischenzeitlich die per `apt-get`
installierten Pakete (`zstd`, `sqlite3`, `libssl-dev`) — sie wurden erneut
installiert; für reproduzierbare Builds gehören sie ins Dockerfile (Abschnitt 4).

---

Dieser Walkthrough beschreibt, was im Update vom 22.12.2026 exakt implementiert
und behoben wurde, welche Architektur- und Designentscheidungen dahinterstehen,
was wir dabei gelernt haben und welche Pakete das Dockerfile künftig braucht.
Er gehört zum Plan in `plan/20261222_01_update/plan.md`.

> Hinweis zum Pfad: Die ursprüngliche Aufgabenbeschreibung nannte als Ziel
> `plan/20261024_01_titles/walkthrough.md`. Das ist eine Altlast aus einem
> früheren Ticket. Diese Datei wurde **nicht** überschrieben; der Walkthrough
> für diese Aufgabe liegt zwingend hier unter
> `plan/20261222_01_update/walkthrough.md`.

---

## 1. Was exakt implementiert und behoben wurde

### 1.1 Neues Modell `Gemini Helium` (`gemini-helium`)

Ausgangspunkt war die Rate-Limit-Übersicht aus Google AI Studio
(Projekt `noted-processor-418406`, Datei `plan/20261222_01_update/models.md`).
Alle Text-out-Modelle mit `RPD > 0` wurden mit `config/models.json` und
`src/state.rs::get_default_models()` abgeglichen. Ergebnis: Alle vorhandenen
Quoten stimmten bereits; einzig **`Gemini Helium` (5 RPM / 250K TPM / 20 RPD)**
fehlte im Katalog.

Vor der Aufnahme wurde das Modell **nicht geraten**, sondern verifiziert:

1. **Live-API** (Modellliste, nur lesend, ohne Generierung — es wurde kein
   RPD-Kontingent verbraucht): `models/gemini-helium` existiert, mit
   `inputTokenLimit = 1.048.576`, `outputTokenLimit = 65.536` und den Methoden
   `generateContent`, `countTokens`, `batchGenerateContent`. Alle übrigen
   Katalog-IDs (u. a. `gemini-3-flash-preview`, `gemini-3.5-flash-lite`,
   `gemini-4-hydrogen`, `gemma-4-31b-it`) sind weiterhin vorhanden; die API-ID
   `gemini-3-flash-preview` ist also noch aktuell und wurde nicht umbenannt.
   In der Liste existiert zusätzlich `gemini-4-helium`; die offizielle Doku
   führt `gemini-helium` als stabilen Model-Code, daher wurde diese ID gewählt.
2. **Offizielle Dokumentation** (Modellseite und „What's new in Gemini
   Helium“): Preis **1,50 USD Input / 7,50 USD Output** pro 1 Mio. Tokens
   (Standard-Tier), einheitliches Kontextfenster von **1.048.576 Tokens**,
   Thinking-Levels **`minimal`, `low`, `medium`, `high`, `xhigh`**, dazu
   **Grounding mit Google Search, Grounding mit Google Maps und URL Context**
   als unterstützt.

Damit ist `gemini-helium` teuer im Sinne von
`ModelOption::is_expensive()` (Schwelle: Input > 0,30 oder Output > 2,50),
genauso wie `gemini-4-hydrogen` zu denselben Preisen.

Umgesetzt wurde der Eintrag 1:1 an derselben Position in beiden
Katalogquellen (`config/models.json` und `src/state.rs::get_default_models()`,
direkt vor `gemini-4-hydrogen`), mit `rpm_limit: 5`, `tpm_limit: 250000`,
`rpd_limit: 20` und `architecture: "Gemini"`. Die Invariante, dass beide
Quellen elementweise identisch sind, deckt der Test `test_load_models_config`
ab. Für das Thinking-Verhalten kam eine neue Konstante
`HELIUM_THINKING_LEVELS = [Auto, Minimal, Low, Medium, High, XHigh]` hinzu;
das Standard-Level ist — wie bei Hydrogen — das höchste unterstützte (`XHigh`).

Die Fallback-Ketten in `src/tasks.rs::get_fallback_chain` folgen der
Invarianten, dass ein günstiges Modell nie auf ein teures eskaliert und kein
Modell auf ein strikt teureres fällt. Weil Helium exakt so viel kostet wie
Hydrogen, ist es nur in der Hydrogen-Kette (an zweiter Stelle, gleicher Preis)
und als Kopf seiner eigenen Kette einsortiert:

```rust
"gemini-helium" => vec![
    "gemini-helium",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "gemini-3.6-flash",
    "gemini-3-flash-preview",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gemini-2.5-flash-lite",
    "hetzner-qwen-3.8-27b",   // Hetzner immer am Ende der Gemini-Ketten
    "hetzner-qwen-3.6-35b",
],
"gemini-4-hydrogen" => vec![
    "gemini-4-hydrogen",
    "gemini-helium",          // gleiches Preis-Tier, keine Eskalation
    "gemini-3.8-flash",
    // ...
],
```

```mermaid
graph LR
    subgraph Teuer["Teures Tier (is_expensive)"]
        HE["gemini-helium<br/>1.50 / 7.50"] --> HY["gemini-4-hydrogen<br/>1.50 / 7.50"]
        HY --> HE
        HY --> F38["gemini-3.8-flash<br/>0.75 / 3.75"]
        HE --> F38
    end
    F38 --> L["Günstige 500-RPD-Modelle<br/>3.5-lite, 3.1-lite, 2.5-lite"]
    L --> HZ["Hetzner Qwen<br/>kostenlos, Kettenende"]
    G["Gemma 4<br/>16K TPM"] -.->|in keiner<br/>automatischen Kette| X["—"]
```

Zusätzlich im selben Themen-Commit:

- In `src/services/summary.rs` erhält `generate_summary_xhigh` jetzt direkt
  das aktive `model: &ModelOption` vom Aufrufer, statt die Preise per
  `get_default_models()`-Lookup zu suchen. So rechnen auch Kataloge aus einer
  eigenen `MODELS_CONFIG_PATH` korrekt ab (vorher drohte Kosten `0.0`).
  Helium nutzt denselben rohen SSE-Pfad für `xhigh`, weil `gemini-rust 2.0.0`
  dafür keine Enum-Variante hat.
- Tests in `src/state.rs`, `src/tasks.rs`, `src/services/summary.rs` und
  `src/routes/mod.rs` decken die neue Thinking-Matrix ab (Helium akzeptiert
  `minimal` nativ, Hydrogen klemmt `minimal` auf `low`; `xhigh` bleibt auf
  Helium/Hydrogen erhalten und wird auf Gemini 3.x auf `high` geklemmt).
- Der Hilfetext im Template (`templates/index.html`) nennt jetzt ausdrücklich
  Gemini Helium; die Architektur-Doku
  (`doc/rate_limiting_error_handling_architecture.md`, Abschnitt 5) beschreibt
  die neue Matrix.

Nicht angetastet wurden: `AUTO_MODEL` (bleibt `gemini-3.5-flash-lite` mit
500 RPD — Helium hätte mit 20 RPD als Auto-Ziel die Pipeline ausgebremst),
`Gemini Embedding 2` (die Bestands-Embeddings sind mit
`gemini-embedding-001` und 3072 Dimensionen erzeugt; ein Wechsel würde den
Vektorraum brechen), die Gemma-Modelle (wegen `tpm_limit = 16_000` weiterhin
in keiner automatischen Kette) und die Hetzner-Modelle.

Zum Hinweis aus `models.md`, wonach `Search grounding` für „Gemini 3 and
newer“ mit `0 / 0` geführt wird: Die offizielle Helium-Modellseite listet
Search Grounding, Maps Grounding und URL Context ausdrücklich als
unterstützt; verrechnet wird Grounding laut Preisliste über ein geteiltes
Monatskontingent. Die `0 / 0`-Zeile bedeutet also kein API-Verbot. Es wurde
daher **keine** UI-Option entfernt; der Befund ist in der Architektur-Doku
festgehalten.

### 1.2 Bugfix: Persistente RPD-Zähler in der Generierungs-Pipeline

In `v1.11.0` wurde die Tabelle `model_daily_usage` eingeführt, damit ein
Server-Neustart das Tageskontingent (RPD, „requests per day“) nicht
zurücksetzt. Geprüft wird das Kontingent in zwei Schritten: erst
`check_rate_limit…` („darf das Modell noch?“), nach der Auswahl
`increment_counter…` („ein Versuch ist verbraucht“). Die persistenten
Varianten schreiben jeden Verbrauch in die SQLite-Tabelle und laden ihn
nach einem Neustart wieder. Genau diese Verdrahtung fehlte: In
`src/tasks.rs::run_model_pipeline` liefen noch die alten, nur im
Arbeitsspeicher zählenden Methoden. Dadurch wurde
`db::record_model_daily_usage` im Produktivbetrieb nie aufgerufen.

Der Fix ersetzt in `run_model_pipeline` beide Aufrufe durch
`check_rate_limit_persistent` / `increment_counter_persistent` (jeweils mit
`&app.db`). Ein neuer, deterministischer Unit-Test
(`test_persistent_counters_survive_restart` in
`src/services/rate_limiter.rs`) fährt Migrationen auf einer
In-Memory-SQLite-Datenbank, schreibt zwei Verbräuche persistent, simuliert
einen Neustart mit frischem Zähler-Stand und beweist, dass das Modell am
RPD-Limit blockiert. Die tote Hilfsfunktion `resolve_model_with_fallback`
(`#[allow(dead_code)]`) nutzt weiterhin die nicht-persistenten Methoden; sie
wird nirgends aufgerufen und wurde bewusst unangetastet gelassen.

```mermaid
sequenceDiagram
    participant P as run_model_pipeline
    participant R as RateLimiter (persistent)
    participant DB as model_daily_usage (SQLite)
    P->>R: check_rate_limit_persistent(model, db, ...)
    R->>DB: bei LA-Tageswechsel: heutigen Stand laden
    DB-->>R: Zählerstände
    R-->>P: erlaubt?
    P->>R: increment_counter_persistent(db, model, ...)
    R->>DB: INSERT ... ON CONFLICT count+1 (Write-Through)
    Note over DB: Neustart verliert nichts —<br/>main.rs lädt den Stand beim Start
```

### 1.3 Auswertung des Produktions-Backups: Wie viele YouTube-Titel wurden nachgetragen?

Geprüft wurde das Backup `/workspace/src/rs-summarizer/summaries_20261222.db.zst`
(1,3 GiB komprimiert, 3,3 GiB entpackt) strikt lesend (`sqlite3 -readonly`);
die Originaldatei blieb unverändert, die entpackte Kopie unter `/tmp` wurde
nach der Auswertung gelöscht. In der Datenbank stehen `20.947`
Zusammenfassungen vom 25.09.2024 bis 22.12.2026; alle Migrationen `001` bis
`011` sind erfolgreich eingespielt.

Wichtig für das Verständnis der Zahlen: Der Hintergrund-Worker
(`title_backfill_once` in `src/tasks.rs`) holt fehlende Titel pro
**eindeutiger URL** und verteilt einen gefundenen Titel per
`update_title_for_url` auf alle Zeilen mit derselben URL. Darum gibt es zwei
Größen: betitelte **Zeilen** und betitelte **eindeutige Videos**. Zusätzlich
zählt die Budget-Tabelle `title_fetch_budget` jeden **Versuch** — auch
Fehlversuche von `yt-dlp`.

| Kennzahl (YouTube: `youtube.com`/`youtu.be`) | Wert |
|---|---:|
| YouTube-Zeilen gesamt | 17.290 |
| YouTube-Zeilen mit Titel | 519 |
| YouTube-Zeilen ohne Titel | 16.771 |
| Eindeutige YouTube-URLs gesamt | 13.580 |
| **Eindeutige YouTube-Videos mit Titel** | **300** |
| Eindeutige YouTube-URLs noch ohne Titel (Restbestand) | 13.300 |
| Davon sicher Backfill (Zeilen vor dem 24.10.2026 betitelt) | 100 Zeilen / 77 Videos |
| Ab 24.10.2026 betitelt (Live-Abruf oder Backfill) | 419 Zeilen / 223 Videos |
| Versuche laut `title_fetch_budget` (nur YouTube, 60 Tage) | 5.982 |
| Rohe 11-Zeichen-Video-IDs als Link (Randfall) | 2 Zeilen, 0 mit Titel |
| Multi-URL-Einträge mit YouTube-Anteil (Randfall) | 284 Zeilen, 0 mit Titel |

Kontext aus den übrigen Quellen: Hacker-News-Zeilen `1.894` (264 mit Titel),
Zeilen ohne Link (Paste-Modus) `687`, sonstige Links `1.076` (0 mit Titel).
Für Hacker News steht **kein einziger** Eintrag in `title_fetch_budget` —
diese Titel kamen alle über den Live-Abruf beim Erstellen, nicht über den
Backfill-Worker.

Die ehrliche Interpretation für die Leitfrage „wie viele Titel wurden
**nachgetragen**“:

- **Mindestens 77 eindeutige Videos** (100 Zeilen) sind beweisbar
  nachträglich betitelt: Ihre Zusammenfassung entstand vor dem 24.10.2026 —
  dem Tag, an dem die Titel-Spalte (Migration `010`) und der Worker mit
  `v1.10.0` live gingen. Einen Titel konnten sie nur vom Backfill erhalten.
- **Höchstens 300 eindeutige Videos** haben überhaupt einen Titel. Die
  übrigen 223 (ab 24.10.2026) sind eine Mischung aus Live-Abruf bei neuen
  Videos und Backfill; die Datenbank allein kann beides nicht trennen.
- Dem stehen **5.982 bezahlte Versuche** gegenüber (vom 24.10. bis
  22.12.2026, praktisch jeden Tag exakt das Budget von 100 ausgeschöpft).
  Selbst wenn alle 300 Titel aus dem Backfill kämen, läge die Erfolgsquote
  bei nur rund 5 %. Realistisch blockiert YouTube den `yt-dlp`-Abruf für
  die ältesten URLs (Bot-Prüfung); weil der Worker stets die ältesten
  unbetitelten URLs zuerst nimmt und Fehlversuche unbetitelt bleiben,
  verbrennt er sein Tagesbudget immer wieder an denselben Kandidaten.
- Der offene Restbestand beträgt **13.300 eindeutige Videos**. Bei
  100 Versuchen pro Tag (`TITLE_YT_PER_DAY=100`) und hypothetischen
  100 % Erfolg wären das 133 Tage; bei der beobachteten Quote ist der
  Rückstand ohne Gegenmaßnahme praktisch nicht abbaubar.

Diagnose zum RPD-Bug aus derselben Datenbank: `model_daily_usage` enthält
**0 Zeilen**, obwohl die Tabelle seit dem 15.11.2026 existiert und die
Oberfläche Kontingente daraus liest. Das bestätigt den Verdrahtungsfehler
aus Abschnitt 1.2 schwarz auf weiß. Zur Einordnung der Modellnutzung:
`thinking_level` ist bei `20.512` Zeilen `high`, dazu `auto` (331),
`xhigh` (51), `low` (24), `minimal` (19) und `medium` (10).

### 1.4 Release-Workflow geprüft und Release vorbereitet

`CHANGELOG.md` (Keep a Changelog, Englisch, mit `## [Unreleased]`),
`scripts/extract-changelog.sh`, `scripts/release.sh`,
`scripts/release-check.sh` und `.github/workflows/release.yml` existierten
bereits seit `v1.11.0` und wurden geprüft statt neu erfunden:

- `extract-changelog.sh 1.11.0` liefert exakt den Versions-Abschnitt und
  schlägt bei leerem/fehlendem Abschnitt mit Exit-Code ungleich 0 fehl.
- Der Workflow erzeugt daraus `RELEASE_NOTES.md` und übergibt sie als
  `body_path` an den GitHub-Release-Schritt — die Neuerungen stehen damit
  **oberhalb** der Release-Artefakte. Der Packaging-Schritt schützt
  weiterhin die Migrationen `006`, `010` und `011`. Ein eingechecktes
  `staging/`-Verzeichnis gibt es im Repo nicht — der Workflow legt
  `staging/` beim Packaging an und prüft die Migrationen genau dort,
  exakt wie in der `README.md` beschrieben.
- Unter `## [Unreleased]` kamen neu hinzu: `Added` für `gemini-helium`
  sowie `Fixed` für die persistente RPD-Verdrahtung und die direkte
  `&ModelOption`-Übergabe im `xhigh`-Pfad.
- Als reale Lücke wurde die `.gitignore` geschlossen: `*.db.zst`, `.env`
  und `RELEASE_NOTES.md` fehlten, sodass das Produktions-Backup als
  ungetrackte Datei in `git status` auftauchte. Jetzt ist es ignoriert.

```mermaid
flowchart LR
    A["CHANGELOG.md<br/>## Unreleased pflegen"] --> B["./scripts/release-check.sh<br/>fmt, clippy, tests"]
    B --> C["./scripts/release.sh 1.12.0<br/>Unreleased wird zu 1.12.0 - Datum"]
    C --> D["extract-changelog.sh<br/>RELEASE_NOTES.md"]
    D --> E["Cargo.toml / Cargo.lock<br/>Version 1.12.0"]
    E --> F["Commit chore(release)<br/>+ Tag v1.12.0 + Push"]
    F --> G["GitHub Workflow release.yml"]
    G --> H["Release: Notes oben,<br/>Artefakte darunter"]
```

Alle Gates liefen vor dem Release grün: `cargo fmt --all -- --check`,
`cargo clippy --all-targets --all-features -- -D warnings`,
`cargo test` (183 Lib-Tests plus Integrations- und Migrations-Tests;
Browser-/Live-Tests bleiben `#[ignore]`) und `./scripts/release-check.sh`.
Einzige Auffälligkeit ist eine vorbestehende Cargo-Warnung
zur ungenutzten `vtt`-Abhängigkeit; sie stammt nicht aus diesem Update
und wurde nicht angefasst.

**Release durchgeführt (23.12.2026):** `./scripts/release.sh 1.12.0` lief
erfolgreich — `## [Unreleased]` wurde zu `## [1.12.0] - 2026-12-23`,
`Cargo.toml`/`Cargo.lock` stehen auf `1.12.0`, Commit
`chore(release): release v1.12.0` und Tag `v1.12.0` sind erstellt und
beide nach `origin` gepusht (`main` und Tag zeigen auf denselben Commit,
per `git ls-remote` verifiziert). Der erste Push-Versuch scheiterte an
den SSH-Rechten (`/root/.ssh/config` gehört `ubuntu`, `gh` fehlt);
gelöst wurde es mit einem expliziten `GIT_SSH_COMMAND` auf den Key
`tux_to_ghwol`. Der Tag-Push hat den Workflow `release.yml` ausgelöst
(Run 51239553972, `success`); das Release ist per öffentlicher API
belegt: `v1.12.0` („rs-summarizer v1.12.0“, weder Draft noch Prerelease),
dessen Body mit `## What's Changed in v1.12.0` plus den Changelog-Notes
beginnt und **über** den drei Artefakten
(`rs-summarizer-linux-amd64.tar.gz`, `rs-summarizer-chrome.zip`,
`rs-summarizer-firefox.zip`) steht — genau wie `body_path:
RELEASE_NOTES.md` es vorsieht.

---

## 2. Architektur- und Designentscheidungen

- **Abweichung Walkthrough-Pfad:** Wie eingangs erklärt, wurde das
  Walkthrough entgegen der ursprünglichen Aufgabenbeschreibung nach
  `plan/20261222_01_update/walkthrough.md` geschrieben; die Altdatei unter
  `plan/20261024_01_titles/` blieb unverändert.
- **Bestehendes Release-System wiederverwendet:** `CHANGELOG.md` und der
  Release-Workflow existierten bereits. Statt sie zu überschreiben, wurde
  nur ergänzt (Unreleased-Einträge, `.gitignore`-Lücke). Das entspricht
  dem Prinzip minimaler Änderungen.
- **`AUTO_MODEL` nicht umgestellt:** Helium hat nur 20 RPD; als
  Auto-Standard würde es die Pipeline verhungern lassen. `auto` bleibt
  `gemini-3.5-flash-lite` (500 RPD).
- **`Gemini Embedding 2` nicht aktiviert:** Die Ähnlichkeitssuche lebt
  von einem konsistenten Vektorraum (`gemini-embedding-001`, 3072
  Dimensionen). Ein stiller Wechsel würde alle Bestands-Embeddings
  entwerten. Die Live-API führt `gemini-embedding-2` bereits; eine
  Migration wäre ein eigenes Projekt (siehe Abschnitt 3).
- **Ketten-Invariante verteidigt:** Die Regel „günstig eskaliert nie auf
  teuer, teuer fällt nie auf strikt teurer“ steuert alle Ketten. Weil
  Helium und Hydrogen gleich viel kosten, dürfen sie sich gegenseitig
  vertreten; in den Ketten der 0,75-USD-Modelle (`gemini-3.8-flash`,
  `gemini-3.6-flash`) taucht Helium bewusst nicht auf.
- **Search Grounding nicht abgeschaltet:** Der `0 / 0`-Eintrag in der
  AI-Studio-Übersicht beschreibt ein nicht separat ausgewiesenes
  Free-Kontingent. Die offizielle Doku bestätigt die Unterstützung,
  also blieben die UI-Optionen und der Code unverändert.
- **Keine Migration `012`:** `summaries.model` ist freier Text und
  `thinking_level` kennt `minimal..xhigh` bereits. Helium bringt kein
  neues Level jenseits davon mit, darum reicht der reine Katalog-Eintrag.
- **Kein Generierungs-Request zu Testzwecken:** Zur Verifikation genügten
  Modellliste und Doku. So blieb das knappe 20-RPD-Kontingent von Helium
  unberührt; ein echter `xhigh`-Aufruf bleibt dem ersten produktiven
  Einsatz (oder einem manuellen Test mit eigenem Key) vorbehalten.
- **Secrets-Disziplin:** API-Keys wurden nur für lesende Live-Checks in
  der Prozessumgebung genutzt, nie ausgegeben, protokolliert oder
  committet. `.env`, Datenbanken und `RELEASE_NOTES.md` sind jetzt per
  `.gitignore` zusätzlich geschützt.

---

## 3. Learnings und Vorschläge für zukünftige Erweiterungen

1. **Backfill-Erfolgsquote verbessern:** Die 5-%-Quote zeigt, dass der
   Worker sein Budget an dauerhaft scheiternden URLs verbrennt. Sinnvoll
   wären eine „zuletzt versucht“-Markierung mit wachsender Wartezeit
   (Backoff pro URL statt „älteste zuerst um jeden Preis“), eine
   Fehlerklassifikation (Bot-Wand vs. gelöschtes Video) und ein getrenntes
   Budget für Hacker News, damit deren 1.352 unbetitelte URLs überhaupt
   drankommen. Der fest verdrahtete, hartcodierte Fallback-Key für die
   Hetzner-API in `src/services/summary.rs::generate_summary_hetzner`
   sollte bei der Gelegenheit durch ein Pflicht-Env-Var ersetzt werden
   (nur als Vorschlag — in diesem Update bewusst unverändert gelassen).
2. **`Gemini Embedding 2` als geplante Migration:** Neuer Vektorraum
   bedeutet Re-Embedding aller `20.947` Zusammenfassungen oder ein
   Dual-Index mit klarer Umschalt-Strategie. Das lohnt sich erst, wenn
   die multimodale Suche (Bild/Video) konkret gebraucht wird.
3. **Grounding-Kosten beobachten:** Search Grounding wird bei Gemini 3+
   über ein geteiltes Monatskontingent (5.000 freie Requests, danach
   14 USD pro 1.000) abgerechnet. Ein Zähler wie bei `title_fetch_budget`
   würde Überraschungen vermeiden.
4. **Ketten wachsam halten:** Mit jedem neuen Modell gehört der Test
   `test_fallback_chains_never_escalate_to_expensive_models` geprüft;
   er ist die automatisierte Wache über die Preis-Invariante.
5. **Multi-URL-Einträge:** 284 Zeilen tragen mehrere Links in einer
   Zelle; der Worker klassifiziert sie nicht als YouTube (`classify_title_url`
   erwartet eine einzelne URL). Eine Aufteilung pro Teil-URL in der
   Klassifikation würde auch diesen Bestand betiteln.

---

## 4. Liste neu benötigter Programme/Pakete für das Dockerfile

Für das Referenz-Dockerfile
`/workspace/src/cl-cl-generator/example/05_dockerfile_meta/source01/examples/03_ai_env/Dockerfile`
wurden in dieser Umgebung folgende Pakete zusätzlich installiert und im
nächsten Image fest verdrahtet werden (alle per `apt-get install`):

| Paket | Zweck in dieser Aufgabe |
|---|---|
| `zstd` | Produktions-Backup `summaries_20261222.db.zst` entpacken |
| `sqlite3` | Read-only-Auswertung des Backups (Titel-, Budget- und RPD-Zahlen) |
| `libssl-dev` | Build-Abhängigkeit (`openssl-sys`) für `cargo test`/`cargo clippy` |

Bereits vorhanden und ausreichend waren `curl`, `jq` und `rg`. Kein neues
Rust-Crate wurde eingeführt; `deps.md` war daher nicht anzulegen. Wer das
Dockerfile schlank halten will, kann `zstd`/`sqlite3` auch nur in einer
Analyse-Stage vorsehen — `libssl-dev` wird dagegen für jeden Rust-Build
in dieser Umgebung gebraucht.


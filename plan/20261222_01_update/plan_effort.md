# Aufwands-Protokoll: Session zum Update 2026-12-22 (`rs-summarizer`)

Ehrlichkeitsregel: Es werden nur real vom Runtime-Harness bereitgestellte
Werte übernommen. Nicht zugängliche Metriken sind ausdrücklich als
`nicht vom Harness offengelegt` markiert — es wurde nichts geschätzt
oder erfunden.

| Metrik | Wert |
|---|---|
| Gesamt-Tokens (Harness-Anzeige `tokens_used`, Stand bei Erstellung dieses Dokuments) | ca. 14,4 Mio. |
| Davon Input-Tokens | nicht vom Harness offengelegt |
| Davon Output-Tokens | nicht vom Harness offengelegt |
| Davon Cached-Tokens | nicht vom Harness offengelegt |
| Anzahl Turns | nicht vom Harness offengelegt (nicht mitgezählt) |
| Anzahl Subagents | 0 (keine Subagents gestartet; alle Arbeit lief in der Hauptsession) |
| Neu installierte Systempakete | `zstd`, `sqlite3`, `libssl-dev` |
| Live-API-Aufrufe | 2 lesende Modell-Abrufe (Liste + Detail), 0 Generierungen |

Hinweis: Die Gesamt-Tokenzahl stammt aus der Fortschrittsanzeige des
Harness zum Zeitpunkt der Dokumenterstellung und wächst bis zum
Sitzungsende weiter; der Endstand ist diesem Dokument nicht zu entnehmen.

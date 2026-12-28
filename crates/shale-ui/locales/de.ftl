# Machine-written translation. It needs review by a native speaker.

## Shared

online = Online
name-with-hint = { $name } ({ $hint })
new-chat = Neuer Chat
new-folder = Neuer Ordner
rename = Umbenennen
appearance-dark = Dunkel
appearance-light = Hell
reset = Zurücksetzen

## Relative time

time-now = jetzt
time-minutes = { $count } Min.
time-hours = { $count } Std.
time-days = { $count } T.

## Workspace modes

mode-chat = Chat
mode-arena = Arena
mode-settings = Einstellungen

## Title bar

titlebar-toggle-sidebar = Seitenleiste ein- oder ausblenden
titlebar-mode-switcher = Arbeitsmodus wechseln
titlebar-open-quick-ask = Schnellfrage öffnen
titlebar-quick-ask = Schnellfrage
titlebar-shortcuts = Tastenkürzel
titlebar-toggle-theme = Farbschema wechseln
titlebar-toggle-theme-tip = Zwischen dunklem und hellem Farbschema wechseln
titlebar-toggle-inspector = Inspektor ein- oder ausblenden
titlebar-open-settings = Einstellungen öffnen

## Sidebar

sidebar-collapsed = Eingeklappte Seitenleiste
sidebar-label = Chat-Seitenleiste
sidebar-list = Chats
sidebar-new-chat = Neuer Chat
sidebar-search-all = Alle Chats durchsuchen
sidebar-arena-mode = Arena-Modus
sidebar-filter = Chats filtern
sidebar-this-month = Dieser Monat
sidebar-spend = Monatliche Ausgaben: { $spent } / { $budget } ({ $percent }, { $status })
sidebar-spend-ok = in Ordnung
sidebar-spend-warning = Warnung
sidebar-spend-over = Budget überschritten
sidebar-pinned = ANGEHEFTET
sidebar-folders = ORDNER
sidebar-folders-label = Ordner
sidebar-today = HEUTE
sidebar-yesterday = GESTERN
sidebar-create-folder = Neuen Ordner anlegen
sidebar-folder-name = Name des neuen Ordners
sidebar-create-folder-confirm = Anlegen des Ordners bestätigen
sidebar-create-folder-cancel = Anlegen des Ordners abbrechen
sidebar-add-folder = Ordner hinzufügen
sidebar-rename-folder = Ordner umbenennen
sidebar-rename-folder-confirm = Neuen Ordnernamen bestätigen
sidebar-rename-folder-index = Ordner { $name } umbenennen
sidebar-delete-folder-index = Ordner { $name } löschen
sidebar-rename-chat = Chat umbenennen
sidebar-rename-chat-save = Namen speichern
sidebar-rename-chat-cancel = Umbenennen abbrechen
sidebar-thread-actions = Aktionen für Chat { $name }
sidebar-pin = Anheften
sidebar-unpin = Lösen
sidebar-fork = Chat duplizieren
sidebar-open-window = In neuem Fenster öffnen
sidebar-delete-chat = Chat löschen
sidebar-delete-chat-name = Chat { $name } löschen
sidebar-delete-chat-tip = Chat { $name } und seine Verzweigungen löschen
sidebar-unfile = Aus Ordner entfernen
sidebar-unfile-name = Aus Ordner { $name } entfernen
sidebar-empty = Noch keine Chats
sidebar-empty-hint = Beginne einen mit „Neuer Chat“. Deine Chats werden hier aufgelistet.
sidebar-no-matches = Kein Chat passt zu „{ $query }“
sidebar-no-matches-hint = Dieses Feld filtert Titel. Um den Text von Nachrichten zu durchsuchen, wähle „Search chats“ in der Befehlspalette (Command Palette).
sidebar-clear-search = Suche leeren

## Input placeholders

placeholder-search = Suchen
placeholder-composer = Stell eine beliebige Frage
placeholder-arena-composer = Einen Prompt an alle Arena-Spalten senden…
placeholder-quick-ask = Frag Shale…
placeholder-palette = Befehl, Modell, Vorlage oder Farbschema eingeben…
placeholder-model-filter = Modelle oder Anbieter filtern…
placeholder-global-search = Alle Chats durchsuchen…
placeholder-find = Im Chat suchen…
placeholder-folder-name = Ordnername…
placeholder-rename = Neuer Titel…

## Empty state

empty-label = Startseite für neue Chats
empty-title = Was bauen wir heute?
empty-subtitle = Lokal zuerst. Jedes Modell. Deine Schlüssel bleiben im Schlüsselbund des Systems.
empty-import = Chats importieren
empty-import-desc = ChatGPT, Claude, Cherry Studio, Chatbox und Open WebUI
empty-local = Lokale Modelle verbinden
empty-local-online =
    { $count ->
        [one] { $count } lokale Laufzeit online, bereit zum Chatten
       *[other] { $count } lokale Laufzeiten online, bereit zum Chatten
    }
empty-local-ollama = Ollama auf :11434 gefunden. Nach weiteren Laufzeiten suchen
empty-local-discover = Findet Ollama, LM Studio, vLLM und llama.cpp automatisch
empty-local-online-hint = online
empty-arena = Arena mit 4 Modellen starten
empty-arena-desc = Claude, GPT, Gemini und lokales Llama direkt vergleichen

## Settings navigation

settings-label = Einstellungsbereich
settings-content = Inhalt der Einstellungen
settings-nav-heading = EINSTELLUNGEN
settings-tab-general = Allgemein
settings-tab-providers = Anbieter
settings-tab-mcp = MCP-Server
settings-tab-appearance = Darstellung
settings-tab-presets = Vorlagen
settings-tab-prompts = Prompts
settings-tab-keybindings = Tastenkürzel
settings-tab-usage = Kosten
settings-tab-data = Daten

## Settings: General

general-subtitle = Senden von Nachrichten, Zeilendichte, Schriftgröße und datensparsame Updates.
general-language = Sprache
general-language-desc = Sprache der Oberfläche. Noch nicht übersetzte Teile erscheinen auf Englisch.
general-language-unreviewed = { $language } (nicht von Muttersprachlern geprüft)
general-send = Tastenkürzel zum Senden
general-send-desc = Lege fest, ob Enter sofort sendet oder eine neue Zeile einfügt.
general-send-with = { $shortcut } sendet
general-font-size = Schriftgröße der Oberfläche
general-font-size-desc = Derselbe Zoom wie unter „Darstellung“: Titelleiste, Seitenleiste, Navigation der Einstellungen, Nachrichten, Eingabefeld und Schaltflächen ({ $increase } / { $decrease } / { $reset }).
general-font-size-option = Schriftgröße { $size }px
general-density = Kompakte Zeilen
general-density-desc = Weniger Abstand in Seitenleiste, Nachrichten und Inspektor.
general-perf = Leistungsanzeige in der Titelleiste
general-perf-desc = Zeigt Speicherverbrauch und Bildrate live in der Titelleiste an.
general-timestamps = Uhrzeit der Nachrichten anzeigen
general-timestamps-desc = Zeigt die Sendezeit neben jeder Nachrichtenüberschrift an.
general-auto-title = Neue Chats automatisch benennen
general-auto-title-desc = Fasst deine erste Nachricht als kurzen Titel für die Seitenleiste zusammen.
general-auto-title-off = Aus
general-auto-title-active = Aktives Modell
general-auto-title-fast = Schnelles Hilfsmodell
general-response-wait = Auf die Antwort eines Modellservers warten
general-response-wait-desc = Bricht eine Anfrage ab, wenn der Server in dieser Zeit nicht mit der Antwort beginnt. Langsame lokale Modelle brauchen eventuell länger. Hat eine Antwort begonnen, wird sie weiterhin nach 60 Sekunden ohne Daten abgebrochen.
general-max-tool-rounds = Maximale Werkzeugrunden pro Zug
general-max-tool-rounds-desc = Maximale Anbieterrunden pro Zug bei Werkzeugaufrufen ({ $min }–{ $max }). Wird die Grenze erreicht, pausiert Shale und lässt dich mit einer weiteren Reihe fortfahren.
general-max-tool-rounds-dec = Maximale Werkzeugrunden verringern
general-max-tool-rounds-inc = Maximale Werkzeugrunden erhöhen
general-max-tool-rounds-value = Maximale Werkzeugrunden: { $count }
general-auto-context = Umgang mit dem Kontextlimit
general-auto-context-desc = Lege fest, was passiert, wenn ein Chat das Kontextfenster des Modells überschreitet. Automatisch komprimieren wiederholt die Anfrage außerdem einmal bei einem Kontextlängenfehler des Anbieters.
general-auto-context-off = Zuerst fragen
general-auto-context-compact = Automatisch komprimieren
general-auto-context-drop = Älteste weglassen
general-auto-compact-threshold = Schwelle für automatisches Komprimieren
general-auto-compact-threshold-desc = Beginnt mit dem Zusammenfassen früherer Runden, sobald die geschätzte Kontextnutzung diesen Anteil des Modellfensters erreicht.
general-updates-label = Softwareupdates
general-updates = Updates
general-updates-local = Noch nicht nach Updates gesucht
general-updates-local-desc = Keine Telemetrie im Hintergrund und keine automatische Suche nach Updates.
general-updates-check = Nach Updates suchen
general-updates-checking = GitHub-Releases werden geprüft (SHA-256-verifiziert)…
general-updates-current = Alles aktuell (Shale v{ $version } · SHA-256-verifizierter Releasekanal).
general-updates-found = Update verfügbar: Shale v{ $version } ({ $tag }).
general-updates-failed = Updatesuche fehlgeschlagen: { $message }
general-updates-available = Update verfügbar { $tag }
general-updates-release = Release { $tag }
general-updates-startup = Beim Start nach Updates suchen
general-updates-startup-desc = Standardmäßig aus. Prüft beim Start einmalig signierte GitHub-Releases, sofern kein rein lokales Preset aktiv ist.
general-updates-open-release = Release-Seite öffnen
general-updates-installer = Installationsdatei: { $name }
general-updates-copy-sha256 = SHA-256 kopieren
general-updates-download-verify = Herunterladen & prüfen
general-updates-cancel-download = Abbrechen
general-updates-downloading = Wird heruntergeladen…
general-updates-downloading-bytes = Wird heruntergeladen… { $received }
general-updates-downloading-progress = Wird heruntergeladen… { $received } / { $total }
general-updates-verifying = SHA-256 wird geprüft…
general-updates-verified = SHA-256 geprüft und gespeichert unter { $path }
general-updates-reveal-file = Datei anzeigen
general-updates-download-cancelled = Download abgebrochen.
general-updates-download-failed = Download fehlgeschlagen: { $message }

## Settings: Appearance

appearance-label = Darstellung und Farbschemata
appearance-subtitle = Farbschemata, Textgröße und Kontrast.
appearance-theme-tile = Farbschema { $name }
appearance-builtin = INTEGRIERTE FARBSCHEMATA ({ $count })
appearance-imported = IMPORTIERTE ZED-THEMES
appearance-import = Zed-Theme als JSON importieren
appearance-import-desc = Füge ein beliebiges Zed-Theme im JSON-Format ein, um es sofort anzuwenden.
appearance-import-input = JSON des Zed-Themes
appearance-import-apply = Zed-Theme anwenden
appearance-applied = Farbschema angewendet
appearance-applied-body = Aktives Farbschema: { $name }
appearance-invalid = Ungültiges Zed-Theme
appearance-typography-label = Schrift und Lesen
appearance-typography = Schrift und Lesen
appearance-typography-desc = Passe Textgröße, Codegröße, Zeilenhöhe und Zoom direkt an.
appearance-prose = Textgröße (12–20 px)
appearance-prose-dec = Text verkleinern
appearance-prose-inc = Text vergrößern
appearance-prose-value = Textgröße { $size }px
appearance-code = Codegröße (11–18 px)
appearance-code-dec = Code verkleinern
appearance-code-inc = Code vergrößern
appearance-code-value = Codegröße { $size }px
appearance-line-height = Zeilenhöhe ({ $min }–{ $max })
appearance-line-height-dec = Zeilenhöhe verringern
appearance-line-height-inc = Zeilenhöhe erhöhen
appearance-line-height-value = Zeilenhöhe { $value }
appearance-zoom = Zoom der Oberfläche ({ $increase } / { $decrease } / { $reset })
appearance-zoom-out = Verkleinern
appearance-zoom-in = Vergrößern
appearance-zoom-value = Zoom der Oberfläche { $percent }
appearance-zoom-reset = Zoom zurücksetzen
appearance-preview-label = Live-Vorschau der Schrift
appearance-preview = LIVE-VORSCHAU
appearance-preview-text = Die native Schrift skaliert stufenlos in Text, Überschriften und Inline-Code.
appearance-a11y-label = Einstellungen zur Barrierefreiheit
appearance-a11y = Barrierefreiheit
appearance-a11y-desc = Weniger Bewegung und gut sichtbare Fokusmarkierungen.
appearance-motion = Bewegung reduzieren
appearance-motion-desc = Schaltet Texteinblendung, Sparkline-Animation und federnde Bereiche ab.
appearance-focus = Fokusrahmen immer anzeigen
appearance-focus-desc = Zeichnet klare, kontrastreiche 2px-Rahmen um per Tastatur bedienbare Elemente.

## Schnellfrage-Verlauf

quick-ask-recent = Zuletzt
quick-ask-recent-label = Letzte Schnellfragen
quick-ask-undo = Rückgängig
quick-ask-dismissed = Geschlossen: { $prompt }
quick-ask-clear-history = Leeren
quick-ask-remove-entry = Aus Verlauf entfernen
quick-ask-promote-entry = Im vollständigen Chat öffnen
quick-ask-status-stopped = Gestoppt
quick-ask-status-error = Fehler
quick-ask-status-ended-early = Vorzeitig beendet

## Schema upgrade guard

schema-updated-restart-banner = Shale wurde aktualisiert. Zum Fortfahren neu starten.

## Fehlerbehebung

err-auth-missing = Für { $provider } ist kein API-Schlüssel hinterlegt. Füge unter Einstellungen → Anbieter einen hinzu.
err-auth-invalid = Ungültiger API-Schlüssel für { $provider }. Aktualisiere ihn unter Einstellungen → Anbieter.
err-rate-limited = Ratenlimit oder Kontingent für { $provider } erreicht. Versuche es in Kürze erneut.
err-rate-limited-wait = Ratenlimit oder Kontingent für { $provider } erreicht. Versuche es in { $seconds } s erneut.
err-context-too-long = Dieser Chat ist zu lang für { $model }. Komprimiere den Zweig oder wechsle das Modell.
err-model-not-found = { $model } ist bei { $provider } nicht verfügbar. Wechsle das Modell oder prüfe die Anbietereinstellungen.
err-model-fallback = dieses Modell
err-unreachable-local = { $provider } unter { $url } ist nicht erreichbar. Stelle sicher, dass der Server läuft.
err-unreachable-local-ollama = { $provider } unter { $url } ist nicht erreichbar. Starte ihn mit `ollama serve` und versuche es erneut.
err-unreachable-remote = { $provider } unter { $url } ist nicht erreichbar. Prüfe deine Verbindung und versuche es erneut.
err-unreachable-generic = { $provider } ist nicht erreichbar. Prüfe deine Verbindung und versuche es erneut.
err-content-filter = { $provider } hat diese Anfrage durch seinen Inhaltsfilter blockiert.
err-overloaded = { $provider } ist vorübergehend überlastet. Versuche es in Kürze erneut.
err-overloaded-wait = { $provider } ist vorübergehend überlastet. Versuche es in { $seconds } s erneut.
err-provider-rejected = { $provider } hat die Antwort mit einem Fehler beendet. Versuche es erneut oder prüfe die Details.
err-interrupted = Die Verbindung wurde unterbrochen, bevor { $provider } fertig antworten konnte. Versuche es erneut.
err-other = Bei { $provider } ist ein Fehler aufgetreten.
err-details-show = Details
err-details-hide = Details ausblenden
err-action-open-settings = Anbietereinstellungen öffnen
err-action-add-api-key = API-Schlüssel hinzufügen
err-action-retry = Erneut versuchen
err-action-compact-branch = Zweig komprimieren
err-action-switch-model = Modell wechseln
err-action-rescan-local = Lokale Server neu suchen

## Global search

search-archived-exclude = Archiviert
search-archived-include = + Archiviert
search-archived-only = Nur archivierte
search-archived-exclude-aria = Archivierte Chats ausgeblendet; aktivieren, um archivierte Chats einzuschließen
search-archived-include-aria = Archivierte Chats eingeschlossen; aktivieren, um nur archivierte Chats anzuzeigen
search-archived-only-aria = Nur archivierte Chats; aktivieren, um archivierte Chats auszublenden
search-badge-archived = Archiviert
search-filter-tag-aria = Nach Tag { $tag } filtern
search-filter-folder-aria = Nach Ordner { $folder } filtern

## Settings: Data maintenance

data-maintenance-title = Datenbankwartung
data-maintenance-desc = Ältere Datenbanken komprimieren, um freigegebenen Speicherplatz zurückzugewinnen, oder Anhangsspeicher prüfen und ungenutzte Blobs ohne Datenverlust entfernen.
data-maintenance-status-legacy-large = Die ältere Datenbank ({ $size }) überschreitet das automatische Limit von 256 MiB. Die manuelle Komprimierung benötigt etwa { $required } freien Speicherplatz und kann abgebrochen werden.
data-maintenance-status-legacy = Die ältere Datenbank ({ $size }) kann komprimiert werden, um die automatische Speicherfreigabe zu aktivieren (benötigt etwa { $required } freien Speicherplatz).
data-maintenance-status-ok = Datenbankgröße: { $size }. Automatische Speicherfreigabe ist aktiv.
data-maintenance-compact-btn = Datenbank komprimieren
data-maintenance-compacting = Datenbank wird komprimiert…
data-maintenance-cancel-btn = Abbrechen
data-maintenance-gc-btn = Anhangs-Blobs bereinigen
data-maintenance-gc-running = Anhangs-Blobs werden geprüft…
data-maintenance-compact-done = Komprimiert von { $before } auf { $after }.
data-maintenance-compact-not-needed = Automatische Speicherfreigabe ist bereits aktiv ({ $pages } freie Seiten freigegeben).
data-maintenance-compact-no-space = Nicht genügend freier Speicherplatz: benötigt { $required }, verfügbar { $available }.
data-maintenance-compact-no-space-unknown = Nicht genügend freier Speicherplatz: benötigt { $required } (verfügbarer Speicher konnte nicht geprüft werden).
data-maintenance-compact-cancelled = Komprimierung abgebrochen. Die Datenbank blieb unverändert.
data-maintenance-compact-failed = Komprimierung fehlgeschlagen: { $reason }
data-maintenance-gc-clean = Anhangsspeicher ist konsistent ({ $blobs } Blobs).
data-maintenance-gc-summary = { $deleted } ungenutzte Blobs entfernt ({ $reclaimed }), { $rebuilt } Verknüpfungen wiederhergestellt, { $stale } veraltete Verknüpfungen entfernt, { $dangling } ungültige Verweise.
data-maintenance-gc-summary-unreadable = { $deleted } ungenutzte Blobs entfernt ({ $reclaimed }), { $rebuilt } Verknüpfungen wiederhergestellt, { $stale } veraltete Verknüpfungen entfernt, { $dangling } ungültige Verweise, { $unreadable } unlesbare Nachrichtenzeilen beibehalten.

## Sprachausgabe-Ansagen

a11y-arena-blind-on = Blindmodus ein
a11y-arena-blind-off = Blindmodus aus
a11y-arena-blind-revealed = Modellnamen aufgedeckt
a11y-sidebar-selection-count =
    { $count ->
        [one] { $count } Chat ausgewählt
       *[other] { $count } Chats ausgewählt
    }
a11y-sidebar-selection-cleared = Auswahl aufgehoben
a11y-sidebar-archived =
    { $count ->
        [one] { $count } Chat archiviert
       *[other] { $count } Chats archiviert
    }
a11y-sidebar-unarchived =
    { $count ->
        [one] { $count } Chat wiederhergestellt
       *[other] { $count } Chats wiederhergestellt
    }
a11y-sidebar-pinned =
    { $count ->
        [one] { $count } Chat angeheftet
       *[other] { $count } Chats angeheftet
    }
a11y-sidebar-unpinned =
    { $count ->
        [one] { $count } Chat gelöst
       *[other] { $count } Chats gelöst
    }
a11y-sidebar-moved-to-folder =
    { $count ->
        [one] { $count } Chat in Ordner { $folder } verschoben
       *[other] { $count } Chats in Ordner { $folder } verschoben
    }
a11y-sidebar-unfiled =
    { $count ->
        [one] { $count } Chat aus Ordner entfernt
       *[other] { $count } Chats aus Ordner entfernt
    }
a11y-sidebar-tag-added = Tag { $tag } hinzugefügt
a11y-sidebar-tag-removed = Tag { $tag } entfernt
a11y-inspector-tab-overview = Inspektor: Übersicht
a11y-inspector-tab-message = Inspektor: Nachricht
a11y-inspector-tab-request = Inspektor: Anfrage
a11y-inspector-request-loading = Anfrage-Snapshot wird geladen…
a11y-inspector-request-loaded = Anfrage-Snapshot geladen
a11y-inspector-request-unavailable = Kein Anfrage-Snapshot gespeichert
a11y-keybinding-recording-global = Globales Tastenkürzel wird aufgezeichnet. Tasten drücken oder mit Escape abbrechen.
a11y-keybinding-recording-action = Tastenkürzel für { $action } wird aufgezeichnet. Tasten drücken oder mit Escape abbrechen.
a11y-keybinding-recording-canceled = Aufzeichnung des Tastenkürzels abgebrochen
a11y-keybinding-global-saved = Globales Tastenkürzel gespeichert: { $shortcut }
a11y-keybinding-action-saved = Tastenkürzel für { $action } gespeichert: { $shortcut }
a11y-keybinding-action-reset = Tastenkürzel für { $action } zurückgesetzt
a11y-keybinding-all-reset = Alle Tastenkürzel auf Standard zurückgesetzt
a11y-keybinding-global-conflict = Konflikt beim globalen Tastenkürzel: { $message }
a11y-keybinding-in-app-conflict = Konflikt beim App-Tastenkürzel: { $message }

# Lokale Statusfreigabe für eine bestehende Desktop-Sitzung

Die Freigabe erteilt ein lokaler Operator im interaktiven Linux-Terminal. Sie gilt für die eigene, frisch angelegte und bereits gespeicherte Desktop-Sitzung im aktuellen Profil und Arbeitsverzeichnis. Eine importierte, übernommene oder geforkte Sitzung ist ausgeschlossen. Die Projektwurzel muss als vertrauenswürdig eingetragen sein.

1. Im ursprünglichen Projektverzeichnis `HARW_LOCAL_PLAN_STATUS=1 harw attach --in-process VOLLSTÄNDIGE_SITZUNGS_ID` aufrufen. Das letzte Argument ist die vollständige bestehende ID.
2. Am Terminal die gewünschten vorhandenen IDs als JSON angeben, etwa `{"goal":"g-7","plan":"p-7","board":"entwicklung"}`. Einzelne Felder dürfen fehlen. Für einen reinen Board-Status genügt `{"board":"entwicklung"}`.
3. UID, Profil, Projekt, Sitzung, Host-Epoche sowie ausgewählte IDs und Revisionen prüfen. Erst die Eingabe des angezeigten Bestätigungscodes erteilt die Lesefreigabe. Jede abweichende Eingabe bricht ab.
4. Binnen 60 Sekunden in der Vollbildansicht der Sitzung `/plan-status` aufrufen. Das Schließen des lokalen Hosts beendet die Freigabe sofort. Nach Ablauf ist eine neue ausdrückliche Bestätigung nötig.

Für Ziel und Plan müssen im wirksamen Abschnitt `[tools.plan]` die Werte `enabled = true` und `persist = true` gelten. Die Freigabe bindet ausschließlich den bestehenden Projektstand im jeweiligen Space `default`, beim Plan ausschließlich den aktiven, nicht archivierten Eintrag. Der Statusleser erstellt keine Ablage oder Sperrdatei und führt keine Journalreparatur durch.

Das lokal ausgewählte Board stammt aus dem aktiven Profil. Die Bestätigung ordnet genau diese Revision dem gewählten Projekt und der Sitzung für die Dauer der Freigabe zu. Board und sämtliche Karten müssen für den Operator reserviert sein. Erforderlich sind die bestehende Boardsperre, das Kartenverzeichnis und die jeweiligen Kartensperren. Die Ansicht umfasst höchstens 256 Karten und zählt auch archivierte Karten. Ohne eigene Berechtigung für das Job-Ledger bleiben die Zahlen abgeschlossener und blockierter Karten unbekannt. Das Board hat keine Mandantenzuordnung und bleibt für entfernte Zugriffe gesperrt.

Die lokale Freigabe bleibt im Speicher des exklusiven Desktop-Hosts. Ein Projekt-, Profil-, Eigentümer-, Epochen- oder Quellenwechsel entzieht die bisherige Ansicht. Nach einem neuen Anhängen oder einem geänderten Sitzungsstand ist eine neue Statusabfrage nötig. Es gibt keine Übertragung auf andere Geräte, UIA-Freigaben oder Agenten. Die Antwort enthält kurzlebige Alias-IDs, Revisionen, Status und Zählwerte. Inhalte aus Zieltext, Plan, Karten und Chat sowie Pfade bleiben lokal.

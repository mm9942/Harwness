# Access a personal UIA and diagnose a device

Use the Linux build with Onion support on an enrolled device. The host alias
must already identify the right coordinator, tenant and device in the active
profile. The browser uses that device's SDK connection. A managed Onion
alias continues to require its own role and checkpoint. See
[managed recipients](managed-client-recipients.md) for a new phone.

## Grant the intended access

On the coordinator, review the exact instance and enrolled device before
granting access. Review the proposal and repeat the same command with the
returned confirmation.

```sh
harw uia grant-personal --device "$DEVICE" --instance "$INSTANCE" \
  --read-conversation --send-messages
```

On an Owner device the grant lasts until you revoke it. For any other device,
add `--expires-at "$END"` with an RFC 3339 timestamp. Choose any end up to
366 days ahead. For an Owner device this option is refused. To end access early, review
and confirm
`harw uia revoke-personal --device "$DEVICE" --instance "$INSTANCE"`.

The example allows reading and sending. Omit `--send-messages` for a reader.
The other flags require separate review in the same grant.

| Option | Access |
| --- | --- |
| `--read-persona-revision` | Read the name and current persona revision |
| `--observe-activity` | Inspect an authorized job from a private reference |
| `--delegate-tasks` | Start a previously approved read-only cycle with send, read and observation access |
| `--configure` | Review and select a locally approved model and effort with read and send access |
| `--manage-lifecycle` | Pause or resume this exact instance |
| `--allow-manage-devices` | List the devices with access and withdraw the access of another one, with read and send access |

A model change, a lifecycle change, device management and delegation require the
appropriate Owner device and approval policy. The UI displays only the approved model
menu. Provider credentials remain on the coordinator. Changes are checked
against the reviewed revision. Reopen the selection if the revision changed.

To set an avatar on the coordinator, review the image and repeat with
`--confirm` and the displayed confirmation. Use `--clear` instead of
`--png FILE` to return to initials.

```sh
harw uia avatar --device "$OWNER" --instance "$INSTANCE" --png "$FILE"
```

Use a local static, noninterlaced 8-bit RGB or RGBA PNG up to 128 × 128
pixels and 256 KiB. The normalized image must fit 64 KiB. Readers receive
the image only through the authenticated inbox. The directory omits the
image, unread count and other private details. Loading history leaves the
read position unchanged. Explicit acknowledgement applies through the exact
latest item reviewed by the user. Other enrolled readers of that same user
see the updated position after refresh.

`harw uia discover --host "$ALIAS"` and the browser follow the complete
directory for up to 64 instances per profile. They check the device and
coordinator on each page. Search the browser list by name or instance ID
when the list is long. A repeated ID or cursor requires a fresh lookup.

When supported by both devices, the browser shows the original transcript
time in the local time zone. Hover over the time for the exact UTC value.
Older coordinators leave it blank. A message keeps its time while you load
more text. Earlier pages follow transcript order even after a clock change.

## Sign in from the browser

Serve the existing Web UI over HTTPS. Keep the Harw Web socket private.
The reverse proxy needs the configured local Web principal with Operator
access. Forward only the intended routes. Preserve the browser's original
Origin, Fetch Metadata, cookie and assistant headers. Disable caching and
logging of credentials, request bodies and response bodies for
`POST /api/assistant`. A reverse proxy must never synthesize an origin,
CSRF token or login code.

On the enrolled device, use the exact browser origin in lowercase, without
a path, slash or default port.

```sh
harw uia web-login --host "$ALIAS" --origin https://chat.example.org
```

1. Open `/assistant` on that origin. Enter the single-use code within
   three minutes. A new login challenge replaces the previous local binding.
2. Select the instance by its identifier. Identical display names can
   belong to different instances. Missing features remain unavailable on
   older coordinators.
3. For a sensitive operation, open its preview first. Use the displayed
   review ID in the command below and check the exact effect printed on
   the trusted device. Enter the fresh code only on the approved origin.

```sh
harw uia web-login --host "$ALIAS" --origin https://chat.example.org \
  --step-up "$REVIEW"
```

The HttpOnly cookie lasts at most 15 minutes. The shorter device grant
limits the selected view. Hiding or leaving the page clears its visible
state. Use the resume action to revalidate access. Logout withdraws the
browser session. Revoke the device's UIA grant with `harw uia revoke-personal
--device "$DEVICE" --instance "$INSTANCE"` and its reviewed confirmation.

If delivery is uncertain, check the existing receipt. Reconfirm the same
coordinator after a restart. To check a pending delivery even after the Web
process exits, enable **Empfang nach einem Neustart prüfen** before sending.
The setting starts off for each selection. The connected Linux device
encrypts the lookup identity before dispatch. It stores no message body,
resend authority, work reference or browser cookie in that record. Protect
the device's private Harw home and exclude its local custodian directory
from unprotected backups.

Use a new login to the same origin, account, profile and alias, then select
the same assistant. Choose **Empfang prüfen** after reviewing the history.
The lookup requires the same device, coordinator key, grant and configuration.
The record becomes unusable at grant expiry or after 24 hours, whichever
comes first. Confirmed delivery or logout removes it. A new origin or
enrollment replaces the previous pairing. Avoid sending the message or starting the job
again until its outcome is known. A downloaded activity or source reference
contains private identifiers. Keep those files in protected storage.

## Discuss a local document

In **Gespräch**, expand **Lokales Dokument einfügen**. The browser
calculates a SHA-256 digest locally using Web Crypto on the secure origin.
The default file reference includes the file size and digest. An image
reference also identifies a PNG or JPEG signature. These options accept
files up to 8 MiB. No path, filename or file bytes are uploaded. Anyone
with the same bytes can recognize the digest.

To share an excerpt, choose **UTF-8-Text einfügen** and select a plain
UTF-8 file containing only the desired passage, at most 2048 bytes.
This choice includes its complete text. Review the literal preview, choose
**In Nachricht übernehmen** and check the whole message in the original
composer. Only **Senden** submits it. A message including references is
limited to 4096 UTF-8 bytes.

## Open a separately shared notebook

Choose **Notizbuch** after selecting the assistant. The owner device must
have an independent local notebook share and current chat permission.
Choose **Notizen abrufen** to read notes. Use the query and archive fields
to narrow the results. **Zeitpläne abrufen** lists the authorized schedules,
next runs and any available comparison results. It cannot change a schedule.

An edit share permits a new note with an unused ID or an update to a
writable note at its exact observed revision. Protected notes stay read-only.
Review the whole draft or the original text to delete, then confirm the
exact change within 90 seconds. Searching, leaving the view or losing the
current grant invalidates the review. While a page is open the browser
periodically rechecks the same observation. No draft is retained after
leaving. On a conflict or lost response, fetch the current state again.
Do not retry the change without reviewing the observed revision.

To save one visible conversation item, choose **Als Notiz vormerken** on
the complete message. An edit grant is required. Review the exact text
and the generated note ID, then choose **Als neue Notiz speichern**.
The app rechecks the same item before saving, including when you opened
an older page. It never replaces an existing note with that ID.

Deleting a note requires the short-lived confirmation code from the
enrolled device. Compare the exact note and revision before confirming.

## Review preferences, memory and plans

Select **Verwaltung** from an assistant with current chat access. Each
area also requires its own owner authorization for this device. Choose a
section to fetch it. Unavailable or older peers expose no controls.

* **Lernvorschläge** shows each proposed value, scope and previous value
  when known. Review one proposal and explicitly confirm acceptance or
  rejection. The browser never receives the conversation that produced it
  through this operation.
* **Gedächtnis** shows authorized sources, selected readers and the write
  target. Search lists names and rights. Open one record to read its text
  if that right was granted. An independent withdrawal grant can permit
  revoking a specific right without revealing the text. A profile containing
  hidden sources cannot be replaced here. Project records are always
  read-only. Their source selection is managed locally. The browser flags
  results as incomplete when an authorized source is unavailable. An empty
  result then applies only to reachable sources.
* **Ziele und Plan** shows the shared goal, plan and task pages. Available
  changes depend on each row's current status and grant. Editing a draft
  or blocking a task does not start or stop any running job.

The review expires within 90 seconds. Memory changes and blocking a goal
or task also require a fresh code on the enrolled device. Compare the
target, revision and displayed fingerprint before entering the code. If
access changes or the response is lost, fetch the current state and check
the result before taking further action. The browser never retries a write.

## Manage reminders and optional contacts

On the coordinator, the owner can review the following device-specific
grants independently. Scheduling requires an existing notebook share.
Omit `--allow-watch` when the device should only restrict contacts.
Use `--access read` on the second command to share timing metadata alone.

```sh
harw uia notebook --device "$DEVICE" --instance "$INSTANCE" scheduling --access on
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --access restrict --allow-watch
```

Check the proposed grant, then repeat the exact command with its own
`--confirm` token. Use `--access off` without `--allow-watch` for revocation.

In **Notizbuch**, open your own active plain-text note of at most 4096
bytes. Choose **Als Erinnerung planen**. Enter a new schedule ID, local
time and expiration. Verify the entire message, time zone and UTC instants.
The preview binds the opened note revision. Changing that note invalidates
the proposed reminder. In **Verwaltung → Zeitpläne**, you can delay a
one-shot reminder within its original expiry, pause a scheduled entry or
cancel an eligible entry. In-flight runs and pending publications stay
locked. Creation, pause and cancellation require a fresh device code.

In **Verwaltung → Kontakte und Hinweise** you can extend an existing
quiet interval, pause optional conversations for up to 24 hours, withdraw
one pending contact or stop future contacts. Keep every previously quiet
minute in the contact's displayed time zone. Withdrawal and stopping
require a device code. Stopping optional conversations leaves reminders
independent.

To enable foreground notices on this device, choose **Hinweise einschalten**
and confirm with a device code. After pairing or resuming, open **Kontakte und
Hinweise** to check this preference. An active browser checks the
authorized unread marker during conversation refreshes. The indicator
never marks messages read or sends a system notification.

## Inspect shared observations in the browser

Select the exact assistant and open **Einstellungen**. Choose **Übergabe
prüfen** to fetch an approved setup handoff on an independently authorized
owner device. The optional local check describes the recorded time only.
It establishes no connection to the provider or gateway.

Open **Sicherheit** and choose **Zuweisungen abrufen**. An independent DoD
read can show assigned incidents for this assistant and coordinator. Only
the current verified page is visible. **Originalfrage öffnen** requests the
same occurrence and question again. A changed assignment, grant, source or
question invalidates the link. Match the finding, digest and revision in
the separately authorized human DoD inbox before making a decision. The
assistant cannot submit an answer. Reads disappear after at most 30 seconds.

## Inspect the live context of one hosted session

On the server, authorize only the device that created this ordinary hosted
session. Confirm the session identifier, device and time limit locally.
Keep the command open. Ctrl+C withdraws the grant. This mode excludes
capture, subscription and progress logs.

```sh
harw diagnose allow --device "$DEVICE" --session "$SESSION" --seconds 180 --context
```

On that enrolled device, create a separate browser login while the grant
is active. The code replaces the previous browser login. A new server grant
or coordinator generation requires a new code.

```sh
harw uia web-login --host "$ALIAS" --origin https://chat.example.org --context-session "$SESSION"
```

Enter the code at `/assistant` and choose **Messwerte abrufen**. This login
cannot open personal chats or ordinary diagnosis controls. A measurement
comes from the live turn only. It displays the latest available request
estimate, measured usage, compaction and pseudonymous identifiers without
retrieving a transcript. Missing measurements remain unavailable. Signed
differences compare the measured prompt count with its estimate. The view
clears after at most 30 seconds. Refresh explicitly for a new observation.

## Diagnose an endpoint

Diagnosis uses a separate authenticated endpoint channel. It has its own
grants and works without selecting a UIA. In the browser choose
**Gerätediagnose** before login. From an interactive terminal on a trusted
viewer, invite an enrolled Android device of the same user and tenant.

```sh
harw diagnose --host "$ALIAS" invite
```

Keep the invitation open, enter its code on the phone within two minutes
and review the exact viewer, domain and duration there. For a server
target, the server operator can authorize the device that owns the session.
Keep this local command open while access is needed.

`harw diagnose allow` shows the remaining time and the running captures and
subscriptions. If it was started with `--capture`, type `s` and press Enter to
stop only the captures. `harw session list --host "$ALIAS" --json` returns
the exact IDs of the sessions that the host authorizes for this device.

```sh
harw diagnose allow --device "$DEVICE" --session "$SESSION" --seconds 120
```

Use `--capture` only if a separate limited capture should be possible. End
the local authorization with Ctrl+C. A grant lasts at most ten minutes.

With `--capture`, `--max-events` (1 to 512) and `--max-bytes` (128 to 65536)
limit everything recorded during the grant. `--no-subscribe` permits single
reads only. `trace` and `tui` accept `--purpose stalled|slow|connection|other`
and their own `--max-events` and `--max-bytes`, which never exceed the grant.

```sh
harw diagnose --host "$ALIAS" list
harw diagnose --host "$ALIAS" status --device "$TARGET"
harw diagnose --host "$ALIAS" logs --device "$TARGET" --after 0
harw diagnose --host "$ALIAS" logs --device "$TARGET" --follow --seconds 30
harw diagnose --host "$ALIAS" tui --device "$TARGET" --seconds 30
```

Use the current target from the directory. Events contain bounded stages,
sequence numbers and elapsed times. A gap means some events are no longer
available. Ending a subscription and stopping a capture are separate
actions. An interactive capture requires a second review. Keep its original
connection open. If a reply is lost, check the original capture ID.

```sh
harw diagnose --host "$ALIAS" trace --device "$TARGET" --seconds 20
harw diagnose --host "$ALIAS" capture-status --device "$TARGET" --capture "$ID"
harw diagnose --host "$ALIAS" stop --device "$TARGET" --capture "$ID"
```

The server-only session probe takes the exact approved session identifier
with `harw diagnose --host "$ALIAS" session --device "$TARGET" --session "$SESSION"`.
The probe shows state, stage, attachment, the pending approval as ID and
kind, agent and job counts, and the last model request milestone. Unknown,
incomplete and outdated values are marked. It never shows text or arguments
and cannot answer an approval.
`harw diagnose --host "$ALIAS" tui --device "$TARGET" --session "$SESSION"`
shows the same view with the I key.

## Compare the phone with the server

When a chat seems frozen, compare what the phone received and showed with what the server did:

```sh
harw diagnose --host "$ALIAS" compare --phone "$PHONE" --server "$TARGET" --seconds 20
```

On the phone, grant the display category with recording. It covers display and transmission steps of the open chat, without text. On the server, run `harw diagnose allow` with `--capture` for the same chat; it lasts at most ten minutes. A standing phone grant covers one category, so end the current one first.

A value that could not be measured stays unknown. `≈` marks an order that is not proven.

## Save a diagnosis file

A diagnosis file holds steps, times and states. It holds no chat text and no ID of a device, session, approval or capture. The grant must allow the export separately, for example with `harw diagnose allow --export` on the server. A standing grant never includes it.

```sh
harw diagnose --host "$ALIAS" bundle --device "$TARGET" --output diagnosis.json
```

The command shows the complete content and saves exactly that after you confirm. It never overwrites a file. With `--capture "$ID"` (up to four times) the file holds only the events of these captures. `--seconds` (10 to 600) sets how long the source keeps the reviewed content available. If events are missing, the file says so.

## Use your own phone as a test device

A standing grant lets one of your computers read the phone's diagnosis until
you end it. You do not need a new invitation each time.

1. Check the requirements. The phone and the viewing computer are both owner
   devices of the same owner. The server and the app both support standing
   grants.
2. On the phone, connect to the server and open the device diagnosis. In its
   section for permanent access, choose the computer and the category, and
   decide whether recordings are allowed. To let the computer also see why one
   chat hangs, open a chat that runs on the phone and choose it there. Confirm
   with the app PIN or the device lock.
3. On the computer, list the grants. Note the device value and the number of
   the standing grant. The device value stays the same when the phone
   reconnects.

   ```sh
   harw diagnose --host "$ALIAS" list
   ```

4. Read the phone or record a slow response. `trace` asks for confirmation in
   the terminal. One action lasts at most ten minutes, and slightly less with
   a standing grant.

   ```sh
   harw diagnose --host "$ALIAS" status --device "$TARGET"
   harw diagnose --host "$ALIAS" logs --device "$TARGET" --follow --seconds 60
   harw diagnose --host "$ALIAS" tui --device "$TARGET"
   harw diagnose --host "$ALIAS" trace --device "$TARGET" --purpose slow --seconds 60
   harw diagnose --host "$ALIAS" session --device "$TARGET"
   ```

   `session` shows the state, the last progress, the queue and one reason from a
   fixed list, never the title or the text. The chat can be read only while the
   app is open and unlocked. Another chat needs a new grant.

5. After you install a new beta, open the app and repeat step 4 with the same
   device value.
6. End the grant with one tap in the same section on the phone, or from the
   computer. If the phone has not confirmed the end, repeat the command while
   the phone is connected.

   ```sh
   harw diagnose --host "$ALIAS" withdraw --grant "$GRANT"
   ```

If the phone cannot be read, the command says why:

| Message | Meaning |
|---|---|
| Offline | The phone has lost its connection. Open the app there. |
| Asleep | The phone does not answer. A sleeping app is not woken, so open it. |
| Not connected | The phone is offline or the app is asleep. Open the app there. |
| Connecting | Try again in a few seconds. |
| Reconnected | The interrupted action was not repeated. Run the command again. |
| Ended | The grant was withdrawn, or the device no longer has access. |
| Missing | The grant was withdrawn, or the phone has not connected since the server was restarted. |

The diagnosis never contains chat text, prompts, file names, keys or
addresses. One phone shares one category at a time. While a standing grant
exists, the phone does not offer the ten-minute share.

# Access a personal UIA and diagnose a device

Use the Linux build with Onion support on an enrolled device. The host alias
must already identify the right coordinator, tenant and device in the active
profile. The browser uses that device's SDK connection. A managed Onion
alias continues to require its own role and checkpoint. See
[managed recipients](managed-client-recipients.md) for a new phone.

## Grant the intended access

On the coordinator, review the exact instance and enrolled device before
granting access. Use an RFC 3339 expiry within 24 hours. Review the
proposal and repeat the same command with the returned confirmation.

```sh
harw uia grant-personal --device "$DEVICE" --instance "$INSTANCE" \
  --expires-at "$END" --read-conversation --send-messages
```

The example allows reading and sending. Omit `--send-messages` for a reader.
The other flags require separate review in the same grant.

| Option | Access |
| --- | --- |
| `--read-persona-revision` | Read the name and current persona revision |
| `--observe-activity` | Inspect an authorized job from a private reference |
| `--delegate-tasks` | Start a previously approved read-only cycle with send, read and observation access |
| `--configure` | Review and select a locally approved model and effort with read and send access |
| `--manage-lifecycle` | Pause or resume this exact instance |

A model change, a lifecycle change and delegation require the appropriate
Owner device and approval policy. The UI displays only the approved model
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

```sh
harw diagnose allow --device "$DEVICE" --session "$SESSION" --seconds 120
```

Use `--capture` only if a separate limited capture should be possible. End
the local authorization with Ctrl+C. A grant lasts at most ten minutes.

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
The probe returns session state without transcript text.

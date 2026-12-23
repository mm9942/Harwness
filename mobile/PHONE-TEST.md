# Harw Android phone test

[Beta 81 auf dem Android-Handy testen (Deutsch)](PHONE-TEST-BETA-81-DE.md)
· [Beta 81 weitere Prüfungen](PHONE-TEST-BETA-81-FEATURES-DE.md)
· [Beta 80 (Deutsch)](PHONE-TEST-BETA-80-DE.md)
· [Beta 80 Zusatzprüfungen](PHONE-TEST-BETA-80-FEATURES-DE.md)
· [Beta 79 (Deutsch)](PHONE-TEST-BETA-79-DE.md)
· [Beta 78 (Deutsch)](PHONE-TEST-BETA-78-DE.md)
· [Beta 77 (Deutsch)](PHONE-TEST-BETA-77-DE.md)

The arm64 debug APK uses the same pinned node handshake and hosted-session wire protocol as the Harw gateway. Android Keystore protects the phone identity. The gateway runs with a dedicated home and its own AuthHub. It listens on `127.0.0.1` for USB tests or on its assigned Tailscale address when started with `--tailnet`. The phone's enrollment and the server profile are public JSON documents. Verify the source of the profile before importing it because it supplies the server identity pin. [Public file formats](INTERFACE.md)

## Build and check the APK

On the build host, use the repository's Rust toolchain, the `aarch64-linux-android` target, `cargo-ndk`, JDK 17 or newer, Android SDK 37.1 with Build Tools 37.0.0 and NDK 28.2.13676358. Run from the repository root.

```sh
export ANDROID_HOME="$HOME/Android/Sdk"
./mobile/scripts/build-apk
```

This builds the arm64 library, generates Kotlin bindings from that library, runs the Android unit tests, assembles the debug APK, checks its signature and 16 KB zip alignment, and prints its SHA-256. The APK is `mobile/android/app/build/outputs/apk/debug/app-debug.apk`. Set `MOBILE_OFFLINE=1` on a host with the required dependencies and Gradle distribution already cached.

### Include the private on-device assistant

Set `HARW_LOCAL_UIA=1` for the entire build (native and Gradle). Both build
variants support it. The ordinary development debug build defaults to off;
official signed release and OTA APKs require it. An opted-in build checks all
room, PIN and Library JNI methods and matches the native library digest before
packaging. The resulting APK is checked again. Use **the same** setting
and artifact when reusing native output; otherwise rebuild.

```sh
HARW_LOCAL_UIA=1 ./mobile/scripts/build-apk
```

For an already configured signed release build, run native and Gradle with
that same environment setting and assemble `:app:assembleRelease`. Building
does not require publishing to the update channel.

Open **Assistent** or **Library** from the on-device view with the local host
connected. Create the required Harw PIN on first use. The local model is
only needed for an Assistant reply or automatic image description, not for
opening the room or Library.
On supported devices you can explicitly enroll strong biometrics after entering
that PIN again and authenticating the Android cryptographic prompt. The Harw PIN
remains available whenever biometrics cannot unlock. No cloud route, coding
tools or device-lock PIN substitute is used. The private room reopens using its
existing device-bound, non-backed-up ledger. Opening the room applies the
saved **Block screenshots** setting for this Activity. Turning protection off
permits capture but does not unlock the room or share Library data.

For a failed first PIN setup, follow the app's explicit recovery path;
see [Restarting a failed first PIN setup](PIN-FIRST-SETUP-RECOVERY.md).
Do not clear application data to make the restart action appear.

## Copy a chat or streaming diagnostic

In Android **Settings → Debug log**, open the log on the connection where the
problem occurred. Set **Streaming** to **Info** for terminal summaries, **Debug** for
attachment recovery, or enable **Trace** to see individual delta events for
up to ten minutes. Reproduce the issue, then use **Copy** to share the log
yourself. It is in memory only; **Clear** also excludes summaries from turns
that were already running.

An `observed_turn_end` line covers only a turn whose live start and terminal
event this attachment both observed. It reports count and UTF-8 byte length of
answer deltas, the count of reasoning deltas, and whether the wire reported
completion, explicit abort or failure. It does not include message content,
provider error prose, real turn IDs or a claim about durable transcript length.
A lost attachment or a late join may have no summary at all.

## Build the server launcher

On the server, use the installed `harw` that supports `[session_listener]` and the `harw-auth-hub` executable. If the AuthHub executable is available only in a checkout build, pass its exact path with `--auth-hub`. Smoke mode needs Python 3 on the server.

```sh
cargo build --locked --manifest-path mobile/rust/Cargo.toml \
  --features bootstrap --bin mobile-bootstrap
BOOTSTRAP="$PWD/mobile/rust/target/debug/mobile-bootstrap"
```

The launcher builds the onion dialer by default, so the phone's Tor (.onion) route needs no extra launcher feature. The gateway it starts still needs the `onion` build described in [Connect over Tor](#connect-over-tor-onion).

If you set `CARGO_TARGET_DIR`, use the executable in that target directory. You can run the connection and reply check on the server without a phone. It starts a fresh test gateway, verifies that a wrong pin blocks session access, then connects with the correct pin and verifies replies in two independently attached sessions.

```sh
"$BOOTSTRAP" smoke-test --harw "$(command -v harw)" \
  --auth-hub "$PWD/target/debug/harw-auth-hub"
```

## Start a USB test from one terminal

USB with ADB reverse, SSH loopback forwarding, and tailnet testing are direct
transport tests. **Onion only** is the default for new profiles. For a
dedicated direct test profile, select **Direct IP only** and confirm it
explicitly for that profile. This is not needed for an Onion test and never
changes the choice for a different profile.

On a Linux computer with the gateway binaries, built APK, and connected USB phone, run the helper below. Enable USB debugging on the phone and authorize this computer first.

```sh
./mobile/scripts/usb-test --chatgpt-model "$CHATGPT_MODEL"
```

The helper installs and opens the app, waits for the public enrollment export, starts the gateway, configures the USB port and copies the public server profile. Import the profile in the app and tap **Connect**. Leave the terminal running for the test. For a deterministic connectivity check use `--smoke`. If the gateway runs on a separate server, follow the manual SSH and ADB instructions below.

## Install and export the phone enrollment

On the computer physically connected to the phone, enable USB debugging, connect the USB cable, and authorize the computer on the phone. Use the repository's ADB helper on this computer. It selects the device automatically when exactly one is visible. For multiple devices, run `adb devices` and pass `--serial SERIAL` before each helper command. Python 3 validates the public server profile before the helper copies it to the phone. Use an explicit absolute path or a path relative to the current directory, without symlinks or parent (`..`) components. Traversed directories must be owned by you or root and cannot be writable by other users unless protected by the sticky bit (for example, `/tmp`).

```sh
./mobile/scripts/phone-adb install /path/to/app-debug.apk
```

1. Open **Harw** and allow notifications when prompted to show the connection service status.
2. In **Connection**, tap **Export enrollment**. Save the document in **Downloads** as exactly `harw-device-enrollment.json`. The app creates a phone key on first use and reuses it across app restarts and APK updates that preserve app data.
3. Pull the public document to a fresh local filename on the PC.

   ```sh
   ./mobile/scripts/phone-adb pull-enrollment ./harw-device-enrollment.json
   ```

If Documents shows a duplicate filename, keep track of which export is current. Use the internal storage **Download** folder if the Downloads shortcut omits files copied over ADB.

## Run the gateway

Run this on the computer that will host the gateway. If it is a separate server, first copy the public enrollment there with `scp` or another trusted transfer. Use regular enrollment and provider files owned by the current user or root, with write permission limited to the owner. Pick a fresh absolute test state path under an existing directory. The launcher creates it with mode 0700 and refuses to reuse it.

```sh
STATE="/tmp/harw-phone-test-$(date +%s)"
"$BOOTSTRAP" serve --smoke \
  --state "$STATE" --enrollment /path/to/harw-device-enrollment.json \
  --harw "$(command -v harw)" --auth-hub "$PWD/target/debug/harw-auth-hub"
```

Keep the gateway running. Once it reports **Public server profile**, use `$STATE/harw-server-profile.json` on the PC. For a separate server, copy that public file to the PC with `scp`. The default listener and profile endpoint use port 7443. If it is occupied, select a free port with `--port PORT` and use that port consistently for SSH and ADB below.

The smoke fixture always replies with **HARW MOBILE SMOKE REPLY**. It tests the real gateway, client authentication, streamed reply delivery, and durable transcript. The fixture provides text only. The phone has operator-level session access, including observe, submit, and interrupt. Approval requires `--allow-approval`, which explicitly sets this one enrolled device as the approver. Server-side sessions run with the observer sandbox tier. Host or gateway administration is outside the phone's grant.

### Connect a ChatGPT plan on your server

For ChatGPT sign-in, run the launcher with the model ID enabled for your account. Select this mode when starting the gateway, then import its public profile and connect the app over USB as described below.

```sh
STATE="/tmp/harw-phone-chatgpt-$(date +%s)"
"$BOOTSTRAP" serve --state "$STATE" \
  --enrollment /path/to/harw-device-enrollment.json \
  --chatgpt-model "$CHATGPT_MODEL" \
  --harw "$(command -v harw)" --auth-hub "$PWD/target/debug/harw-auth-hub"
```

This sets `session_listener.provider_link_device` to the enrolled phone. The selected phone can manage the ChatGPT account used by sessions on this gateway. The HARW device enrollment and the user's ChatGPT plan consent are both required. Treat the test state directory as private once an account is linked.

The helper writes `provider_link_device` and the `chatgpt-plan` provider only when it is started with `--chatgpt-model`, by design. A gateway started without it has no provider link.

### ChatGPT plan on a permanent gateway

Use this for a long-running gateway that was not started by the helper and whose global config already has `[session_listener]` with `enabled = true`, `tier` and `approval_device` set to the phone. The helper does not touch such a gateway, so the provider link is configured by hand.

1. Find the phone device id. It is the value already used as `approval_device`, or it appears in the harw device registry under `<state>/session-host/remote`.
2. In the global config `<harw home>/config.toml`, add `provider_link_device = "<phone device id>"` to `[session_listener]`. Keep `enabled = true`, `tier` and `approval_device`. Project configs cannot set this key.
3. Create `<harw home>/providers/chatgpt-plan.toml`. It has no auth, `api_key` or headers.

   ```toml
   name = 'chatgpt-plan'
   api = 'openai-chatgpt-plan'
   base_url = 'https://api.openai.com/v1'
   models = ['<eligible model id>']
   stream = true
   ```

4. Create `<harw home>/models/chatgpt-plan.toml`.

   ```toml
   id = '<eligible model id>'
   provider = 'chatgpt-plan'

   [capabilities]
   streaming = true
   tool_calling = true
   ```

5. Restart the gateway. The config is read only at start.
6. Check the server requirements. The harw home must be writable and owned by the server user. The credential file `<harw home>/secrets/chatgpt-plan.json` is created as a private file in a 0700 directory. The server needs outbound HTTPS to `auth.openai.com` (JWKS check) and `api.openai.com`. The link itself needs no AuthHub grant or namespace, because AuthHub only holds the node identity key for `[session_listener]`. Do not put the ChatGPT tokens in AuthHub.
7. In the app, open Connection, then ChatGPT account, then Continue with ChatGPT. If the card says the server is not set up for ChatGPT plan linking, `provider_link_device` is missing (step 2) or the gateway was not restarted. If it says this phone is not the link device, `provider_link_device` holds a different device id.
8. For a test with a new Cloud session that inherits the gateway defaults, set `default_provider = "chatgpt-plan"` and `default_model` to the eligible model ID in `config.toml` before restarting. Verify the session uses that route. Linking an account alone does not switch an existing chat.

### Real model provider

Select one existing provider TOML and its corresponding model TOML. The provider's `name` must match the model's `provider`. The launcher reads those two definitions and starts a new test home. The launcher supports an existing `auth = "env:NAME"` provider reference, or explicit `auth_header = "none"` for an unauthenticated provider endpoint. Set the referenced variable in the server shell through the usual credential manager. Literal `api_key`, custom headers, and credential references that depend on the production home are outside this launcher. The selected credential reaches only the local gateway process environment.

```sh
STATE="/tmp/harw-phone-real-$(date +%s)"
"$BOOTSTRAP" serve --state "$STATE" \
  --enrollment /path/to/harw-device-enrollment.json \
  --provider-file /path/to/provider.toml --model-file /path/to/model.toml \
  --harw "$(command -v harw)" --auth-hub "$PWD/target/debug/harw-auth-hub"
```

For isolated test restarts that reuse the same server pin, add `--identity-dir /absolute/dedicated-identity-dir --kek-file /absolute/private-keys/test-authhub.key`. Supply an existing owner-only key file with exactly 32 random bytes. Keep it outside the identity and test-state directories. Give each launch a fresh `--state` path. AuthHub seals the ML-DSA key in the identity directory, and a lock prevents simultaneous use. The default in-memory identity is transient. A new launch without the sealed identity requires importing its new server pin.

## Use the pairing QR codes

To display the public gateway profile on the computer, install the Python package `segno` (Debian package `python3-segno`) and run the following command using the gateway’s test state path. Open the resulting SVG at full size on the computer and scan it in Harw. The ADB reverse or network route must still reach the endpoint in the profile.

```sh
./mobile/scripts/phone-qr profile "$STATE/harw-server-profile.json" "$STATE/server-profile.svg"
```

If the computer has a scanner that prints the phone’s enrollment QR as text, pass that text on stdin to `./mobile/scripts/phone-qr enrollment`. Its stdout is the public enrollment JSON used by the launcher. The USB file exchange above also works with a computer that has no camera.

## Connect from the phone

### Connect over your tailnet

Connect the phone and server to the same Tailscale network, then add `--tailnet` to the server’s `mobile-bootstrap serve` command. The launcher reads this server’s assigned address from the running Tailscale daemon and binds the authenticated gateway there. Its public profile includes that address and the gateway key. Import the profile or scan its QR code on the phone, then tap **Connect**. The phone must be enrolled on the gateway even if it can reach the server over Tailscale. For this mode the USB cable is only needed if you use it to install the APK or transfer the enrollment. Your tailnet policy must allow the phone to reach the selected gateway port.

### Connect over Tor (.onion)

Use this route when the phone should reach the gateway without an open port or Tailscale. The gateway publishes a Tor onion service and keeps listening on `127.0.0.1`. Build the gateway with onion support first. The first build compiles arti and takes a long time.

```sh
cargo build --release -p harw-cli --features onion --bin harw
HARW_BIN="$PWD/target/release/harw"
```

If you set `CARGO_TARGET_DIR`, use `$CARGO_TARGET_DIR/release/harw` instead. Then start the launcher with the onion flags. Keep the onion directory between runs, because it holds the onion identity and the `.onion` address stays the same only while it is kept.

```sh
STATE="/tmp/harw-phone-onion-$(date +%s)"
"$BOOTSTRAP" serve --onion --onion-dir "$HOME/.local/state/harw-phone-onion" \
  --enrollment /path/to/harw-device-enrollment.json \
  --state "$STATE" --harw "$HARW_BIN" --auth-hub "$PWD/target/debug/harw-auth-hub"
```

Wait for the gateway to print `session onion  : reachable`. Before that it prints Tor bootstrap progress lines, and the first start can take several minutes. If it prints `not confirmed reachable after 180 s; continuing`, the gateway still runs, but check the phone connection before trusting it. The launcher writes the public profile with the `.onion` locator to `$STATE/harw-server-profile.json`. Render the QR with `./mobile/scripts/phone-qr profile`, which emits a v2 code when the profile has an onion route, or import the profile file as described for USB. No USB reverse or SSH forward is needed for this route.

On the phone, open **Connection**, leave **Onion only** selected, and tap **Connect**.
It never uses the saved direct endpoint on a Tor failure. The separate
**Tor first, then direct IP** option requires explicit consent and is not
appropriate when verifying Onion-only transport. The first Tor bootstrap on the phone can take one to two minutes and shows its progress in the app. When the link is up, the status chip shows `Live · onion`.

Keep these limits in mind:

- Tor gives no identity. The phone still needs its enrollment on the gateway and the pinned server key from the profile. A reachable `.onion` address proves nothing about who is answering.
- Tor may require a newer protocol than this build's arti 0.48. If the gateway or app exits with an outdated-software error, rebuild the gateway and the app with a newer harw.

### USB with the gateway on the same PC

Run the following on the PC while its gateway is active.

```sh
./mobile/scripts/phone-adb reverse 7443
./mobile/scripts/phone-adb push-profile /path/to/harw-server-profile.json
```

### USB with the gateway on a separate server

Keep the phone connected by USB to the PC. On the PC, open a separate terminal and keep this SSH local forward active.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:7443:127.0.0.1:7443 user@server
```

Back on the PC, create the phone-to-PC reverse and copy the server profile to the phone.

```sh
./mobile/scripts/phone-adb reverse 7443
./mobile/scripts/phone-adb push-profile /path/to/harw-server-profile.json
```

The phone connects to its own `127.0.0.1:7443`. ADB forwards that stream to the PC, and SSH forwards it to the remote server's loopback gateway. The server profile's endpoint and ML-DSA pin stay the same for both USB setups.

## Continue the same session on the computer

On the gateway host, open a second terminal and run `harw attach --socket "$STATE/session.sock"` with the test state path used by the launcher. The local socket and the enrolled phone use the same session host and tenant. Select a phone session on the computer, send a message, and check the reply in both windows.

## Exercise the app

1. In **Connection**, tap **Import profile** and select `Download/harw-server-profile.json`.
   Keep **Onion only** for the Onion test, or confirm **Direct IP only** for a dedicated USB/tailnet test profile. Tap **Connect**. Verify that the app lists sessions and shows the expected transport.
2. Create a session, open it, and submit a short message. Confirm the message appears once and the assistant reply streams into the transcript. In smoke mode the expected reply is **HARW MOBILE SMOKE REPLY**.
3. Open a second session in a new window. Send separate messages in both sessions and verify each window retains its own transcript. Rotate the phone and use Android's split-screen option to check the windows.
4. Leave and reopen the app while the foreground notification is active. Confirm the sessions are available and any running turn was submitted only once. Disconnect from the connection screen or stop the connection from its notification, then connect again.
5. To exercise a failed pin on the phone, create a copy of the valid profile and replace only its `server_public_key_hex` with the `public_key_hex` from the phone's enrollment. Push and import this altered profile while disconnected. Connection should fail before session access. Push and import the original profile to recover.
6. To check **Interrupt**, use a turn long enough to cancel while running. To check **Approve** and **Reject**, use an authorized real-provider setup with a harmless action that parks for approval and start the launcher with `--allow-approval`. The text-only smoke fixture cannot trigger an approval.

## Beta 79 handset checks

Use the [German candidate checklist](PHONE-TEST-BETA-79-DE.md) for separate
in-place upgrades from Stable 61 and Beta 78 to **0.4.20-beta.18 (79)**.
Check the [Persona revision](PHONE-TEST-BETA-79-DE.md#persona-version)
with its own grant. The [optional Status Hub](PHONE-TEST-BETA-79-DE.md#optionaler-status-hub)
can be tested independently of choosing a Personal UIA. Leave any check
without a matching test setup unverified.

## Beta 78 handover checks

Use the [German handset steps](PHONE-TEST-BETA-78-DE.md) with a staged
profile, synthetic messages and a matching test server. Record each
physical check as passed, failed or untested. Keep identifiers, addresses,
QR codes, message contents and reference files out of the report.

1. Upgrade **0.4.20-beta.16 (77)** in place using **Einstellungen →
   Update-Kanal → Beta → App-Updates**. Check **0.4.20-beta.17 (78)** under
   **Cloud-Verbindung** and verify the existing chat, profile and PIN.
2. Check chat over **Nur Onion**. For an eligible disconnected profile
   without a Hub or saved UIA, use **Status-Hub-QR-Code scannen**. Verify
   the Hub address, node ID and key fingerprint independently before saving.
   Compare both saved addresses and use **Chat-Einstellungen → Host-Status
   verifizieren** in an authorized Cloud chat.
3. Return to a slow ordinary reply. Once idle, use **Antwort nachladen**.
   Require a single prompt. Test **Antwort stoppen** on a separate live turn.
4. With only `Discover`, `ReadConversation` and `SendMessage`, check chat
   and denial of job access and admission. For a separate active Owner
   device test with approval enabled, require explicit `ObserveActivity`
   and `DelegateTasks` on the same grant. Export only the work reference
   for the confirmed message. The Owner reviews and confirms the
   `prepare-for-device` subcommand of `uia cycle-personal`
   for that exact source and read-only spec. Expect `prepared_for_device`
   with no launch.
5. On the originating phone, reopen the same UIA with **Gespräch zum
   Schreiben öffnen**. Check the original last pair. In **Jobstatus und
   Arbeitsreferenzen**, cancel one preview, then request a new one and
   confirm once. A changed pair or missing live receipt must block the start.
6. In a separate prepared case, suppress the acknowledgment after admission.
   Force-stop only the Android app. Reconnect and use **Auswahl erneut
   prüfen → Jobstatus und Arbeitsreferenzen → Jobstatus prüfen**. Verify one
   occurrence and one launch against the Owner’s status. Never resend or
   relaunch to resolve uncertainty.

## Beta 76 handover checks

Check Android version **0.4.20-beta.15** (version code **76**). Use the matching
gateway and a test profile with synthetic messages. A source build needs the
Kotlin UniFFI bindings generated from the same native library. The smoke gateway
above covers basic chat. Mark checks that need additional test infrastructure
as **untested** until that infrastructure is available. Record the route, result
and any error separately for each check. Keep keys, private files, QR codes,
message contents and confirmation tokens out of the report.

### Choose a model on the phone and check direct xAI

1. Open **Menu → Settings → Providers on this device → Lokal**. Under **Provider
   hinzufügen** choose **xAI**, check `https://api.x.ai/v1`, enter an enabled
   model ID and a test credential, then tap **Prüfen und speichern**. Use
   **Aktivieren** on a different route to set the profile default. Choosing
   xAI for a **Local** chat still sends that chat's prompts to xAI.
2. Open **New session (+) → Local**. Tap **Start on this device** if needed.
   Tap **Model** or the current model name, then choose xAI and the saved ID.
   Send a numbered list request with a distinctive last line. Reopen the chat
   and check its model in **Chat-Einstellungen** (sliders). A second new chat
   should retain the profile default. In the first chat, choose **Profil-Standardmodell
   verwenden** to remove its override. Verify the next reply uses the default, then
   reselect xAI in that chat.
3. For an offline comparison, finish installing a GGUF under **Settings → Local
   models** and explicitly select it in another local chat. With networking off,
   the GGUF chat should answer. A fresh request in the xAI chat should fail
   without sending to a different provider or using the GGUF.
   Restore networking and check that the choice persists.

Repeat the list request in a **server Personal UIA** bound directly to xAI
using the setup below. Compare the received ending with the reopened transcript.
A short answer alone cannot establish an output limit. A Personal UIA history
row marked **Message excerpt** shows only part of the stored message.
For a candidate with **Read more**, [check the stored ending](#read-a-long-server-personal-uia-message)
separately from the provider request.

For a conclusive check, use a test build that inspects the final JSON field
names before HTTPS dispatch. Keep only the presence or absence of the fields.
On both routes ordinary foreground replies to direct xAI must omit `max_tokens`,
`max_completion_tokens` and `max_output_tokens`. Cover Chat Completions and
Responses when configured. An explicitly bounded summary and a bounded Azure
Foundry deployment should keep their limits. The local context reserve still
applies. Mark the field check **untested** if only the phone was available.

### Verify Owner status for one Cloud chat

Use an existing [static Owner and Status Hub test deployment](../docs/planning/99-cloud-hub-mtls-tor/owner-placement-listener.md#liveness-and-exact-client-selection).
It needs distinct pinned Owner and Hub Onion services, a current placement report
and an Observe grant for this exact device and session. The Owner, Hub and phone
must have separate node identities and keys. [Managed Owner Status](../docs/design/managed-owner-status.md)
has separate provisioning.

1. In **Settings → Cloud connection** select the saved Owner profile. If the Hub
   is absent, disconnect, choose **Onion only** and use **Add Status Hub from
   file** or **Scan Status Hub QR code** with the separate [operator-issued Hub document](../docs/setup/gateway-route-preference.md#add-the-hub-to-a-saved-owner-profile). Compare the Hub address, node ID and SHA-256 fingerprint over a
   trusted second channel before **Details match, save**. Cancel a mismatch.
   A pending personal receipt or saved selection can block linking. Resolve
   receipts first. The chat address must stay unchanged.
2. Connect over Onion. **Configured · not independently verified** is expected
   until an explicit read succeeds. Open the authorized Cloud chat, then
   **Chat-Einstellungen → Verify owner status**. Check **idle**, **active**,
   **interrupted** or **failed** against the Owner. The connection page should
   say **Last check on this connection succeeded**. Close and reopen the sheet.
   It should wait for another tap before showing a fresh result.
3. On a separately enrolled CLI test client with both aliases pinned in its
   active profile and its own exact Observe grant, check the same session.

   ```sh
   harw gateway control --host OWNER_ALIAS fenced-owner-status --hub HUB_ALIAS SESSION_ID
   ```

   Each client starts authentication as each circuit opens. In a controlled
   test, delay one dial at a time within its timeout. Both clients should still
   verify the status after both links authenticate. Close the sheet during
   a read and switch chats. No result should follow you. Use a second chat
   with no Hub Observe grant for either client. The phone should report
   **Owner status could not be verified** and the CLI should fail. Ordinary
   chat should remain usable.
   No direct or single-peer retry should occur. A Local or direct-IP chat
   must have no **Verify owner status** action.

### Change the server UIA role and verify the next message

Use an isolated Linux Onion listener with `[session_listener]` enabled,
`onion = true`, `share_profile_sessions = "continue"`, the matching
`share_tenant` and at least `tier = "maintainer"`. Use an existing pinned
Owner device with Observe, Control and explicit Approve access. Set
`HARW_UIA_MODEL_OWNER_DEVICE` to that registry device ID in the listener's
service environment before startup. The approval device alone cannot enable
this change. Check that the server negotiates management access and
`uia.models.stepup.v1` with this phone.
Use a secure Android screen lock and two enabled, catalogued models at an
approved destination. Start with an explicit UIA selection and record it so
you can restore it from the phone.

For an already provisioned test UIA, the Owner can preview the following
commands in the corresponding server profile. Replace the placeholders.
Review each preview before repeating that command with its own `--confirm TOKEN`.
The device here is an Owner device, so the grant takes no `--expires-at` and
lasts until you revoke it. A date is refused for it. For any other device,
`--expires-at` sets an absolute end, at most 366 days ahead. Review all intended
capabilities together when replacing a device grant.

```sh
harw uia configure-personal-model --device DEVICE --instance UIA --follow-profile
harw uia grant-personal --device DEVICE --instance UIA \
  --read-conversation --send-messages --observe-activity
```

Confirming the first preview authorizes the current provider destination to
receive conversation history on future messages. To approve a second
destination, include `--allow-profile-provider OTHER_ID` in both the
preview and confirmation after reviewing the additional provider. Load
the initial binding at gateway startup. A UIA configured with `--from-profile`
keeps a one-time selection. Use such an instance as a comparison.

1. Choose the phone UIA under **Settings → Personal UIA → Local**. Open
   **Menu → Personal UIA** (the shortcut can show its name) for its private
   chat, and use **New work session** for a local draft. With an existing
   draft for a different UIA, cancel the proposed switch and check the
   original text and model. Choose the authorized server UIA under
   **Settings → Personal UIA → Cloud**, open Personal UIA on the Cloud tab,
   wait until the conversation has opened by itself, send a synthetic message
   and use **Read latest messages**. Check the initial provider and model on the test
   server. Repeat with the one-time selection.
2. Open **Settings → Cloud models and providers → Cloud → Rollen** and select
   the UIA role. Pick **Provider** and **Modell**, then **Änderung prüfen**.
   Compare the old and new IDs in **Änderung bestätigen**. Tap **Abbrechen**
   and reload the catalog. The original choice must remain. Repeat with an
   expired review or disconnect before confirming. Reconnecting must require
   a new review. A second device without this permission cannot save a change.
3. Repeat with **Bestätigen** and complete Android device authentication.
   Check **UIA-Modell gespeichert** and reopen the catalog. If the connection
   breaks during confirmation, check the saved value before any retry.
   The effort setting and unrelated roles must stay unchanged.
4. Use **Settings for the server UIA**, then open Personal UIA again and a fresh conversation
   for writing. After the gateway refreshes its binding, verify the next
   request reaches the selected model. The one-time selection must keep its
   previous model. A running ordinary chat keeps its existing selection.
   Check the role in a newly started session that inherits the profile.
   In a separate negative test, select an enabled server provider outside
   the UIA’s approved destinations. That UIA must refuse to send to either
   the old destination or the unapproved one.
   Restore the initial test role through the same review flow.

### Check disclosures, completion notices and pending approvals

- **Two disclosures.** On the final model route use a synthetic fact named
  `timezone` and a test UIA with Persona metadata. Review separate
  [Persona and fact disclosures](../docs/design/personal-uia-persona-disclosure.md)
  for the same device, instance and destination. Use an expiry no later than
  the device grant. Preview and confirm the Persona first. Before granting
  the fact, send `/recall+persona timezone When should we meet?`. Expect no
  provider request. Then preview and confirm the fact with identical input.
  Each command needs its own reviewed `--confirm TOKEN` on the second run.

  ```sh
  harw uia persona --device DEVICE --instance UIA grant \
    --expires-at EXPIRY --allow-canonical-readership
  printf '%s\n' 'UTC' | harw uia memory --device DEVICE --instance UIA grant \
    --fact timezone --expires-at EXPIRY --allow-canonical-readership
  ```

  With both grants current, repeat the combined message. Expect one request
  containing both approved data sections. Check `/persona Describe yourself` and
  `/recall timezone When should we meet?` separately. Each should include
  only the requested section in the new request. Earlier replies may
  already contain disclosed text. Let one grant expire and repeat the combined
  request. It must stop without a partial disclosure. Check message status
  or read the latest messages before resending an unconfirmed turn.
- **Verified completion.** Obtain a private status selector for a completed
  test Intent Cycle with verified criteria awaiting Owner acceptance. The
  Owner can export it in a private test directory using a fresh filename.

  ```sh
  harw --json uia cycle-personal --device DEVICE --instance UIA \
    export --trigger TRIGGER --work WORK > cycle-status.json
  ```

  In that server UIA open **Job status and work references → Import job
  reference**. Check the criterion count and pending Owner decision. Tap
  **Mark as read on this device**, then **Check job status**. After an
  Owner restart, use **Reauthorize saved job**. Restart the app and import
  the current reference again. The notice should stay hidden on this
  profile and device. The Owner decision stays pending and another
  authorized phone still sees its own notice. A
  [WorkDriver reference](../docs/design/personal-uia-workdriver-observation.md)
  or an unverified completion must never offer this marker.
- **Pending chat approvals.** Use two harmless requests on the approval-enabled
  gateway from [Exercise the app](#exercise-the-app). Disconnect before deciding
  and reopen the same session. Use **Review** or **Open list**. Verify the
  original action and scope before **Einmal erlauben** when offered. Use
  **Ablehnen** on the other request. Confirm only the allowed action ran once.
  A decision already made elsewhere must disappear on refresh. On an incomplete
  replay, requests remain read-only until **Reload** restores the missing
  details. A device without Approve must never submit a decision.

## Read a long server Personal UIA message

Use a candidate APK with matching Kotlin bindings and native library. Record
the APK and gateway revisions separately from the Beta 76 checks. Connect
over **Onion only** and use a test UIA with conversation read access. Have
the staging provider return a synthetic reply longer than 32 KiB of UTF-8
text with a distinctive ending. Keep message text out of the report.

1. Choose the UIA under **Settings → Personal UIA → Cloud**, open Personal UIA
   on the Cloud tab and tap **Read latest messages**. The first section contains up to 16 KiB.
   Scroll to **Read more** below the reply. Tap it once and check
   **Assistant · Continued** and **Section 2** in the protected dialog.
2. Tap **Back to conversation**. The first section stays in the history.
   **Reopen last section** shows the last section read for this message
   without contacting the gateway. Each tap on **Read more** replaces the
   section in the dialog. Check the section numbers, ending and
   **End of message**. Reading must never send a prompt.
3. To start over, tap **Read latest messages**. Use **Read older messages**
   to find an earlier entry. Changing pages discards the previous page’s
   sections. If the gateway accepts basic history without section reads,
   expect **Message excerpt** without **Read more**. Paging back cannot
   retrieve the missing ending.
4. If **This page has expired** appears, the page can no longer load sections
   or older messages. With the same selection still open, check that the
   last verified section can still be reopened. For read-only access, tap
   **Read latest messages** to refresh. If you have an unsent draft, check
   that it is read-only on the expired page, then tap **Open conversation
   for writing**. Verify the draft becomes editable only after the gateway
   confirms permission to send again. Leave it unsent. Pausing the app
   or changing the selection clears this draft.

Use the [candidate walkthrough](../docs/planning/pr180-persistent-uia/android-walkthrough.md#long-message-checks-on-a-candidate-build)
for controlled failure and compatibility checks. Mark any unobserved case
**untested**.

## Stop the test

Disconnect on the phone, run `./mobile/scripts/phone-adb remove-reverse 7443` on the PC, then stop the SSH forward if one was used. Stop the bootstrap process with Ctrl+C. The test home remains at the path you selected. The same debug APK can be reinstalled with its app data intact.

This test covers the current hosted-session protocol. File replication, local-agent relay, and the later compute-plane phases require separate delivery. The host smoke test exercises the gateway and Rust client. Signing and packaging checks exercise the APK artifact. USB, Android Keystore, multiwindow, notification, and physical-phone behavior are checked on the phone.

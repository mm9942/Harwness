# Pause, retire or hand over a personal assistant

These commands run as the gateway operator on the Linux `onion` build.
Use the active profile and the exact device and instance identifiers. The
device needs current Owner membership. For remote chat and authorized
lifecycle controls see [the client guide](personal-uia-chat.md).

## Pause and resume

```bash
selection=(--device "$DEVICE" --instance "$INSTANCE")
harw uia lifecycle status "${selection[@]}"
harw uia lifecycle pause "${selection[@]}"
harw uia lifecycle pause "${selection[@]}" --confirm "$PAUSE_REVIEW"
```

Read `confirmation` from the preview after reviewing the operation, instance,
coordinator, epoch and revision. Only a response with `state` equal to
`applied` establishes a completed change. A different target, record,
membership or epoch requires another review. The stored status has
`runtime_verified` set to false. Verify the actual mount and model route
separately before relying on live chat.

Pausing fences new messages and work. Authorized readers can still consult
retained history. Drain any active work separately before moving storage.
Use the same two-step procedure with `resume` to activate this instance.
Reopen clients that hold an older selection. `retire` permanently closes a
paused instance and keeps its records. Review device grants separately and
withdraw access using the existing revocation procedure.

The catalog stores each instance independently. A profile has a bounded
roster of 64 installed entries and paginated discovery. Device grants filter
the directory before display. A name never replaces the exact instance ID.

## Hand over one authoritative volume

This procedure preserves the logical coordinator, issuer, instance and
conversation. It requires exclusive access to one authoritative profile
volume and a separately protected way to retain the same issuer. Inventory
the other instances, jobs, grants and routes on that volume before taking
it offline. A profile using the dedicated `private-writer-v1` namespace
requires its own writer procedure. Do not remove writer markers.

1. Prepare private Harw homes on both machines. On each host run
   `harw uia lifecycle receiver --create` as the operator. Record the
   destination `receiver_id` over an independently trusted channel and
   compare it with `harw uia lifecycle receiver` at the destination.
   The receiver binds the local machine identity to a private key in
   `$HARW_HOME/.personal-uia-receiver`. Leave this key on each machine,
   outside the moved profile. Protect the destination key for future mounts.
2. Pause the exact instance at the source. Stop admitting work to the
   volume, let active turns settle and release the transcript writer.
   Confirm that the Owner membership authority remains available.
3. Review `harw uia lifecycle release --recipient "$RECEIVER_ID" "${selection[@]}"`.
   Check the recipient and retained checkpoint. Repeat the command with
   `--confirm "$RELEASE_REVIEW"`. This step is irreversible. The source
   cannot resume the released instance.
4. Shut down the source gateway and fence its access to the volume. Move the
   authoritative profile, including its durable epoch, catalog, transcripts,
   grant store and dependent state. Preserve private ownership, stable
   identifiers and the independently managed issuer. Keep the source offline.
   Never boot a backup as a second writer.
5. Start the destination gateway so it acquires a later host epoch. Inspect
   `status` and review `harw uia lifecycle accept "${selection[@]}"`. Repeat
   with `--confirm "$ACCEPT_REVIEW"`. A changed transcript, different
   receiver or old epoch blocks acceptance. Keep the volume isolated if
   any of these checks fail. Preserve the release record for investigation.
6. The accepted instance stays paused. Review the route, membership,
   workspace bindings and grants on the destination. Use `resume` with a
   fresh confirmation and restart the gateway to mount the accepted
   instance. Rediscover it from an authorized client. Check its original
   identity, previous cursor and one new receipt before reopening traffic.

A missing destination key or an unreachable coordinator gives no other host
permission to take over. Recover custody of the intended destination using
your existing private backup and access controls.

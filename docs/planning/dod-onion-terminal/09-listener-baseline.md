# Local listener baseline

This optional [D2](01-dod.md#d2-event-coverage) comparison covers one Linux network namespace per Sentinel. It uses the existing local socket poll. It opens no connections, contacts no peers and changes no rule, throttle, learned history or response policy.

1. Review the intended TCP listeners and unconnected UDP sockets independently on the host. Require a fresh, custody-verified health export for the intended host and active configuration. Compare its `config_digest` with the reviewed configuration's BLAKE3. Record `coverage.listener_baseline.observed` from the reviewed poll. Never automatically approve a first observation.
2. The local administrator provisions `/etc/harw-dod/listener-baseline` as a single regular root-owned file readable by Sentinel. Every path component must be root-owned and protected against group and other writes. Use three ASCII lines, each terminated by LF, replacing both placeholders with 64 lowercase hex characters.

   ```text
   harw-listeners-v1
   <config_digest>
   <observed>
   ```

3. Independently pin the BLAKE3 of the exact reviewed file bytes with `--listener-baseline-revision <hex>` in the protected Sentinel service command. Restart after approval or rotation. Without this option Sentinel never opens the file. To withdraw approval remove the file and remove the option before restarting.

The inventory preserves multiplicity. Each socket contributes the BLAKE3 of its table name (`net/tcp`, `net/tcp6`, `net/udp`, `net/udp6`), uppercase local address hex in kernel table order, decimal local port and decimal socket UID, separated by single spaces without a final newline. The inventory digest covers `harw:local-listeners:v1`, one zero byte and the sorted raw 32-byte hashes. It describes sequential table reads and makes no claim about process identity or changes between polls.

In health and on `listener-new` rows, `matches` compares the whole observed inventory. A verified `revision` is the approval file digest. A changed inventory yields `false`. A requested approval with no revision means rejection, including config mismatch, loss, damaged bytes or replacement of the pinned file. Restore a reviewed file and restart. Missing tables, incomplete reads, event loss, empty inventory or over 4096 listeners leave the comparison unavailable. A missing comparison never proves absence. The separate `listener_history_digest` describes learned state and confers no approval. Historical rows describe their original poll only.

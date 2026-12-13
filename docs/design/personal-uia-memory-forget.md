# Forget a named Personal UIA fact

A local owner can revoke a stored fact's processor disclosure and remove its local copies for one enrolled device and one Personal UIA.

```sh
harw uia memory --device DEVICE --instance UIA forget --fact FACT
harw uia memory --device DEVICE --instance UIA forget --fact FACT --confirm TOKEN
```

The preview identifies the fact, device and canonical conversation without reading the FactStore contents or contacting a model. The token confirms the exact current fact record. Review again if an edit, regrant or other owner action changes that record. Expired and already revoked fact disclosures remain eligible.

The coordinator saves a revoked revision before removing local fact generations, including older and interrupted copies in that fact's private device slot. The tombstone retains the revision and digest for stale-confirmation rejection. If local cleanup is interrupted, future recall stays disabled. Obtain a fresh preview to finish cleanup.

Previously delivered model requests, saved conversations, the original job result, copies authorized for other devices and backups have their own retention. This command removes the local fact and its lookup authority. It does not securely overwrite storage media.

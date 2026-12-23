# DoD + Onion Terminal: next integration programme

Status: DRAFT. Baseline a6da2591d5f6de605b2a994f6061d95d794c90d9 (feature/onion-cloud-files); dev 42b85317b15bc2baef362ebd00b51239d7c89324. Stacked PR: retarget to dev only after the baseline is integrated and compare again. Do not merge unrelated history twice.

## Outcomes
1. Complete Detect and Defend across a real Linux node, with bounded observation, independent authorization, verifiable containment and recovery.
2. Human-operated interactive terminal over the existing authenticated Onion transport, alongside Cloud Files.
3. Human remote commands and Harw management operations from a local chat without confusing the session owner with the execution target.
4. Local agent sessions can request individually granted remote tools using R18; no automatic general shell access.
5. Common CLI/TUI/Android node and security views. SDK follows the same typed interfaces.

## Work packages
| ID | Owner | Deliverable | Depends on |
|---|---|---|---|
| A0 | Integration | baseline, CI, branch reconciliation | — |
| D1 | Sentinel/rules | close F1/F3/F6/F7/F8, accurate sensor health | A0 |
| D2 | Sentinel/probes | process, network, integrity and service events | D1 |
| D3 | runtime/dispatch | durable bounded triage consumer | D1 |
| D4 | Escalator/Warden | independent approval, enforcement, verification | D1 |
| T1 | protocol/runtime | terminal frame contracts, PTY lifecycle | A0 |
| T2 | node ingress | explicit grants, identity/revocation, separate stream | T1 |
| T3 | CLI/mobile/TUI | terminal emulator, local/remote selection | T2 |
| C1 | command runtime | human command stream and typed results | T1,T2 |
| R1 | ToolHost | individually granted remote tools | T2 |
| R2 | runtime/mobile | local+remote placement and schema projection | R1 |
| U1 | client surfaces | security center, terminal and job correlation | D1,T3 |
| V1 | verification | Linux VM, physical Android, CI, deployment | all |

Parallel lanes: D1/D4 design, T1, and R1 design. D4 changes must not be coupled to terminal transport or model runtime. No automatic defense enabled by this PR. No new endpoint is enabled by the protocol-only slice.

## Files
- [Detect and Defend](01-dod.md)
- [Terminal and process lifecycle](02-terminal.md)
- [Remote commands and tools](03-commands-tools.md)
- [Client and deployment](04-clients-deployment.md)
- [Verification and ledger](05-verification.md)
- [Mobile DoD Security Center, alerts and operator inbox](06-mobile-dod.md)
- [DoD watch and optional wake delivery](07-dod-watch-deployment.md)
- [Filesystem metadata in a disposable Linux VM](08-filesystem-metadata.md)

Existing governing plans: PL-97, PL-100, PL-65, PL-99, R18. This is a continuation, not a replacement. Preserve unsafe_code=forbid, existing release/package gates, small Warden TCB, and separate human/agent/admin capabilities.

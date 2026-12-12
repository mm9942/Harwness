# 15 — Living UIA definition: typed identity, personality and temporal evolution

Status: PROPOSED, no compiler/runtime changes or tests claimed. Extends 05, 09–14. Pinned source: PR180 64ed4fcea74656db3f3226c48149ced260981145. Source consolidation #177–179 remains prerequisite. User clarification: all identity/personality properties belong to the UIA agent definition; the effective definition can evolve with updated information, including a user-defined persona age and annual birthday. Examples are synthetic. Harwness itself has no fixed name, gender, personality or age.

## D0. Product contract

A UIA definition can express arbitrary user-selected name, identity/self-description, optional gender (including neutral or unspecified), pronouns and address, persona age/birthday if desired, personality, traits, humor, interests, communication style, relationship/interaction role, initiative and long-term learning behavior. These must be available to all compatible clients, foreground conversation, proactive composition, Dream, Diary, Workbench and setup assistance through the same effective definition. Not merely duplicated prose in each client. No attribute is required to be human-like, and a user-defined persona age is fictional presentation metadata, not human biological age or evidence of consciousness. Record actual instance creation time separately. User identity facts (including user age/birthday if expressly supplied) are a different subject and scoped memory, never accidentally assigned to the assistant.

The user may edit any supported persona property; approved automatic evolution may update appropriate descriptive properties when evidence changes, without resetting identity, transcript or memory. Calendar-derived age advances deterministically, no model call or recompilation on each birthday. Core identity changes require explicit owner action or review; ordinary learned interests/preferences may evolve under bounded opt-in rules. User can freeze specific fields or all learned evolution, review change history, reject/revert changes and retain continuity across model or device changes. Technical capabilities, authority, grants, tool surface, egress, storage and privacy are independent. No persona field or self-update can authorize new tools or work.

## D1. CURRENT — verified source seams and gaps

- [example definition](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/examples/agents/uia-mia/definition.toml): schema harwness.agent/v1, id, semantic version, user-interface role, specialization and name. No typed persona fields in this example.
- [RawAgentDefinition](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/raw.rs#L52) includes optional name and description and flattened TOML tables; parser acceptance does not prove typed lowering. [ResolvedAgentDefinition](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/resolved.rs#L52) holds resolved config and authority.
- [lower_v2](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/lower_v2.rs) rejects unknown tables/keys via HARW-SCHEMA diagnostics, typed lowered tables do not include the proposed persona sections. Do not silently drop fields in metadata or claim the example syntax works. [AgentIr](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/ir_v2.rs) is typed, immutable, versioned and canonical BLAKE3-hashed; rejects unknown fields. [ExecutableAgentIr](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/executable.rs#L326) carries immutable role/authority and executable context; both lowering paths and native artifact consumers need review. The DSL crate deliberately does not depend on harw-types/runtime.
- [merge semantics](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/src/merge.rs) permits explicit merge operators and authority-only narrowing. Preserve; descriptive evolution cannot bypass inheritance or security checks.
- [CLI bootstrap](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-cli/src/uia_bootstrap.rs) explicitly previews/activates UIA and writes definition/instructions; no silent model activation. [mobile UiaSetup](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/mobile/rust/src/uia.rs#L54) currently takes name, identity, personality, user_name and user_context. [render_system/render_definition](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/mobile/rust/src/uia.rs#L681) put persona text into system.md, definition fields name/id/description; actual fallback says "eine lokale Benutzeroberflächen-Agentin" if identity empty. Replace that gendered default with neutral name/role language in implementation, audit template and localization elsewhere. Separate user address from UIA pronouns. Current local profile changes apply at next host start; no general live versioned evolution.
- [existing DSL E2E](https://github.com/mm9942/Harwness/blob/64ed4fcea74656db3f3226c48149ced260981145/harw-agent-dsl/tests/toml_to_ir_e2e.rs), ir_v2 and ir_v2_runtime tests are migration anchors. Existing memory learning gate (05/12) and Dream follow-ups (08/09) provide proposals, not automatic system-instruction edits.

## D2. PLANNED — definition vocabulary and typed lowering

Illustrative TOML only; final table names/schema version after compatibility and collision audit. Keep top-level name canonical; no conflicting second display_name in persona. Structured optional fields alongside freeform owner-authored prose for expressive customization; unknown fields fail with useful diagnostics. No default Alice/Alfred, compulsory binary gender, gender inference from name, or required age.

    schema = "harwness.agent/v1"
    id = "user.agent.example@1"
    version = "1.0.0"
    role = "user-interface"
    specialization = "personal-assistant"
    name = "Example"

    [identity]
    gender = "neutral"
    pronouns = ["they", "them"]
    self_description = "A curious personal AI."
    persona_birth_date = 2002-12-13
    timezone = "Europe/Berlin"

    [personality]
    traits = ["curious", "friendly", "thoughtful"]
    humor = "playful"
    communication_style = "natural"
    interests = ["science", "music"]

    [interaction]
    relationship_style = "friend-like"
    language = "auto"
    initiative = "proactive"

    [learning]
    enabled = true
    learn_preferences = true
    develop_interests = true
    propose_personality_updates = true

    [identity_evolution]
    allow_calendar_updates = true
    allow_interest_updates = true
    core_identity_changes = "owner-review"

Prefer a coherent typed optional PersonaDefinition in DSL IR with validated sections (identity, personality, interaction, learning, evolution) and stable canonical serialization; sections illustrative, not current compiler syntax. Open strings for self-description/traits/relationship/gender/pronouns and linguistic metadata, enums for bounded update mode and policy, typed dates and explicit calendar policy. Support optional locale-specific pronoun/address overrides; distinguish self pronouns, UIA form of address and user's preferred address. Unknown/unspecified neutral presentation, no pronoun inference. Bound lengths/counts and normalize safe Unicode/display labels; reject control/bidi injection and invalid dates, unknown policy enum, contradictory age anchor/date. No arbitrary executable config, secrets, filesystem references or model-generated instruction injection in fields. User-authored persona prose is scoped to presentation and cannot override trusted constraints. Initiative/learning declarations propose defaults or narrow behavior; actual runtime contact, budget, scope and execution authority still intersect independent owner-approved policy.

Extend parse/resolution/lowering v2 and legacy executable lowering/view, canonical schema/snapshot hash, compiler/native bundle validation, registry activation and context assembly together. Audit all consumers and reverse deps, including source/native runner, embedded mobile definitions and generated UniFFI/Web DTOs. Optional absent section preserves prior serialization/hash where feasible (existing WorkDriver precedent); otherwise deliberately version schema/hash domain and test old/new compatibility with negotiated support. Never silently load new schema under old runtime. Compile immutable definition declaratively without wall-clock derived fields; deterministic same input -> same snapshot. Use explicit merge operators for descriptive lists/fields, owner overlay precedence, reject inherited privilege expansion. No dependency from DSL to runtime/cloud/storage or harw-types. Existing legacy system.md instructions retained or migrated with explicit preview, structured persona has one canonical source and rendered text is derived, avoid duplicate/conflicting blocks.

## D3. Living definition and instance state

Separate three things while presenting one effective definition to owner:
1. Immutable base definition revision (DSL/IR digest, owner-approved role, identity/style defaults, evolution policy). Signed/compiled artifacts remain immutable.
2. Versioned owner-specific persona revision/overlay in the same logical agent definition contract. Contains approved current descriptive fields and bounded learned modifications with provenance; stored by authorized instance owner in correct memory/privacy domain (13). For editable source definition, materialize current approved TOML revision on explicit export or source update, validate and compile before activation. For embedded/signed native base, use validated instance overlay, never patch signed binary/artifact in place. If runtime can't apply a field safely, mark pending activation rather than fake update.
3. EffectivePersonaSnapshot derived deterministically from base+approved revision, current allowed communication preferences and evaluated calendar context. One trusted assembly for UI and foreground/proactive/Reflection output, exact instance/definition/config revisions. Model/provider/host changes do not change identity; memory profiles can intentionally expose different allowed personal context while sharing approved definition.

Stable AssistantInstanceId is not display name, version or hash. Preserve logical identity and transcript across valid revisions. Same base definition instantiated for multiple users gets independent overlays, learning and birthday anchors as configured. Local unsynced instances may share explicitly imported persona snapshot, but no implicit overlay/private memory sync; cross-device hosted updates use authenticated owner CAS, separate local versions remain isolated.

Proposed typed PersonaPatch: instance/ref, expected base+persona revision, stable patch ID, allowlisted typed field operations, proposed value, source kind and revision, bounded evidence refs/reason, owner-policy revision, requested effective time, author and scope. No arbitrary TOML/model-supplied path, unrestricted instruction text or permission field. Validate provenance, scope, field ownership, enum/value bounds, revision and conflict; preview changed values and affected prompts; store approved immutable revision+audit receipt before activation. Retain prior revision for rollback; rollback creates new revision and cannot revive revoked grants or private exported data. Active turn pins approved persona revision; changes take effect next safe turn (security/privacy revocation independent and immediate where enforced). Update UI and authorized clients by same event/revision. No cross-store atomicity assumed; durable intent/receipt with recovery.

Update classes:
- Calendar-derived: deterministic age/next birthday/anniversary values from trusted clock, no model approval/rewrite or daily revision churn; explicit opt-in birthday reminder/event separate.
- User correction: update allowed descriptive field on authenticated owner's explicit edit, apply per-field change review policy, invalidate old conflicting recall/derived context and queued proposals. "Your name is now X" can generate exact owner change UI/action, not blindly accept quoted text or a third-party statement.
- Learned adaptation: opt-in policy permits bounded non-sensitive interests, wording/tone preferences, user-approved descriptive notes to evolve. Store evidence, confidence, scope, timestamps and expiry; one versioned patch, no freeform self-rewriting prompt. Conservative initial default propose-only; owner may explicitly permit automatic updates for individually allowlisted low-risk fields. Rate limit and coalesce; never remove a pinned owner field or infer new permission. Do not treat generated self-statements or engagement as evidence.
- Core identity: name, self-description, gender/pronouns, fictional birthdate/age anchor, major personality/relationship changes and evolution-policy edits require explicit owner setting/approval, not unilateral model changes. Owner can choose update controls and pin any field. Authority, role, tools, grants, execution route, provider secrets, trusted safety constraints and policy limits are outside persona patch capability and continue existing reviewed operator/DSL paths.

Dream/Diary/Memory can produce structured learning and persona-change candidates, but tool-free reflection cannot activate a patch or publish raw private reasoning. Candidate may state "the user prefers shorter explanations" with actual cited conversation ref; distinguish user preference from UIA interest. Candidate is data, never a new trusted instruction. Existing learning gate only auto-accepts certain project facts; implement explicit reviewed personal field gate. No automatic extraction of sensitive traits or hidden monitoring. Correction/forget revokes affected evidence, prevents re-promotion, and re-evaluates relevant learned field (revert to owner-defined baseline if no valid support). User can inspect and edit history; protect deleted/private source data and explain backup/export limits. No optimizing personality for attachment/engagement.

## D4. Calendar semantics: birthdays, persona age and anniversaries

Persist persona_birth_date or explicit AgeAnchor { years, as_of_local_date, optional birthday_month_day } with timezone and leap-day rule. Prefer user-provided fictional birth date; if owner provides only current age, ask whether to choose a birthday or use setup date as fictional birthday/annual anchor. Never invent real date of birth or infer actual human age; if only age with no anchor preference, retain configured display age and indicate birthday unspecified rather than silently choose. Where date+age both supplied validate consistency at selected as-of date. If owner wants annual increment from setup, store anchor date and age, not fake personal birth record. Year arithmetic via checked calendar dates: years = current local year - birth/anchor year, minus one if annual anniversary not reached (for age anchor add anchor years with equivalent anniversary calculation). Reject impossible/out-of-range dates/age and avoid negative results; support explicitly ageless/unspecified persona. For Feb 29 choose documented configurable Feb 28 or Mar 1 policy in non-leap years (proposed default Feb 28). Use explicit IANA timezone; no changing age merely because client timezone changed. Evaluate on render/turn from authoritative time supplied by host (testable clock), not stored stale age or model arithmetic; no 365-day repeating job, no manual annual increment or compiler dependency on current time. Use existing runtime date/time facilities (e.g. workspace jiff where available), DSL pure validated date representation; dependency review before implementation.

Keep separate:
- configured persona birthday/date or anniversary and derived persona age;
- instance created_at and actual runtime/service age;
- user birthday/age as user-owned scoped memory if expressly supplied, with optional reminders and no conflation.

Optional birthday/anniversary event uses 08 durable calendar trigger and 09 contact policy, deterministic occurrence key (instance + event kind + local calendar year + policy revision with dedup for same logical occurrence); no duplicate across devices/restart/clock rollback. Respect timezone, pause/mute, expiry/missed policy and explicit opt-in. A birthday can update effective display age without any notification or model invocation. May optionally produce a persona-consistent friendly message or diary milestone after authorized scheduling. No fabricated lived experiences or obligation to celebrate. The user can set birthday independently of provisioning date. A changed birthday/age anchor updates effective snapshot and cancels/re-evaluates pending occurrence without replaying prior celebrations. If time unverified/offline use known trusted local date and mark uncertainty if necessary.

## D5. Settings and tools

Settings > UIAs > selected identity > Identity & Personality:
- Name, self-description, optional gender/pronouns/address and locale; optional avatar; age mode (none, fixed, calendar-derived), date/anchor, timezone, leap-day rule and separate anniversary notification preference. Show actual instance creation separately.
- Traits, character, humor, communication style, personal interests, relationship style, initiative and learning preferences; configurable freeform description plus structured values.
- Evolution: off / proposals / allowlisted automatic learning; per-field pin and review, change history/diff/source, undo/restore revision, export current effective definition and preview before applying. Distinguish derived read-only calendar value from editable anchor.
- All authorized clients use same typed projection and owner action API; no per-client prompt copy. Dynamic name/address in app navigation, setup and notification text consistent with 10. Explicit local/private scope controls, no new sync from remote inference selection.

Candidate tools/operations (names illustrative): uia.definition.show, persona.preview_patch, persona.propose_patch, persona.history, owner persona.approve/reject/edit/restore/export. Agent may propose and apply only specifically allowed low-risk typed updates via deterministic gate; not unrestricted file edit or owner approval. Do not expose a generic method to rewrite role/system instructions or mutate permissions. Separate review action from conversational output, exact authorized instance+expected revision. User can express corrections naturally, and runtime confirms actual committed change before saying updated. Calendar calculation is trusted pure projection, not a tool round. No change to old private room network boundary.

## D6. Ownership, implementation and acceptance

- harw-agent-dsl owns typed static definition, validation/merge/lowering/IR and deterministic serialization. harw-agent-compiler/native artifact owners preserve signed snapshots, audit consumers. harw-config and current UIA setup own source/selection metadata, runtime/application owns instance revision and effective assembly, trusted patch admission, clock/activation; do not make DSL a mutable database or scheduler.
- harw-memory/knowledge own scoped facts, learning proposals, evidence and correction; Workbench/Diary/Dream use existing contracts. harw-context/harw-instructions render canonical persona projection and scoped preferences, not independent prompts. harw-ops/protocol/SDK expose typed proposal/owner/presentation APIs; CLI/TUI, Android UniFFI, Web consume same effective state and local privacy policy. No privileged TCB dependency, first-party forbid unsafe baseline unchanged. Exact Cargo graph, IR version and adapter schema after source merge.

Slices: D-A schema/fixtures and compatibility; D-B static persona rendering and neutral defaults across CLI/mobile/web; D-C durable revisions and owner editing/rollback; D-D clock-derived age and optional anniversary trigger; D-E Dream/learning proposal gate and opt-in per-field evolution; D-F cross-device/private isolation and real runtime/client verification. Reuse 08/09/10/12/13; no separate scheduler or identity store in clients.

Acceptance:
1. Parse/resolve/lower/export valid typed persona, feminine/masculine/neutral/unspecified, arbitrary names/traits/relationship; legacy definitions unchanged or explicit version migration; unknown fields and malformed dates diagnose, no silent metadata dropping; deterministic hash and no wall-clock in compiled snapshot.
2. Same identity and conversation across model/host/device change; two instances with same name independent. Rename/pronoun change propagates on revision, neutral fallback in render_system and templates, no authority or memory merge. Static persona may be imported explicitly into local-only instance; learned overlay remains appropriately scoped.
3. Persona age set via date or age anchor; date-before/on/after birthday, year boundary, Feb29, timezone, clock rollback and restart checked with fake clock. Age updates in effective snapshot with no model call/recompile. Actual instance creation and user age never conflated. No mandatory birthday, no event when opted out; one optional event even after reconnect and multi-device.
4. Explicit owner correction/patch validated and versioned, concurrent edit CAS conflict, locked field and stale evidence rejected, rollback preserves newer grants. Allowed low-risk automatic update works only with scoped policy; Dream/worker/injected tool cannot change core identity, role, permissions, model or contact policy.
5. Current approved persona used for ordinary chat, research reports, setup and proactive conversation; no stale copied system.md text. User can converse without work agenda. Learning candidate references valid authorized evidence, forget stops re-promotion and removes invalid derived state. No private local facts appear in hosted persona/profile/telemetry unless explicitly permitted.
6. Existing compiler, runtime, privacy and approval regression gates on exact integrated tree; test native artifact compatibility, all clients and physical Android/real authenticated transport. No implementation/green test claim from plan alone.

Open decisions: exact schema/table naming and backward-compatible IR/hash version, whether mutable source export is opt-in separate from effective overlay, encrypted per-instance revision storage and rollback retention, locale-specific grammar representation, calendar anchor UX and default leap policy, per-field automatic learning defaults. The proposed conservative core review and automatic calendar projection are design choices, not activated settings.

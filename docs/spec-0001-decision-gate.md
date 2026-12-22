# SPEC-0001: Decision Gate (`dgate`) Technical Specification

| Status | Author | Companion RFC | Date | Stack |
| :--- | :--- | :--- | :--- | :--- |
| Draft (Build-Ready) | Polina B. | [RFC 0001](rfc-0001-autonomy-decision-layer.html) | 2026-12-22 | Rust (`dgate`) + SQLite WAL + TypeScript PWA (`ui/`) |

---

## 1. Overview & Repository Layout

`decision-gate` (`dgate`) is a standalone Rust service and CLI that sits beside `bloom`, `apo` (Agent Post Office), and `second-brain`. It reduces agent interruptions by resolving routine decisions from settled knowledge and quote-grounded operator preferences, routing only unresolved high-risk choices to a unified inbox, and compiling operator answers into gated rules and skill updates.

### Strict Ownership Boundaries

| System | Owns | Does NOT own |
| :--- | :--- | :--- |
| `bloom` | Projects, issues, claims (`claimed_by`), blockers, PRs, settled decisions, human coordination tags (`@person --role decision\|review\|waiting`) | Live agent messaging, preference decay, mobile UI |
| `apo` | Multi-machine agent presence (`ControlPeerInfo`), threaded agent-to-agent messages, untrusted framing, sticky taint, outbound approvals, `halt`/`resume` kill switches | Issue lifecycles, preference ontology, decision triage |
| `second-brain` | Curated long-term notes, research, product thinking (`/search`, `/chunks/{id}`, explicit `/capture` drafts) | Ephemeral session preferences, live agent state |
| `dgate` (this repo) | Escalation gate, `ask_decision` MCP interface, quote-grounded Taste & Rule Store, Ghost Proposal queue, unified REST/SSE API, mobile-first Inbox + Fleet Radar UI | Replacing `bloom` tickets or `apo` transport |

### Repository Layout

```text
~/Projects/ideas/decision-gate/
├── Cargo.toml
├── docs/
│   ├── rfc-0001-autonomy-decision-layer.html
│   └── spec-0001-decision-gate.md
├── conformance/
│   └── liquid_core_fixtures.json     # Shared grounding + ontology test vectors with ~/ideas/liquid-core
├── src/
│   ├── main.rs                       # CLI entry: serve, mcp, inbox, approve, taste, doctor
│   ├── lib.rs
│   ├── config.rs                     # ~/.dgate/config.toml parsing & secret file loading
│   ├── db/
│   │   ├── mod.rs                    # Single-writer SQLite WAL thread + post-commit SSE broadcast
│   │   ├── migrations.rs             # Embedded schema migrations
│   │   └── models.rs                 # Strongly typed rows, CAS states, errors
│   ├── gate/
│   │   ├── mod.rs                    # Two-stage escalation gate orchestration
│   │   ├── risk.rs                   # Deterministic Tier 0 / 1 / 2 classifier & taint rules
│   │   └── lookup.rs                 # Parallel bloom + Taste Store + second-brain lookup
│   ├── taste/
│   │   ├── mod.rs                    # Rust port of liquid-core ontology (scopes, decay, superseding)
│   │   ├── grounding.rs              # normalize_dimension_key, verify_quote, quote_contains_number
│   │   └── promoter.rs               # Candidate extraction + Ghost Proposal promotion targets
│   ├── llm/
│   │   ├── mod.rs                    # Pluggable LlmProvider trait (matcher + extractor prompts)
│   │   ├── openai_compat.rs          # OpenRouter / Ollama / OpenAI-compatible HTTP client
│   │   └── anthropic.rs              # Anthropic Messages API client
│   ├── clients/
│   │   ├── apo.rs                    # APO Control Plane (SSE, peers, approvals, halt) + Host delivery
│   │   ├── bloom.rs                  # bloom Streamable HTTP /mcp client
│   │   └── second_brain.rs           # second-brain HTTP client (/search, /chunks, /capture)
│   ├── mcp/
│   │   ├── mod.rs                    # Stateless stdio JSON-RPC proxy (`dgate mcp`)
│   │   └── handler.rs                # Hub-side POST /mcp tool router
│   ├── outbox.rs                     # Background retry worker for bloom/apo/second-brain side effects
│   └── server/
│       ├── mod.rs                    # Axum HTTP + SSE server, Tailscale / Bearer auth
│       ├── routes.rs                 # /v1/* REST & SSE endpoints
│       └── push.rs                   # Phase 2 Web Push (VAPID) notifier
├── tests/
│   ├── conformance.rs                # Runs conformance/liquid_core_fixtures.json
│   ├── gate_flow.rs                  # End-to-end mocked bloom + apo + second-brain tests
│   └── outbox_recovery.rs            # Crash and external-outage resilience tests
└── ui/                               # Phase 2: TypeScript + React + liquid-core mobile-first PWA
    ├── package.json
    └── src/
```

---

## 2. Domain Model & Risk Tiering

Every agent question or checkpoint entering `dgate` is classified into one of three risk tiers using deterministic rules before any LLM call runs.

### Risk Tiers

| Tier | Criteria | Gate Action | Human Interruption |
| :--- | :--- | :--- | :--- |
| **Tier 0 (Auto-Proceed)** | Reversible, local to repo/branch, no external side effects, verifiable by deterministic sensors (tests, typecheck, linter). | Return `proceed` immediately. Agent acts and logs locally. | Never |
| **Tier 1 (Act + Revertible Checkpoint)** | Reversible on a feature branch or draft PR, no external/customer visibility, but touches product behavior, UX, or architecture where taste matters. | Run Pre-Escalation Lookup. If grounded match exists, return cited answer. Otherwise return `proceed_with_checkpoint` using the agent's recommended option and create a low-priority `checkpoint_open` card with a 1-tap **Override / Revert** action. | Async / optional (never blocks agent) |
| **Tier 2 (Hard Block)** | Irreversible action, external/customer-facing effect, production/credential mutation, spend above threshold, or genuine product ambiguity where wrong work is expensive to throw away. | Run Pre-Escalation Lookup. If a `must`-strength live rule or settled `bloom` decision answers it unambiguously, return cited answer. Otherwise transition to `pending_human`, tag `bloom` issue, and surface in Decision Inbox. | Synchronous block until resolved or timed out |

### Deterministic Classifier Rules (`src/gate/risk.rs`)

The agent supplies structured attributes (`reversible`, `blast_radius`, `external_visibility`, `requested_tier`), and `dgate` computes the effective tier deterministically by taking the **strictest** result (following `Autonomy Budget` risk-tiering):

1. If `reversible == false` OR `external_visibility == true` OR `blast_radius == "production"`: force **Tier 2** regardless of `requested_tier`.
2. If the requesting `apo` session is marked `tainted == true` AND the action requests external send, credential use, or skill modification: force **Tier 2** and stamp `tainted = 1` on the decision card.
3. If `bloom_issue_key` belongs to a project configured with strict override (for example, a production ops project): floor at `project.min_tier`.
4. If the agent reports a stuck sensor (`consecutive_failures >= max_stuck_retries`, default `3`): promote **Tier 0/1** to **Tier 2** with `escalation_reason = "stuck_loop"`.
5. Otherwise honor `max(computed_tier, requested_tier)`.

---

## 3. SQLite WAL Storage Schema

`dgate` uses a single local SQLite database (`~/.dgate/dgate.db`) in `WAL` mode with `foreign_keys = ON`, `busy_timeout = 5000`, and a serialized `BEGIN IMMEDIATE` writer thread (mirroring `apo`'s `Database` design) that emits post-commit SSE events only after `COMMIT` succeeds.

```sql
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

-- 1. Decision cards (Tier 1 checkpoints + Tier 2 escalations + auto-resolved audit trail)
CREATE TABLE decisions (
    id                  TEXT PRIMARY KEY,              -- dec_<ulid>
    client_req_id       TEXT UNIQUE,                   -- Agent idempotency key
    project_key         TEXT,                          -- bloom project key (e.g. "ABR"), nullable
    bloom_issue_key     TEXT,                          -- e.g. "ABR-14", nullable
    bloom_tag_id        TEXT,                          -- bloom person_tag id for automatic untag
    apo_agent_id        TEXT,                          -- Requesting agent on apo (for async wakeup)
    apo_thread_id       TEXT,                          -- Optional apo thread correlation
    session_id          TEXT,                          -- Agent session id for session-scoped taste
    tainted             INTEGER NOT NULL DEFAULT 0,    -- 1 if requesting session/thread is tainted
    risk_tier           INTEGER NOT NULL CHECK (risk_tier IN (0, 1, 2)),
    escalation_reason   TEXT NOT NULL,                 -- 'ambiguity' | 'irreversible' | 'external' | 'stuck_loop' | 'checkpoint'
    state               TEXT NOT NULL CHECK (state IN (
                            'evaluating', 'auto_resolved', 'checkpoint_open',
                            'pending_human', 'resolved', 'overridden', 'timed_out', 'canceled'
                        )),
    version             INTEGER NOT NULL DEFAULT 1,    -- CAS optimistic concurrency version
    question            TEXT NOT NULL,                 -- 1-sentence question or checkpoint summary
    context_summary     TEXT,                          -- Concise context supplied by agent (<= 1000 chars)
    options_json        TEXT NOT NULL DEFAULT '[]',    -- JSON array of {id, label, description}
    recommended_option  TEXT,                          -- Option id or short default recommendation
    lookup_meta_json    TEXT NOT NULL DEFAULT '{}',    -- Which sources ran, degraded badges (e.g. sb_unavailable)
    resolution_source   TEXT,                          -- 'bloom_decision' | 'taste_rule' | 'second_brain' | 'human' | 'timeout'
    resolution_choice   TEXT,                          -- Selected option id or 'custom'
    resolution_text     TEXT,                          -- Authenticated human reply or cited rule text
    resolution_refs_json TEXT NOT NULL DEFAULT '[]',   -- Citations: rule IDs, bloom keys, SB chunk IDs
    timeout_at          TEXT,                          -- RFC 3339 UTC timestamp, nullable
    timeout_action      TEXT NOT NULL DEFAULT 'hold' CHECK (timeout_action IN ('hold', 'use_recommended', 'halt_agent')),
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    resolved_at         TEXT
);

CREATE INDEX idx_decisions_state_tier ON decisions(state, risk_tier, created_at DESC);
CREATE INDEX idx_decisions_project ON decisions(project_key, state);
CREATE INDEX idx_decisions_issue ON decisions(bloom_issue_key);

-- 2. Append-only event stream (audit trail + SSE Last-Event-ID cursor)
CREATE TABLE decision_events (
    seq                 INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type          TEXT NOT NULL,                 -- 'decision_created' | 'decision_resolved' | 'proposal_created' | 'taste_updated' | 'radar_changed'
    entity_id           TEXT NOT NULL,
    actor               TEXT NOT NULL,                 -- 'agent:<id>' | 'gate' | 'human' | 'outbox'
    payload_json        TEXT NOT NULL,
    created_at          TEXT NOT NULL
);

-- 3. Quote-grounded Taste & Rule Store (Rust port of liquid-core OntologyDimension)
CREATE TABLE taste_rules (
    id                  TEXT PRIMARY KEY,              -- rule_<ulid>
    dim_key             TEXT NOT NULL,                 -- Normalized canonical key (<= 36 chars, [a-z0-9_])
    label               TEXT NOT NULL,                 -- Display label (<= 42 chars)
    kind                TEXT NOT NULL CHECK (kind IN ('bool', 'number', 'enum')),
    origin              TEXT NOT NULL CHECK (origin IN ('seed', 'discovered')),
    status              TEXT NOT NULL CHECK (status IN ('candidate', 'live', 'superseded', 'retired')),
    scope               TEXT NOT NULL CHECK (scope IN ('user', 'context', 'session')),
    context_id          TEXT,                          -- Project key when scope='context'; session_id when scope='session'
    polarity            TEXT NOT NULL CHECK (polarity IN ('want', 'avoid', 'indifferent')),
    strength            TEXT NOT NULL CHECK (strength IN ('must', 'nice')),
    rule_summary        TEXT NOT NULL,                 -- Concise operational rule shown to agents
    weight              REAL NOT NULL DEFAULT 0.65,
    evidence_count      INTEGER NOT NULL DEFAULT 1,
    revision            INTEGER NOT NULL DEFAULT 1,
    last_action_seq     INTEGER NOT NULL DEFAULT 0,
    quotes_json         TEXT NOT NULL,                 -- JSON array of verbatim operator quotes (each verified via verify_quote)
    superseded_history_json TEXT NOT NULL DEFAULT '[]',-- Lossless revision snapshots (max 3, matching liquid-core)
    source_decision_id  TEXT REFERENCES decisions(id),
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE(dim_key, scope, context_id)
);

CREATE INDEX idx_taste_active ON taste_rules(status, scope, context_id);

-- Global monotonic action sequence counter for liquid-core recency decay
CREATE TABLE meta_state (
    key                 TEXT PRIMARY KEY,
    value               TEXT NOT NULL
);

-- 4. Ghost Proposal queue (human-gated promotion to taste, bloom, second-brain, or skills)
CREATE TABLE rule_proposals (
    id                  TEXT PRIMARY KEY,              -- prop_<ulid>
    source_decision_id  TEXT NOT NULL REFERENCES decisions(id),
    target_kind         TEXT NOT NULL CHECK (target_kind IN (
                            'taste_rule', 'bloom_decision', 'second_brain_capture', 'skill_patch'
                        )),
    scope               TEXT NOT NULL CHECK (scope IN ('user', 'context', 'session')),
    context_id          TEXT,                          -- Project key or session id
    dim_key             TEXT NOT NULL,
    label               TEXT NOT NULL,
    proposed_rule       TEXT NOT NULL,                 -- Operational statement or unified diff summary
    target_path         TEXT,                          -- Skill path or bloom roadmap/project ref when applicable
    source_quote        TEXT NOT NULL,                 -- Verbatim substring verified against human reply
    payload_json        TEXT NOT NULL,                 -- Structured upsert or target patch payload
    status              TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'dismissed', 'failed')),
    applied_ref         TEXT,                          -- Created rule_id, bloom note id, SB capture id, or git branch
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX idx_proposals_status ON rule_proposals(status, created_at DESC);

-- 5. Store-and-forward outbox for resilient external side effects
CREATE TABLE sync_outbox (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key           TEXT UNIQUE NOT NULL,
    target_system       TEXT NOT NULL CHECK (target_system IN ('apo', 'bloom', 'second_brain', 'web_push')),
    action              TEXT NOT NULL,                 -- 'deliver_resolution' | 'tag_issue' | 'untag_issue' | 'add_note' | 'capture' | 'push'
    payload_json        TEXT NOT NULL,
    state               TEXT NOT NULL CHECK (state IN ('pending', 'in_flight', 'done', 'dead_letter')),
    attempts            INTEGER NOT NULL DEFAULT 0,
    next_attempt_at     TEXT NOT NULL,
    last_error          TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX idx_outbox_due ON sync_outbox(state, next_attempt_at);
```

---

## 4. Core State Machines

### Decision Card State Machine

```text
                       ┌──(Tier 0 or Grounded Match)──► auto_resolved (terminal)
                       │
ask_decision ──► evaluating ──(Tier 1, no match)──► checkpoint_open ──(human override)──► overridden (terminal)
                       │                                     │
                       │                                     └──(branch merged / ack)──► resolved (terminal)
                       │
                       └──(Tier 2, no match)──► pending_human ──(human replies)──► resolved (terminal)
                                                     │
                                                     ├──(timeout_at reached)──► timed_out (terminal)
                                                     └──(agent cancels)──────► canceled (terminal)
```

Invariants:
- Every transition requires a CAS check (`WHERE id = ? AND version = ? AND state = ?`) and increments `version`. Duplicate taps from mobile or concurrent CLI calls return `409 Conflict` with the current state rather than double-dispatching `apo` replies or duplicate proposals.
- Re-sending `ask_decision` with an existing `client_req_id` returns the existing decision record idempotently.

### Rule Promotion & Undo Lifecycle

```text
Operator reply / Tier-1 override
        │
        ▼ (LlmProvider extractor + deterministic verify_quote)
  [ungrounded?] ──yes──► dropped (logged in audit, never stored)
        │ no
        ▼
  rule_proposals (status='pending')  [Ghost Proposal in UI / CLI]
        │
        ├── Approve ──► target_kind == 'taste_rule' ──► upsert taste_rules (status='live')
        │                                                 (same-scope contradiction pushes prior snapshot
        │                                                  into superseded_history_json and increments revision)
        ├── Approve ──► target_kind == 'bloom_decision' ──► enqueue sync_outbox -> bloom note / settled decision
        ├── Approve ──► target_kind == 'second_brain_capture' ──► enqueue sync_outbox -> POST /capture
        ├── Approve ──► target_kind == 'skill_patch' ──► create isolated git branch + patch diff (never direct overwrite)
        └── Dismiss ──► status='dismissed' (recorded to prevent re-proposing identical dim_key in same context)
```

LIFO Undo:
- Calling `POST /v1/taste/{id}/restore` (or `dgate taste undo`) pops the newest snapshot from `superseded_history_json` and restores the previous polarity, strength, weight, and quotes (or removes a history-free mute to re-expose broader scopes, matching `liquid-core`'s `restoreSupersededDimension`).

---

## 5. Pre-Escalation Gate & Lookup Pipeline ("Try Before You Knock")

When an agent calls `ask_decision`, `dgate` executes this exact pipeline before deciding whether to page the human:

1. **Idempotency & Policy Check (< 5 ms):**
   - Check `client_req_id`. If found, return existing decision.
   - Fetch agent presence/taint from cached `apo` peer state (updated via SSE).
   - Compute deterministic `risk_tier` via `src/gate/risk.rs`.
   - If `risk_tier == 0`, persist `state = 'auto_resolved'`, return `action: "proceed"` immediately.

2. **Parallel Grounded Retrieval (hard deadline: 2,500 ms total):**
   - **Local Taste & Rule Store (in-process SQLite, < 2 ms):** Resolve effective live rules for `(session_id, project_key, user)` using `session > context > user` precedence, filtering out expired session rules (`recency_factor <= 0.05`) and muted rules (`polarity == 'indifferent'`).
   - **`bloom` Settled Decisions (timeout: 1,500 ms):** If `bloom_issue_key` is provided, call `bloom_get_issue(issue_key, brief_only=true)` to pull scoped settled decisions and open checklist context.
   - **`second-brain` Retrieval (timeout: 2,000 ms):** Call `POST /search` with `{query: question, limit: 5}`. For top hits above relevance cutoff, fetch exact passages via `GET /chunks/{chunk_id}`.
   - If `second-brain` or `bloom` times out or returns 5xx, do **not** fail `ask_decision`: record `{"sb_unavailable": true}` or `{"bloom_unavailable": true}` in `lookup_meta_json` and continue with the remaining sources.

3. **Citation-Gated Match Evaluation:**
   - If zero candidate rules, settled decisions, or chunks were retrieved, skip the LLM call completely (zero tokens spent) and proceed directly to Step 4.
   - Otherwise call `LlmProvider::match_decision` with the question, options, and retrieved evidence items (each labeled with a stable ID: `rule:<id>`, `bloom:<key>`, or `sb:<chunk_id>`).
   - **Strict deterministic validation:** `dgate` accepts an `auto_resolved` match **only if**:
     - The matcher returns `matched = true` with a non-empty `citation_ids` array where every ID exists in the retrieved evidence set;
     - The matcher supplies a `verbatim_excerpt` that passes `verify_quote(cited_source_text, verbatim_excerpt)`;
     - For **Tier 2** questions, the citing source is either a `bloom` settled decision or a `live` Taste Rule with `strength == 'must'` (a soft `nice` preference or general `second-brain` note can auto-resolve **Tier 1**, never **Tier 2**).
   - If validation passes: commit `state = 'auto_resolved'`, return the selected choice, rationale, and citations to the agent. Operator is never interrupted.

4. **Escalation or Checkpoint Creation:**
   - **Tier 1 miss:** Commit `state = 'checkpoint_open'` with `recommended_option`, broadcast SSE event, return `action: "proceed_with_checkpoint"` immediately so the agent continues on its branch/draft PR without blocking.
   - **Tier 2 miss:** Commit `state = 'pending_human'`, compute `timeout_at` (if configured), enqueue two `sync_outbox` items:
     - `bloom` `tag_issue` (`@<operator> --role decision --note "<question>"`) if `bloom_issue_key` is present, so `bloom ready` hides the blocked ticket immediately.
     - `web_push` notification (Phase 2) if subscribed.
     Return `action: "wait"` with `decision_id` to the agent.

---

## 6. Rust Port of `liquid-core` Grounding & Ontology

To avoid running a Node sidecar on `hl-mini`, `src/taste/grounding.rs` and `src/taste/mod.rs` implement the pure deterministic subset of `~/ideas/liquid-core` in Rust.

### Exact Parity Requirements

1. **`normalize_dimension_key(raw: &str) -> String`** (mirrors `liquid-core/src/grounding.ts:20-31`):
   - Trim, replace `ß` and `ẞ` with `ss`, apply Unicode `NFKD` (`unicode-normalization` crate), strip combining marks (`\p{Mn}`), lowercase, replace non-`[a-z0-9]+` spans with `_`, trim leading/trailing `_`, truncate to 36 ASCII bytes.
2. **`verify_quote(source: &str, quote: &str) -> bool`** (mirrors `grounding.ts:51-62`):
   - Collapse whitespace to single spaces, lowercase, normalize both strings to `NFC`.
   - Reject if normalized `quote` has fewer than 2 chars or `source` is empty.
   - Check verbatim substring match with Unicode letter/number (`char::is_alphanumeric()`) boundary checks at whichever edges of `quote` begin or end with an alphanumeric character, so `"no"` cannot match inside `"nook"` while accented words match reliably.
   - Model-reported confidence scores are ignored.
3. **`quote_contains_number(quote: &str, expected: f64) -> bool`** (mirrors `grounding.ts:109-125`):
   - Parse US (`$2,800`), European (`1.450`, `42,5`), and `k`-shorthand (`3.5k`) numeric tokens and verify numeric match within tolerance (`1e-6`, or `1e-3` for `k`).
4. **Scoped Resolution & Decay (`resolve_effective_rules`):**
   - Precedence: `user (1) < context (2) < session (3)`. Narrower scopes override broader scopes for the same `dim_key` without deleting them.
   - Recency factor: `max(floor, min(1.0, 0.5^(age_actions / half_life_actions) * 0.5^(age_ms / half_life_ms)))`.
   - Configurable half-lives in `~/.dgate/config.toml` (defaults: `session` = 6 actions / 15 min, floor `0.0`, expires `<= 0.05`; `context` = 30 actions / 14 days, floor `0.25`; `user` = 120 actions / 90 days, floor `0.50` so promoted product taste does not evaporate overnight).
   - Contradictions in the same `(dim_key, scope, context_id)` replace polarity/strength/weight cleanly, increment `revision`, and push the prior snapshot onto `superseded_history_json` (retaining up to 3 snapshots for LIFO restore).
5. **Cross-Language Conformance Suite (`conformance/liquid_core_fixtures.json`):**
   - A shared JSON fixture file covering diacritics, word-boundary traps, US/EU numbers, scope overrides, session mutes, contradiction superseding, and LIFO restore. Both `cargo test` in `decision-gate` and `vitest` in `~/ideas/liquid-core` validate against the same fixtures.

---

## 7. External Integrations & Security Boundaries

### 7.1 Agent MCP Interface (`dgate mcp` → `POST /mcp`)

Matches `apo mcp`'s stateless stdio JSON-RPC 2.0 proxy pattern (`protocolVersion` `2024-11-05` / `2025-03-26`). Agents configure `dgate mcp` in Claude Code / Antigravity alongside `apo mcp` and `bloom`.

| MCP Tool | Required Inputs | Optional Inputs | Returns |
| :--- | :--- | :--- | :--- |
| `ask_decision` | `question`, `reversible`, `blast_radius`, `external_visibility` | `project_key`, `bloom_issue_key`, `apo_agent_id`, `session_id`, `requested_tier`, `options[]`, `recommended_option`, `context_summary`, `consecutive_failures`, `client_req_id`, `timeout_action` | `{ decision_id, risk_tier, action: "proceed" \| "proceed_with_checkpoint" \| "wait", resolution?: { choice, text, source, refs[] }, degraded_sources[] }` |
| `get_decision` | `decision_id` | none | Current decision state and resolution (used if agent reconnects after restart) |
| `report_checkpoint` | `question`, `chosen_action`, `reversible` | `project_key`, `bloom_issue_key`, `apo_agent_id`, `pr_url`, `branch`, `client_req_id` | `{ decision_id, state: "checkpoint_open" }` (explicit Tier-1 log shortcut) |
| `query_taste` | none | `project_key`, `session_id`, `query` | Effective live rules resolved in `session > context > user` order |

### 7.2 `apo` Integration (Respecting `apo`'s Tier ACL & Taint Model)

Reading `post-office/src/policy/mod.rs` reveals two hard invariants `dgate` must respect:
- `untrusted_dev` sessions **cannot** initiate `apo` messages to `privileged_ops` peers (`tier_acl_denied`).
- Control Plane endpoints (`/v1/control/*`) require the human Control Plane bearer token and reject host tokens with `403`.

Therefore, `dgate` connects to `apo` over two strictly separated channels:
1. **Control Plane Client (`apo_control_token`, read + human-action plane):**
   - Maintains a persistent SSE connection to `GET /v1/control/events` with `Last-Event-ID` cursor persistence and automatic resync on `resync_required`.
   - Polls/refreshes `GET /v1/control/peers` (feeds Fleet Radar and supplies `tainted` status to `src/gate/risk.rs`) and `GET /v1/control/approvals?status=pending` (merged into the unified Decision Inbox).
   - Proxies operator actions: `POST /v1/control/approvals/{id}/approve|reject` and `POST /v1/control/halt|resume`.
2. **Enrolled `privileged_ops` Host Identity (`dgate@<owner>`, `apo_host_token`):**
   - Because `privileged_ops` CAN initiate messages to `untrusted_dev` peers on `apo`, `dgate` sends `send_message(to=apo_agent_id, kind="decision_resolution", structured_json=...)` whenever the operator resolves or overrides a decision.
   - `apo watch` on the agent's machine receives the SSE event and nudges/wakes the waiting agent via its existing `Stop` hook or headless worker scheduler, requiring **zero protocol changes** to `apo`.

**Prompt-Injection / Taint Invariant:**
`taste::promoter` extracts candidate rules **strictly from authenticated human operator input** (`resolution_text` submitted over the authenticated Human Control Plane). Untrusted agent `question`, `context_summary`, and `apo` peer bodies are **never** passed as quote-extraction source text.

### 7.3 `bloom` Integration

- Calls `bloom`'s Streamable HTTP MCP endpoint (`https://bloom.tailnet.ts.net:8443/mcp`) with bearer token from `~/.config/bloom/config.json` (or `BLOOM_TOKEN`).
- Read calls (during Pre-Escalation & Radar): `bloom_get_issue(brief_only=true)` and `bloom_list_issues(status="in_progress"|"in_review"|"todo")`.
- Write calls (always routed through `sync_outbox` for crash-safe retries):
  - On Tier-2 escalation: `bloom_tag_person(issue_key, person=operator_handle, role="decision", note=question)`.
  - On resolution: `bloom_issue_items(action="person_resolve", id=bloom_tag_id)` + `bloom_add_note(issue_key, body=formatted_decision)`.
  - On approved `bloom_decision` proposal: `bloom_add_note` (or roadmap settled-decision update).

### 7.4 `second-brain` & Skill Patch Promotion

- **Reads:** `POST $SECOND_BRAIN_URL/search` and `GET $SECOND_BRAIN_URL/chunks/{id}` using `SECOND_BRAIN_READER_TOKEN`.
- **Captures:** `POST $SECOND_BRAIN_URL/capture` using `SECOND_BRAIN_CAPTURER_TOKEN`, invoked **only** when the operator explicitly clicks **Approve** on a `second_brain_capture` Ghost Proposal.
- **Skill Patches:** When the operator approves a `skill_patch` Ghost Proposal, `dgate` creates a timestamped git branch (`dgate/skill-<slug>-<id>`) inside the configured skills repo (for example, `~/Projects/personal/claude-skills`), writes the atomic diff, runs optional validation checks, and records the branch/diff ref in `rule_proposals.applied_ref` for review. It never mutates `main` silently.

---

## 8. Human Control Plane REST & SSE API (`dgate serve`)

Served over loopback (`127.0.0.1:8787`) and exposed privately to your devices via `tailscale serve`. Protected by a dedicated human bearer token (`~/.dgate/control.token`, `0600` permissions) plus optional Tailscale user header verification (`Tailscale-User-Login`).

| Method & Path | Purpose |
| :--- | :--- |
| `GET /v1/status` | Service health, dependency connectivity (`apo`, `bloom`, `second_brain`), outbox queue depth, current event `seq`. |
| `GET /v1/events` | Server-Sent Events stream (`Last-Event-ID` replay) pushing decision, proposal, and radar updates. |
| `GET /v1/inbox` | Unified triage feed combining `dgate` `pending_human` + `checkpoint_open` cards, `apo` pending approvals, and open `bloom` `@operator --role decision\|review` tags. |
| `POST /v1/decisions/{id}/resolve` | Resolve a `pending_human` card (`{ version, choice, reply_text, remember_scope? }`). Atomically updates state, enqueues `apo` wakeup + `bloom` untag, and runs background rule extraction. |
| `POST /v1/decisions/{id}/override` | Override a Tier-1 `checkpoint_open` card (`{ version, instruction, halt_agent? }`). Sends `apo` override message (and optional `apo halt`) and triggers rule extraction. |
| `POST /v1/apo/approvals/{id}/decide` | Proxy approve/reject for native `apo` outbound approvals directly from the unified inbox. |
| `GET /v1/radar` | Live fleet view: `apo` `ControlPeerInfo` joined by agent/branch with `bloom` claimed issues, active decision state (`running`, `needs_you`, `checkpoint`, `idle`, `tainted`, `halted`), and last-seen age. |
| `POST /v1/radar/halt` / `resume` | Proxy scoped `apo` halt (`global` or `agent:<id>`) from one tap on mobile. |
| `GET /v1/proposals` | List pending Ghost Proposals (`rule_proposals` with verbatim `source_quote` and target). |
| `POST /v1/proposals/{id}/approve` | Promote a Ghost Proposal (supports overriding `scope` or `target_kind` before applying). |
| `POST /v1/proposals/{id}/dismiss` | Dismiss a Ghost Proposal. |
| `GET /v1/taste` | List resolved effective rules by `project_key` and `scope`, including superseded history. |
| `POST /v1/taste/{id}/supersede` | Explicitly replace or mute (`indifferent`) an active rule. |
| `POST /v1/taste/{id}/restore` | LIFO undo: restore prior snapshot from `superseded_history_json`. |

---

## 9. Phase 2: Mobile-First Web UI (`ui/`, TypeScript + `liquid-core`)

Built as a thin Vite + React + TypeScript PWA served statically by `dgate serve` (same binary deployment, zero extra server) over Tailscale HTTPS.

### Three Fixed Views (Spatial Stability First)

1. **Decisions (default home):** Card stack ordered by urgency (`pending_human` Tier 2 → `apo` approvals → `bloom` `decision|review` tags → collapsible Tier-1 `checkpoint_open` strip). Each card shows: project/issue badge, 1-sentence question, taint/degraded warnings if any, 2–3 one-tap option buttons (recommended option highlighted), and a compact text/voice reply bar.
2. **Fleet Radar:** Compact list of active agents joined with `bloom` issues. Shows status pill (`running`, `needs you`, `tainted`, `halted`), branch, last activity, and a two-step Halt switch (hidden behind confirmation to prevent pocket taps). Raw `apo` threads stay one tap deeper.
3. **Proposed Rules (Ghost Queue):** Pending `rule_proposals` showing the verbatim operator quote, proposed operational rule, scope pill (`session` / `project` / `user`), target (`Taste`, `bloom`, `second-brain`, or `Skill PR`), and one-tap **Promote / Dismiss** controls.

### Strictly Scoped `liquid-core` UI Physics

The UI mounts `useLiquidEngine` from `liquid-core/react` with a narrow `SurfaceAdapter` that governs **attention ordering only**:
- Allowed atomic ops: `collapse_quiet_project`, `expand_project`, `promote_project_lane`, `fold_tier1_strip`, `propose_mute_category`.
- Explicitly forbidden: moving primary action buttons, reordering option buttons inside an open card, or mutating layout while `inputLocked == true` (locked whenever a reply box is focused or a card is actively expanded).
- Operator pins (`togglePin`) freeze hot projects at the top; LIFO `undo()` reverts any automatic fold/collapse in one tap.

### Mobile Notifications

- PWA Service Worker + Web Push (VAPID keys stored in `~/.dgate/vapid.key`, `0600`) fires push notifications **only** on Tier-2 `pending_human` cards and `apo` pending approvals, never on Tier-0 or Tier-1 events.

---

## 10. Configuration, Deployment & Phased Build Plan

### Configuration (`~/.dgate/config.toml`)

```toml
[server]
bind = "127.0.0.1:8787"
db_path = "~/.dgate/dgate.db"
operator_handle = "@polina"
tailscale_user = "ppozh@proton.me" # optional extra auth check

[apo]
hub_url = "https://post.hl-mini.ts.net"
control_token_file = "~/.dgate/apo-control.token"
host_token_file = "~/.dgate/apo-host.token"
agent_id = "dgate"

[bloom]
mcp_url = "https://bloom.tailnet.ts.net:8443/mcp"
token_file = "~/.dgate/bloom.token"

[second_brain]
url = "https://second-brain.tailnet.ts.net"
reader_token_file = "~/.dgate/sb-reader.token"
capturer_token_file = "~/.dgate/sb-capturer.token" # optional; enables capture promotion

[llm]
provider = "openai_compat"          # "openai_compat" | "anthropic"
base_url = "https://openrouter.ai/api/v1"
model = "anthropic/claude-haiku-4.5"
api_key_file = "~/.dgate/llm.token"
timeout_ms = 2500

[policy]
max_stuck_retries = 3
lookup_deadline_ms = 2500
tier2_default_timeout_action = "hold"

[taste.decay]
session_half_life_actions = 6
session_half_life_minutes = 15
context_half_life_actions = 30
context_half_life_hours = 336       # 14 days
user_half_life_actions = 120
user_half_life_hours = 2160         # 90 days

[skills]
repo_path = "~/Projects/personal/claude-skills"
```

### Deployment on `hl-mini`

- Single Rust binary `dgate serve` managed by `systemd --user` (or `launchd`), listening on `127.0.0.1:8787`, exposed privately via `tailscale serve --bg 8787`.
- On laptops and remote dev boxes: install `dgate` binary and register `dgate mcp` in Claude Code (`~/.claude/settings.json`) and Antigravity (`~/.gemini/config/mcp_config.json`) pointing at `https://dgate.hl-mini.ts.net`.

### Phased Build & Verification Plan

| Phase | Deliverables | Verifiable Done Criteria |
| :--- | :--- | :--- |
| **Phase 1A: Core Taste & Storage** | Cargo workspace, SQLite WAL migrations, serialized writer + SSE channel, Rust `liquid-core` grounding & ontology port (`src/taste/`), shared conformance fixtures. | `cargo test` passes 100% of `conformance/liquid_core_fixtures.json`, and `~/ideas/liquid-core` `pnpm test` passes the exact same fixture file. |
| **Phase 1B: Escalation Gate & MCP** | Deterministic risk tiering (`src/gate/risk.rs`), parallel lookup (`bloom` + Taste + `second-brain`), pluggable `LlmProvider` with strict citation + `verify_quote` guard, `dgate mcp` stdio proxy + `POST /mcp`, CLI (`dgate inbox`, `dgate reply`, `dgate taste`). | Integration tests prove: Tier 0 never blocks; grounded Tier 1/2 returns cited answer with 0 escalations; `second-brain` timeout degrades cleanly with badge; hallucinated quotes are rejected; CAS rejects duplicate resolutions (`409`). |
| **Phase 1C: Live Wiring (`apo`, `bloom`, Outbox, Promoter)** | `apo` Control Plane SSE + `privileged_ops` delivery wakeup, `bloom` tag/untag via `sync_outbox`, quote-grounded rule extractor + Ghost Proposal approval (Taste, `bloom`, `second-brain`, git-branch Skill PR). | End-to-end smoke test with local `apo` + mocked `bloom`/`second-brain`: Tier-2 card tags issue → human replies via CLI → `apo` wakes agent + untags `bloom` → Ghost Proposal appears → approval promotes rule and resolves next identical question automatically. |
| **Phase 2: Mobile-First PWA (`ui/`)** | React + TypeScript PWA embedded in `dgate serve`, three fixed views (Decisions, Fleet Radar, Proposed Rules), `liquid-core` guarded attention physics, Web Push over Tailscale. | Works end-to-end on iOS/Android over Tailscale; `liquid-core` never mutates layout while input is locked; Web Push fires only on Tier-2 / `apo` approvals; offline/SSE reconnect resyncs cleanly via `Last-Event-ID`. |

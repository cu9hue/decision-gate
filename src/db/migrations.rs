use rusqlite::Connection;

const SCHEMA_V1: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS decisions (
    id                  TEXT PRIMARY KEY,
    client_req_scope    TEXT,
    client_req_id       TEXT,
    client_req_hash     TEXT,
    project_key         TEXT,
    bloom_issue_key     TEXT,
    bloom_tag_id        TEXT,
    apo_agent_id        TEXT,
    apo_thread_id       TEXT,
    session_id          TEXT,
    tainted             INTEGER NOT NULL DEFAULT 0,
    risk_tier           INTEGER NOT NULL CHECK (risk_tier IN (0, 1, 2)),
    escalation_reason   TEXT NOT NULL,
    state               TEXT NOT NULL CHECK (state IN (
                            'evaluating', 'auto_resolved', 'checkpoint_open',
                            'pending_human', 'resolved', 'overridden', 'canceled'
                        )),
    version             INTEGER NOT NULL DEFAULT 1,
    question            TEXT NOT NULL,
    context_summary     TEXT,
    options_json        TEXT NOT NULL DEFAULT '[]',
    recommended_option  TEXT,
    lookup_meta_json    TEXT NOT NULL DEFAULT '{}',
    resolution_source   TEXT,
    resolution_choice   TEXT,
    resolution_text     TEXT,
    resolution_refs_json TEXT NOT NULL DEFAULT '[]',
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    resolved_at         TEXT,
    UNIQUE(client_req_scope, client_req_id)
);

CREATE INDEX IF NOT EXISTS idx_decisions_state_tier ON decisions(state, risk_tier, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_decisions_project ON decisions(project_key, state);
CREATE INDEX IF NOT EXISTS idx_decisions_issue ON decisions(bloom_issue_key);

CREATE TABLE IF NOT EXISTS decision_events (
    seq                 INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type          TEXT NOT NULL,
    entity_id           TEXT NOT NULL,
    actor               TEXT NOT NULL,
    payload_json        TEXT NOT NULL,
    created_at          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS taste_rules (
    id                      TEXT PRIMARY KEY,
    dim_key                 TEXT NOT NULL,
    label                   TEXT NOT NULL,
    kind                    TEXT NOT NULL CHECK (kind IN ('bool', 'number', 'enum')),
    origin                  TEXT NOT NULL CHECK (origin IN ('seed', 'discovered')),
    status                  TEXT NOT NULL CHECK (status IN ('candidate', 'live', 'superseded', 'retired')),
    scope                   TEXT NOT NULL CHECK (scope IN ('user', 'context', 'session')),
    context_id              TEXT NOT NULL DEFAULT '',
    polarity                TEXT NOT NULL CHECK (polarity IN ('want', 'avoid', 'indifferent')),
    strength                TEXT,
    rule_summary            TEXT NOT NULL,
    weight                  REAL NOT NULL DEFAULT 0.65,
    evidence_count          INTEGER NOT NULL DEFAULT 1,
    revision                INTEGER NOT NULL DEFAULT 1,
    last_action_seq         INTEGER NOT NULL DEFAULT 0,
    quotes_json             TEXT NOT NULL,
    superseded_history_json TEXT NOT NULL DEFAULT '[]',
    source_decision_id      TEXT REFERENCES decisions(id),
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    updated_at_ms           INTEGER NOT NULL,
    UNIQUE(dim_key, scope, context_id)
);

CREATE INDEX IF NOT EXISTS idx_taste_active ON taste_rules(status, scope, context_id);

CREATE TABLE IF NOT EXISTS meta_state (
    key                 TEXT PRIMARY KEY,
    value               TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS rule_proposals (
    id                  TEXT PRIMARY KEY,
    source_decision_id  TEXT NOT NULL REFERENCES decisions(id),
    target_kind         TEXT NOT NULL CHECK (target_kind IN (
                            'taste_rule', 'bloom_decision', 'second_brain_capture', 'skill_patch'
                        )),
    scope               TEXT NOT NULL CHECK (scope IN ('user', 'context', 'session')),
    context_id          TEXT,
    dim_key             TEXT NOT NULL,
    label               TEXT NOT NULL,
    proposed_rule       TEXT NOT NULL,
    target_path         TEXT,
    source_quote        TEXT NOT NULL,
    payload_json        TEXT NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'dismissed', 'failed')),
    applied_ref         TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_proposals_status ON rule_proposals(status, created_at DESC);

CREATE TABLE IF NOT EXISTS sync_outbox (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key           TEXT UNIQUE NOT NULL,
    target_system       TEXT NOT NULL CHECK (target_system IN ('apo', 'bloom', 'second_brain', 'telegram')),
    action              TEXT NOT NULL,
    payload_json        TEXT NOT NULL,
    state               TEXT NOT NULL CHECK (state IN ('pending', 'in_flight', 'done', 'dead_letter')),
    attempts            INTEGER NOT NULL DEFAULT 0,
    next_attempt_at     TEXT NOT NULL,
    last_error          TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbox_due ON sync_outbox(state, next_attempt_at);

CREATE TABLE IF NOT EXISTS telegram_messages (
    entity_kind         TEXT NOT NULL CHECK (entity_kind IN ('decision', 'proposal')),
    entity_id           TEXT NOT NULL,
    chat_id             INTEGER NOT NULL,
    message_id          INTEGER NOT NULL,
    created_at          TEXT NOT NULL,
    PRIMARY KEY (entity_kind, entity_id),
    UNIQUE (chat_id, message_id)
);
"#;

pub fn apply_migrations(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA_V1)?;
    migrate_outbox_telegram_target(conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO meta_state (key, value) VALUES ('action_seq', '0')",
        [],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO meta_state (key, value) VALUES ('telegram_update_offset', '0')",
        [],
    )?;
    Ok(())
}

/// Upgrade pre-Telegram databases whose `sync_outbox` CHECK constraint omits `'telegram'`.
fn migrate_outbox_telegram_target(conn: &Connection) -> rusqlite::Result<()> {
    let table_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'sync_outbox'",
            [],
            |r| r.get(0),
        )
        .ok();
    if let Some(sql) = table_sql {
        if !sql.contains("'telegram'") {
            conn.execute_batch(
                r#"
                BEGIN IMMEDIATE;
                CREATE TABLE sync_outbox_new (
                    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                    dedup_key           TEXT UNIQUE NOT NULL,
                    target_system       TEXT NOT NULL CHECK (target_system IN ('apo', 'bloom', 'second_brain', 'telegram')),
                    action              TEXT NOT NULL,
                    payload_json        TEXT NOT NULL,
                    state               TEXT NOT NULL CHECK (state IN ('pending', 'in_flight', 'done', 'dead_letter')),
                    attempts            INTEGER NOT NULL DEFAULT 0,
                    next_attempt_at     TEXT NOT NULL,
                    last_error          TEXT,
                    created_at          TEXT NOT NULL,
                    updated_at          TEXT NOT NULL
                );
                INSERT INTO sync_outbox_new
                    (id, dedup_key, target_system, action, payload_json, state, attempts, next_attempt_at, last_error, created_at, updated_at)
                SELECT
                    id, dedup_key, target_system, action, payload_json, state, attempts, next_attempt_at, last_error, created_at, updated_at
                FROM sync_outbox;
                DROP TABLE sync_outbox;
                ALTER TABLE sync_outbox_new RENAME TO sync_outbox;
                CREATE INDEX IF NOT EXISTS idx_outbox_due ON sync_outbox(state, next_attempt_at);
                COMMIT;
                "#,
            )?;
        }
    }
    Ok(())
}

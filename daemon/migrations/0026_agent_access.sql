-- Permissioned, read-only retrieval for AI agents (docs/PERMISSIONED-RETRIEVAL-SPEC.md).
-- The desktop owner approves every pairing; credentials are short-lived,
-- scoped, revocable, and stored only as SHA-256 hashes. The access log stores
-- keyed query hashes, never query text or returned content.

CREATE TABLE agent_pairing_requests (
    id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    client_name      text NOT NULL CHECK (char_length(client_name) BETWEEN 1 AND 80),
    pairing_code     text NOT NULL,
    poll_secret_hash text NOT NULL,
    requested_scopes text[] NOT NULL,
    status           text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'denied', 'claimed')),
    -- Filled when the owner approves.
    granted_scopes   text[],
    project_ids      uuid[] NOT NULL DEFAULT '{}',
    all_projects     boolean NOT NULL DEFAULT false,
    lifetime_hours   integer CHECK (lifetime_hours BETWEEN 1 AND 24),
    created_at       timestamptz NOT NULL DEFAULT now(),
    expires_at       timestamptz NOT NULL,
    decided_at       timestamptz,
    claimed_at       timestamptz
);
CREATE INDEX agent_pairing_status_idx ON agent_pairing_requests (status, expires_at);

CREATE TABLE agent_credentials (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    pairing_id        uuid REFERENCES agent_pairing_requests (id) ON DELETE SET NULL,
    client_name       text NOT NULL,
    token_hash        text NOT NULL UNIQUE,
    scopes            text[] NOT NULL,
    project_ids       uuid[] NOT NULL DEFAULT '{}',
    all_projects      boolean NOT NULL DEFAULT false,
    created_at        timestamptz NOT NULL DEFAULT now(),
    expires_at        timestamptz NOT NULL,
    revoked_at        timestamptz,
    last_used_at      timestamptz,
    needs_reapproval  boolean NOT NULL DEFAULT false,
    reapproval_reason text,
    window_started_at timestamptz NOT NULL DEFAULT now()
);

-- Distinct units each credential has been given, for the cumulative cap.
CREATE TABLE agent_returned_units (
    credential_id uuid NOT NULL REFERENCES agent_credentials (id) ON DELETE CASCADE,
    unit_id       uuid NOT NULL,
    first_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (credential_id, unit_id)
);

CREATE TABLE agent_access_log (
    id            bigserial PRIMARY KEY,
    at            timestamptz NOT NULL DEFAULT now(),
    credential_id uuid,
    client_name   text,
    endpoint      text NOT NULL,
    outcome       text NOT NULL,
    reason        text,
    scopes        text[],
    query_hash    text,
    result_count  integer,
    record_ids    uuid[],
    latency_ms    integer
);
CREATE INDEX agent_access_log_cred_at_idx ON agent_access_log (credential_id, at DESC);

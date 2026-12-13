-- 047_provider_auth_kind_none.sql · allow no-auth managed model providers
--
-- Local/no-auth OpenAI-compatible providers (e.g. Ollama, LM Studio, or
-- upstream Galley 0.7.x installs with migration 052) store auth_kind = 'none'.
-- Migration 014 restricted managed_model_providers.auth_kind to
-- ('api_key', 'chatgpt_codex_oauth'), which rejects 'none' rows during both
-- runtime saves and cross-version legacy migration (where skipping the
-- provider row would leave orphaned managed_models and trip
-- PRAGMA foreign_key_check).
--
-- SQLite cannot widen a CHECK constraint in place, and SQLx runs each
-- migration inside a transaction where PRAGMA foreign_keys = OFF is a no-op.
-- Drop the child table (managed_models) before dropping the parent
-- (managed_model_providers) so ON DELETE CASCADE never fires, then restore
-- both with their original rowids and indexes.

CREATE TEMP TABLE _mmp_047 AS
SELECT
  rowid AS old_rowid,
  id, display_name, protocol, api_base, api_key_ref, created_at, updated_at,
  auth_kind
FROM managed_model_providers;

CREATE TEMP TABLE _mm_047 AS
SELECT
  rowid AS old_rowid,
  id, provider_id, display_name, model, advanced_options, is_default,
  last_validated_at, created_at, updated_at, sort_order, preset_options
FROM managed_models;

DROP TABLE managed_models;
DROP TABLE managed_model_providers;

CREATE TABLE managed_model_providers (
  id                 TEXT PRIMARY KEY,
  display_name       TEXT NOT NULL,
  protocol           TEXT NOT NULL CHECK (protocol IN ('anthropic', 'openai')),
  api_base           TEXT NOT NULL,
  api_key_ref        TEXT NOT NULL UNIQUE,
  created_at         TEXT NOT NULL,
  updated_at         TEXT NOT NULL,
  auth_kind          TEXT NOT NULL DEFAULT 'api_key'
    CHECK (auth_kind IN ('api_key', 'chatgpt_codex_oauth', 'none'))
);

INSERT INTO managed_model_providers (
  rowid, id, display_name, protocol, api_base, api_key_ref, created_at,
  updated_at, auth_kind
)
SELECT
  old_rowid, id, display_name, protocol, api_base, api_key_ref, created_at,
  updated_at, auth_kind
FROM _mmp_047;

CREATE TABLE managed_models (
  id                 TEXT PRIMARY KEY,
  provider_id        TEXT NOT NULL REFERENCES managed_model_providers(id) ON DELETE CASCADE,
  display_name       TEXT NOT NULL,
  model              TEXT NOT NULL,
  advanced_options   TEXT NOT NULL DEFAULT '{}',
  is_default         INTEGER NOT NULL DEFAULT 0,
  last_validated_at  TEXT,
  created_at         TEXT NOT NULL,
  updated_at         TEXT NOT NULL,
  sort_order         INTEGER NOT NULL DEFAULT 0,
  preset_options     TEXT NOT NULL DEFAULT '{}'
);

INSERT INTO managed_models (
  rowid, id, provider_id, display_name, model, advanced_options, is_default,
  last_validated_at, created_at, updated_at, sort_order, preset_options
)
SELECT
  old_rowid, id, provider_id, display_name, model, advanced_options,
  is_default, last_validated_at, created_at, updated_at, sort_order,
  preset_options
FROM _mm_047
WHERE provider_id IN (SELECT id FROM managed_model_providers);

DROP TABLE _mm_047;
DROP TABLE _mmp_047;

CREATE INDEX managed_model_providers_by_updated_at
  ON managed_model_providers(updated_at DESC);

CREATE INDEX managed_models_by_provider
  ON managed_models(provider_id);

CREATE INDEX managed_models_by_updated_at
  ON managed_models(updated_at DESC);

CREATE UNIQUE INDEX managed_models_one_default
  ON managed_models(is_default)
  WHERE is_default = 1;

CREATE INDEX managed_models_by_sort_order
  ON managed_models(sort_order ASC);

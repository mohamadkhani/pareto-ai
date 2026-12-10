-- 1005_alias_owner: aliases gain an owner (D80, amending D78).
--
-- `owner_subject` is the host's opaque subject id (the gateway's user id).
-- NULL means a global alias managed by an administrator; a non-NULL value is a
-- personal alias that only that subject resolves and sees. An engine table
-- cannot reference the gateway's `users` table (ADR 0008), so there is no
-- foreign key; the host validates the subject before writing.
--
-- Two partial unique indexes replace the single global name index:
--   * one global alias per name, case-insensitively;
--   * one alias per (owner, name), case-insensitively.
-- A personal alias may reuse a global name or another subject's name: the
-- request path prefers the caller's alias, then the global one.

ALTER TABLE model_aliases ADD COLUMN owner_subject TEXT;

DROP INDEX model_aliases_name_unique;

CREATE UNIQUE INDEX model_aliases_global_name
    ON model_aliases (name COLLATE NOCASE)
    WHERE owner_subject IS NULL;

CREATE UNIQUE INDEX model_aliases_owner_name
    ON model_aliases (owner_subject, name COLLATE NOCASE)
    WHERE owner_subject IS NOT NULL;

CREATE INDEX model_aliases_owner ON model_aliases (owner_subject);

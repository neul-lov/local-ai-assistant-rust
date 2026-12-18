-- 0003: custom model paths and persistent permission grants.
-- Neither table holds secrets: model rows hold filesystem paths, grants hold capability + scope.

CREATE TABLE model_registry (
    id             TEXT PRIMARY KEY NOT NULL CHECK (length(id) BETWEEN 3 AND 96),
    path           TEXT NOT NULL UNIQUE CHECK (length(path) BETWEEN 1 AND 4096),
    format         TEXT NOT NULL CHECK (format IN ('mlx', 'gguf')),
    registered_at  TEXT NOT NULL,
    registered_by  TEXT NOT NULL CHECK (length(registered_by) BETWEEN 1 AND 128)
) STRICT;

CREATE TABLE permission_grants (
    id          TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    capability  TEXT NOT NULL CHECK (length(capability) BETWEEN 1 AND 64),
    resource    TEXT CHECK (resource IS NULL OR length(resource) <= 4096),
    requester   TEXT NOT NULL CHECK (length(requester) BETWEEN 1 AND 128),
    granted_at  TEXT NOT NULL,
    expires_at  TEXT
) STRICT;

CREATE INDEX idx_permission_grants_capability ON permission_grants (capability, resource);

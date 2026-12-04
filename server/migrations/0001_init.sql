-- Users, Spaces and who may use them. Pages live in each Space's Durable
-- Object and Artifacts repo, not here.

CREATE TABLE users (
  id TEXT PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  -- Null until the user first signs in (a member can be added by email first).
  signed_in_at TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE spaces (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('personal', 'team')),
  name TEXT NOT NULL,
  -- The Artifacts repo that holds the Space's history.
  repo TEXT NOT NULL UNIQUE,
  created_by TEXT NOT NULL REFERENCES users (id),
  created_at TEXT NOT NULL
);

-- At most one personal Space per user.
CREATE UNIQUE INDEX spaces_personal ON spaces (created_by) WHERE kind = 'personal';

CREATE TABLE memberships (
  space_id TEXT NOT NULL REFERENCES spaces (id),
  user_id TEXT NOT NULL REFERENCES users (id),
  role TEXT NOT NULL CHECK (role IN ('owner', 'editor', 'viewer')),
  created_at TEXT NOT NULL,
  PRIMARY KEY (space_id, user_id)
);

CREATE INDEX memberships_user ON memberships (user_id);

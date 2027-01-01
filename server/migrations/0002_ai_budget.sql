-- One cumulative ceiling for the deployment. No row or zero means paused.
CREATE TABLE ai_budget (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  limit_cents INTEGER NOT NULL CHECK (typeof(limit_cents) = 'integer' AND limit_cents >= 0)
);

-- No account identifiers, messages or tool arguments. An unsettled call
-- keeps its full reservation, including after a crash or a lost reply.
CREATE TABLE ai_calls (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  nanos INTEGER NOT NULL CHECK (nanos >= 0),
  settled INTEGER NOT NULL DEFAULT 0
);

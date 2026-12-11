-- Allow up to 8 rounds per turn (matching MAX_ROUNDS in proxy/src/policy.ts and
-- MAX_ROUND_TRIPS in src/agent/loop.ts). SQLite cannot alter a CHECK constraint
-- in place, so rebuild `requests` with defer_foreign_keys and recreate its
-- indexes and triggers verbatim.
PRAGMA defer_foreign_keys = ON;

CREATE TABLE requests_new (
  id TEXT PRIMARY KEY NOT NULL,
  turn_id TEXT NOT NULL REFERENCES turns(id),
  member_id TEXT NOT NULL REFERENCES members(id),
  round INTEGER NOT NULL CHECK (round BETWEEN 1 AND 8),
  body_hash TEXT NOT NULL,
  prompt_hash TEXT NOT NULL,
  tool_hash TEXT NOT NULL,
  policy_version TEXT NOT NULL,
  reserved INTEGER NOT NULL CHECK (reserved > 0),
  cost INTEGER CHECK (cost >= 0),
  status TEXT NOT NULL CHECK (status IN ('reserved', 'dispatched', 'unknown', 'settled')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  generation_id TEXT,
  model TEXT NOT NULL,
  provider TEXT,
  usage TEXT,
  finish_reason TEXT,
  error_code TEXT,
  duration_ms INTEGER,
  reconcile_after INTEGER NOT NULL DEFAULT 0,
  deadline INTEGER,
  lease_until INTEGER,
  provisional INTEGER NOT NULL DEFAULT 0 CHECK (provisional IN (0, 1)),
  member_cost INTEGER CHECK (member_cost >= 0),
  UNIQUE(turn_id, round)
);

INSERT INTO requests_new (
  id, turn_id, member_id, round, body_hash, prompt_hash, tool_hash, policy_version,
  reserved, cost, status, created_at, updated_at, generation_id, model, provider,
  usage, finish_reason, error_code, duration_ms, reconcile_after,
  deadline, lease_until, provisional, member_cost
)
SELECT
  id, turn_id, member_id, round, body_hash, prompt_hash, tool_hash, policy_version,
  reserved, cost, status, created_at, updated_at, generation_id, model, provider,
  usage, finish_reason, error_code, duration_ms, reconcile_after,
  deadline, lease_until, provisional, member_cost
FROM requests;

-- Drop external trigger referencing `requests` so SQLite can validate schema
-- across DROP TABLE / ALTER TABLE RENAME, then recreate it verbatim below.
DROP TRIGGER conflict_resolve;

DROP TABLE requests;
ALTER TABLE requests_new RENAME TO requests;

CREATE TRIGGER conflict_resolve AFTER UPDATE OF resolved_at ON cost_conflicts
WHEN OLD.resolved_at IS NULL AND NEW.resolved_at IS NOT NULL AND NEW.resolution = 'booked' BEGIN
  UPDATE budget SET spent = spent + MAX(NEW.reported - MAX(NEW.recorded, (SELECT COALESCE(MAX(reported), 0) FROM cost_conflicts
      WHERE request_id = NEW.request_id AND resolution = 'booked' AND resolved_at IS NOT NULL AND id != NEW.id)), 0),
    loss = loss + MAX(NEW.reported - MAX(NEW.recorded, (SELECT reserved FROM requests WHERE id = NEW.request_id),
      (SELECT COALESCE(MAX(reported), 0) FROM cost_conflicts
        WHERE request_id = NEW.request_id AND resolution = 'booked' AND resolved_at IS NOT NULL AND id != NEW.id)), 0)
    WHERE id = 1;
END;

CREATE INDEX requests_member_status ON requests(member_id, status);
CREATE INDEX requests_status_time ON requests(status, updated_at);
CREATE INDEX requests_provisional ON requests(reconcile_after) WHERE provisional = 1;

CREATE TRIGGER reserve_request AFTER INSERT ON requests BEGIN
  UPDATE members SET reserved = reserved + NEW.reserved WHERE id = NEW.member_id;
  UPDATE budget SET reserved = reserved + NEW.reserved WHERE id = 1;
END;

CREATE TRIGGER recovery_admission BEFORE INSERT ON requests BEGIN
  SELECT RAISE(ABORT, 'service_paused') WHERE EXISTS (SELECT 1 FROM budget WHERE recovery_required = 1)
    OR EXISTS (SELECT 1 FROM members WHERE id = NEW.member_id AND recovery_required = 1);
END;

CREATE TRIGGER settle_request AFTER UPDATE OF status ON requests
WHEN NEW.status = 'settled' AND OLD.status != 'settled' BEGIN
  UPDATE members SET reserved = reserved - OLD.reserved,
    spent = spent + iif(NEW.provisional = 1 OR OLD.status = 'unknown', 0, MIN(NEW.cost, OLD.reserved))
    WHERE id = NEW.member_id;
  UPDATE budget SET reserved = reserved - OLD.reserved, spent = spent + NEW.cost,
    loss = loss + iif(NEW.provisional = 0, MAX(NEW.cost - OLD.reserved, 0), 0),
    paused = iif(NEW.provisional = 0 AND NEW.cost > OLD.reserved, 1, paused) WHERE id = 1;
  UPDATE requests SET member_cost = iif(NEW.provisional = 1 OR OLD.status = 'unknown', 0, MIN(NEW.cost, OLD.reserved))
    WHERE id = NEW.id;
END;

CREATE TRIGGER finalize_provisional AFTER UPDATE OF provisional ON requests
WHEN OLD.provisional = 1 AND NEW.provisional = 0 BEGIN
  UPDATE budget SET spent = spent + NEW.cost - OLD.cost,
    loss = loss + MAX(NEW.cost - NEW.reserved, 0),
    paused = iif(NEW.cost > NEW.reserved, 1, paused) WHERE id = 1;
END;

CREATE TRIGGER request_transitions BEFORE UPDATE ON requests BEGIN
  SELECT RAISE(ABORT, 'immutable_request') WHERE NEW.id IS NOT OLD.id OR NEW.member_id IS NOT OLD.member_id
    OR NEW.turn_id IS NOT OLD.turn_id OR NEW.round IS NOT OLD.round OR NEW.reserved IS NOT OLD.reserved;
  SELECT RAISE(ABORT, 'settled_is_terminal') WHERE OLD.status = 'settled' AND NEW.status != 'settled';
  SELECT RAISE(ABORT, 'final_is_immutable') WHERE OLD.status = 'settled' AND OLD.provisional = 0
    AND (NEW.provisional != 0 OR NEW.cost IS NOT OLD.cost);
  SELECT RAISE(ABORT, 'cost_required') WHERE NEW.status = 'settled' AND (NEW.cost IS NULL OR NEW.cost < 0);
  SELECT RAISE(ABORT, 'invalid_provisional') WHERE NEW.provisional = 1
    AND (NEW.status != 'settled' OR NEW.cost IS NOT NEW.reserved);
  -- Only settle_request sets member_cost, once, on a row that is already settled.
  SELECT RAISE(ABORT, 'member_cost_derived') WHERE NEW.member_cost IS NOT OLD.member_cost
    AND (OLD.member_cost IS NOT NULL OR OLD.status != 'settled');
END;

CREATE TRIGGER request_retention BEFORE DELETE ON requests BEGIN
  SELECT RAISE(ABORT, 'unresolved_accounting') WHERE OLD.status != 'settled' OR OLD.provisional = 1
    OR EXISTS (SELECT 1 FROM cost_conflicts WHERE request_id = OLD.id AND resolved_at IS NULL);
END;

CREATE TRIGGER admit_request BEFORE INSERT ON requests BEGIN
  -- A pause is reported first, so even a pre-0007 Worker tells the app the service is paused.
  SELECT RAISE(ABORT, 'service_paused') WHERE EXISTS (SELECT 1 FROM budget WHERE paused = 1);
  -- A Worker that does not set a lease predates this schema; it may not admit calls.
  SELECT RAISE(ABORT, 'lease_required') WHERE NEW.lease_until IS NULL OR NEW.deadline IS NULL;
  SELECT RAISE(ABORT, 'invalid_new_request') WHERE NEW.status != 'reserved' OR NEW.provisional != 0
    OR NEW.cost IS NOT NULL OR NEW.member_cost IS NOT NULL;
  SELECT RAISE(ABORT, 'access_denied') WHERE NOT EXISTS (SELECT 1 FROM members
    WHERE id = NEW.member_id AND revoked = 0 AND deleted_at IS NULL AND period_end > NEW.created_at);
  SELECT RAISE(ABORT, 'turn_closed') WHERE NOT EXISTS (SELECT 1 FROM turns WHERE id = NEW.turn_id
    AND member_id = NEW.member_id AND status = 'running' AND deleted_at IS NULL);
  SELECT RAISE(ABORT, 'invalid_round') WHERE NEW.round != 1 + (SELECT COUNT(*) FROM requests WHERE turn_id = NEW.turn_id)
    OR EXISTS (SELECT 1 FROM requests WHERE turn_id = NEW.turn_id AND status != 'settled');
  SELECT RAISE(ABORT, 'allowance_exhausted') WHERE EXISTS (SELECT 1 FROM members WHERE id = NEW.member_id
    AND spent + reserved + NEW.reserved > allowance);
  SELECT RAISE(ABORT, 'budget_exhausted') WHERE EXISTS (SELECT 1 FROM budget WHERE spent + reserved + NEW.reserved > allowance);
  SELECT RAISE(ABORT, 'busy') WHERE (SELECT COUNT(*) FROM requests
    WHERE status IN ('reserved', 'dispatched') AND lease_until > NEW.created_at) >= (SELECT max_in_flight FROM budget WHERE id = 1);
  -- Two per member: a crashed call holds its slot until its lease ends, about five minutes,
  -- so a second slot lets the member keep asking.
  SELECT RAISE(ABORT, 'busy') WHERE (SELECT COUNT(*) FROM requests WHERE member_id = NEW.member_id
    AND status IN ('reserved', 'dispatched') AND lease_until > NEW.created_at) >= 2;
END;

-- The Hackatime merge reads a device's ai_heartbeats by the time in their body.
CREATE INDEX events_ai_heartbeat_at
    ON events (device_id, (CASE WHEN jsonb_typeof(body->'at') = 'number' THEN (body->>'at')::float8 END))
    WHERE kind = 'ai_heartbeat';

-- A device's presents with their input bits and arrival time, read without touching the rows.
CREATE INDEX events_present_input
    ON events (device_id, ts, (body->>'input')) INCLUDE (received_at)
    WHERE kind = 'present';

-- Reads of every device's recent heartbeats and reader or upload reports walked the whole table.
CREATE INDEX events_hb_ops_ts ON events (ts) WHERE kind IN ('heartbeat', 'ai_heartbeat', 'reader', 'uploads');

-- Credit reads take everything they need from the index.
DROP INDEX spans_user_start;
CREATE INDEX spans_user_start
    ON spans (user_id, start_ts) INCLUDE (end_ts, project, class, device_id);

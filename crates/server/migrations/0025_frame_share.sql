-- Projects whose frames the person shares with programs they join. Other frames never leave their devices.
ALTER TABLE users ADD COLUMN frame_share TEXT[] NOT NULL DEFAULT '{}';

-- One row per frame a device kept, from its frame events. moved_to is the project the person put it in on the device.
-- stored_at is set while a copy of the picture is in storage; gone_at once the device no longer has the picture.
CREATE TABLE frames (
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    picture TEXT NOT NULL,
    device_id BIGINT NOT NULL REFERENCES devices ON DELETE CASCADE,
    ts DOUBLE PRECISION NOT NULL,
    app TEXT NOT NULL,
    project TEXT,
    moved_to TEXT,
    deleted_at TIMESTAMPTZ,
    gone_at TIMESTAMPTZ,
    stored_at TIMESTAMPTZ,
    size INTEGER,
    PRIMARY KEY (user_id, picture)
);
CREATE INDEX frames_device_ts ON frames (device_id, ts);
CREATE INDEX frames_stored ON frames (user_id) WHERE stored_at IS NOT NULL;

-- Stored copies whose row went away (a device or account deleted). The cleanup job removes them from storage.
CREATE TABLE frame_trash (
    key TEXT PRIMARY KEY,
    at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE FUNCTION frame_trash() RETURNS trigger AS $$
BEGIN
    INSERT INTO frame_trash (key) VALUES ('frames/' || OLD.user_id || '/' || OLD.picture || '.jpg') ON CONFLICT DO NOTHING;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER frames_trash AFTER DELETE ON frames FOR EACH ROW WHEN (OLD.stored_at IS NOT NULL) EXECUTE FUNCTION frame_trash();

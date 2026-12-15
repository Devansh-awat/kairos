-- Frames are experimental and opt-in: devices keep pictures of making apps' windows only while frames_on is set.
-- frame_apps are the programs the person added to the built-in list.
ALTER TABLE users ADD COLUMN frames_on BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE users ADD COLUMN frame_apps TEXT[] NOT NULL DEFAULT '{}';

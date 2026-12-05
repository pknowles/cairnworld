-- Time belongs to each character (design.md: Unified game time and activities). There is no
-- world clock and no combat mode, so the old world time and the in_combat/moved/acted flags
-- (never read) go. A character's time is derived: the earliest of its short-action ready
-- times. Both start at 0, midnight; the Storyteller may set another start when the character
-- is alone in its group.
ALTER TABLE world DROP COLUMN time;
ALTER TABLE character DROP COLUMN in_combat;
ALTER TABLE character DROP COLUMN moved;
ALTER TABLE character DROP COLUMN acted;
ALTER TABLE character DROP COLUMN time;

ALTER TABLE character ADD COLUMN move_ready INTEGER NOT NULL DEFAULT 0;
ALTER TABLE character ADD COLUMN action_ready INTEGER NOT NULL DEFAULT 0;

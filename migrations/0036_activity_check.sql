-- Checks on a long move along the way (design.md: UpdateActivityCheckTime). The GM runs no
-- inference while a character walks, so a move it approves as long gets a time, counted on the
-- character's own clock, at which the GM is asked to look at it before it ends. A row exists only
-- while the next check is waiting; it is taken, and `checked` moved up to it, before the GM's turn.
-- `checked` is when the activity was last looked at, which starts as when it began.
ALTER TABLE character_activity ADD COLUMN checked INTEGER NOT NULL DEFAULT 0;

CREATE TABLE activity_check (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character_activity(character_id),
    at INTEGER NOT NULL
);

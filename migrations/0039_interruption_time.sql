-- A character's activity cut short before its end (design.md: ReplaceActivity, and an action
-- begun while busy). The queue row now says when it was cut (`at`, on the character's own
-- clock), and its replacement is optional: a short action interrupts without replacing. A
-- replacement that is a move keeps where it ends and when it is checked.
CREATE TABLE character_next_activity_new (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character_activity(character_id),
    at INTEGER NOT NULL,
    description TEXT,
    seconds INTEGER CHECK (seconds > 10),
    destination TEXT,
    check_after INTEGER NOT NULL DEFAULT 0,
    check_for TEXT NOT NULL DEFAULT '',
    CHECK ((description IS NULL) = (seconds IS NULL))
);
INSERT INTO character_next_activity_new (character_id, at, description, seconds)
SELECT queued.character_id, activity.started, queued.description, queued.seconds
FROM character_next_activity AS queued
JOIN character_activity AS activity ON activity.character_id = queued.character_id;
DROP TABLE character_next_activity;
ALTER TABLE character_next_activity_new RENAME TO character_next_activity;

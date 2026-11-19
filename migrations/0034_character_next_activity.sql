-- The activity the GM replaced a character's current one with while that one was still running
-- (design.md: Unified game time and activities, ReplaceActivity). It waits here, one at most per
-- character, until the world worker resolves the current activity and makes this one current. A
-- second replacement before then overwrites it, since the first has not started.
CREATE TABLE character_next_activity (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character_activity(character_id),
    description TEXT NOT NULL,
    seconds INTEGER NOT NULL CHECK (seconds > 10)
);

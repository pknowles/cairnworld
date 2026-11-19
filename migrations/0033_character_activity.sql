-- A character's current long activity (design.md: Unified game time and activities). A row
-- exists only while the character is busy, so an idle character has none. While busy the
-- character's own time is `ends`; it lasts longer than one ten-second short turn. Times are
-- whole seconds on the character's own clock, 0 being midnight.
CREATE TABLE character_activity (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character(id),
    description TEXT NOT NULL,
    started INTEGER NOT NULL,
    ends INTEGER NOT NULL CHECK (ends > started + 10)
);

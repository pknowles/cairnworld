-- Where a character will be when the move it is busy with ends (design.md: Unified game time and
-- activities, Move). The GM says it when it approves the move, and it takes effect when the
-- activity ends; an interrupted move never gets there, so the row is dropped without effect.
CREATE TABLE activity_destination (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character_activity(character_id),
    position TEXT NOT NULL CHECK (trim(position) <> '')
);

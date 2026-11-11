-- A character is always somewhere: its position within the location is part of being in a group,
-- and an empty one is refused.
CREATE TABLE character_group_positioned (
    character_id INTEGER PRIMARY KEY NOT NULL REFERENCES character(id),
    group_id INTEGER NOT NULL REFERENCES "group"(id),
    description TEXT NOT NULL CHECK (trim(description) <> '')
);
INSERT INTO character_group_positioned (character_id, group_id, description)
    SELECT character_id, group_id, description FROM character_group;
DROP TABLE character_group;
ALTER TABLE character_group_positioned RENAME TO character_group;

-- HP, STR, DEX and WIL record a current and a maximum value (design.md: Rules and action
-- execution), so damage can reduce the current value and recovery restore it up to the maximum,
-- written current/max such as 5/12. A stored plain number becomes both.
UPDATE character SET sheet = json_set(sheet, '$.hp',
    json_extract(sheet, '$.hp') || '/' || json_extract(sheet, '$.hp'))
WHERE json_type(sheet, '$.hp') = 'integer';
UPDATE character SET sheet = json_set(sheet, '$.str',
    json_extract(sheet, '$.str') || '/' || json_extract(sheet, '$.str'))
WHERE json_type(sheet, '$.str') = 'integer';
UPDATE character SET sheet = json_set(sheet, '$.dex',
    json_extract(sheet, '$.dex') || '/' || json_extract(sheet, '$.dex'))
WHERE json_type(sheet, '$.dex') = 'integer';
UPDATE character SET sheet = json_set(sheet, '$.wil',
    json_extract(sheet, '$.wil') || '/' || json_extract(sheet, '$.wil'))
WHERE json_type(sheet, '$.wil') = 'integer';

-- Every save rolled for a character (design.md: Save): the d20 `roll` once, and the `target` it
-- was compared with, the attribute's current value plus the GM's `modifier`. The numbers are
-- kept for the player and developer to see; the agents are told only the outcome.
-- `source_tool_execution_id` is the GM call that asked for it.
CREATE TABLE save_roll (
    id INTEGER PRIMARY KEY NOT NULL,
    character_id INTEGER NOT NULL REFERENCES character(id),
    attribute TEXT NOT NULL CHECK (attribute IN ('str', 'dex', 'wil')),
    reason TEXT NOT NULL,
    modifier INTEGER NOT NULL,
    target INTEGER NOT NULL,
    roll INTEGER NOT NULL CHECK (roll BETWEEN 1 AND 20),
    passed INTEGER NOT NULL CHECK (passed IN (0, 1)),
    source_tool_execution_id INTEGER NOT NULL REFERENCES tool_execution(id)
);

CREATE INDEX save_roll_by_character ON save_roll(character_id);

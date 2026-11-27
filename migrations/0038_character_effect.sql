-- Effects on a character (design.md: AddEffect/RemoveEffect): a condition the GM wrote, such as a
-- scar or a swollen leg. It lasts until `ends` on the character's own clock, or, with no end,
-- until the GM removes it. A character has any number. When one ends the GM is asked to resolve
-- it, which sets `asked` first, so a failed turn cannot ask twice, and the effect is removed only
-- once that turn succeeds; a failed one leaves it in the GM's view for the GM to remove.
-- `source_tool_execution_id` is the GM call that added it, which keeps the evidence of where it
-- came from.
CREATE TABLE character_effect (
    id INTEGER PRIMARY KEY NOT NULL,
    character_id INTEGER NOT NULL REFERENCES character(id),
    description TEXT NOT NULL,
    started INTEGER NOT NULL,
    ends INTEGER,
    asked INTEGER NOT NULL DEFAULT 0,
    source_tool_execution_id INTEGER NOT NULL REFERENCES tool_execution(id)
);

CREATE INDEX character_effect_by_character ON character_effect(character_id);

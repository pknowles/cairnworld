-- The characters in a chat when it stopped being its group's current chat, as IDs: the
-- preferred path through the group graph counts them (player characters first), and a name
-- cannot say who a character is. A group's current chat has none recorded: its characters are
-- the group's own while it is current. This replaces the text list of names, which is now
-- built from these rows where a name is shown.
CREATE TABLE chat_participant (
    branch_id INTEGER NOT NULL REFERENCES history_branch(id),
    character_id INTEGER NOT NULL REFERENCES character(id),
    PRIMARY KEY (branch_id, character_id)
);
ALTER TABLE history_branch DROP COLUMN participants;

-- The group and who was in it when a chat stopped being its group's current one, so a GM
-- joined to this history can be told whose it was (design.md, Context order). A group's
-- current chat has neither: they are read from the group while it is current.
ALTER TABLE history_branch ADD COLUMN group_name TEXT;
ALTER TABLE history_branch ADD COLUMN participants TEXT;

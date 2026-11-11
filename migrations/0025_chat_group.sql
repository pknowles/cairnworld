-- A chat belongs to at most one group, which is the relation itself: a group's GM is the agent
-- of one of its chats, and a chat its group replaced keeps pointing at that group. This
-- replaces the separate table that listed GM agents.
DROP TABLE gm_agent;
ALTER TABLE history_branch ADD COLUMN group_id INTEGER REFERENCES "group"(id);

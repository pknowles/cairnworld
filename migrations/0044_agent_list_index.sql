-- The Agents tab lists the agents that are not a game master's, and every game master's chat belongs to an interaction
-- group (`attach_chat` is the only place that sets it). Listing from the chats with none reads only those, however many
-- GM chats the world has made.
CREATE INDEX agent_list_chats ON chat (agent_id) WHERE interaction_group_id IS NULL;

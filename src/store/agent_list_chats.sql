-- The chats of a world's agents that are not a game master's, found through the partial index `agent_list_chats`: the
-- chats with no interaction group, then each one's agent by key. CROSS JOIN keeps that order written. The cost
-- depends on how many of those chats there are in all, not on how many GM chats the world has made.
SELECT chat.id FROM chat
CROSS JOIN agent ON agent.id = chat.agent_id
WHERE chat.interaction_group_id IS NULL AND agent.world_id = ?

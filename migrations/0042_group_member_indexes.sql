-- Who is in a group, and which group a chat is current for. The inspector counts the characters of each page of
-- chats from these, and without indexes SQLite scanned every group and built a temporary index over every
-- membership on each call, so a page cost more as the world grew.
CREATE INDEX character_interaction_group_by_group ON character_interaction_group (interaction_group_id);
CREATE INDEX interaction_group_by_chat ON interaction_group (chat_id);

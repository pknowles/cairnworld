-- The chats that continue a chat: the inspector's history path looks forward from a chat to the chats
-- that name it as a source. The primary key already serves the other direction.
CREATE INDEX chat_source_by_source ON chat_source (source_chat_id, chat_id);

-- A chat is one agent's stored conversation; a chat source is an earlier chat it continues through a
-- recorded position. The old name "branch" implied a version-control object that does not exist.
-- IDs, ownership and entries are unchanged.
DROP TRIGGER history_parent_same_world;
DROP INDEX history_branch_one_per_agent;

ALTER TABLE history_branch RENAME TO chat;
ALTER TABLE history_parent RENAME TO chat_source;
ALTER TABLE chat_source RENAME COLUMN branch_id TO chat_id;
ALTER TABLE chat_source RENAME COLUMN parent_branch_id TO source_chat_id;
ALTER TABLE history_entry RENAME COLUMN branch_id TO chat_id;
ALTER TABLE agent_history RENAME COLUMN branch_id TO chat_id;
ALTER TABLE chat_participant RENAME COLUMN branch_id TO chat_id;
ALTER TABLE "group" RENAME COLUMN branch_id TO chat_id;
ALTER TABLE invocation RENAME COLUMN branch_id TO chat_id;
ALTER TABLE pending_action RENAME COLUMN gm_branch_id TO gm_chat_id;
ALTER TABLE pending_compaction RENAME COLUMN branch_id TO chat_id;

-- The covered ranges of a summary are stored as JSON with the chat ID key.
UPDATE summary SET covered_ranges = replace(covered_ranges, '"branch_id"', '"chat_id"');

CREATE UNIQUE INDEX chat_one_per_agent ON chat (agent_id);

CREATE TRIGGER chat_source_same_world BEFORE INSERT ON chat_source
WHEN (SELECT agent.world_id FROM chat JOIN agent ON agent.id = chat.agent_id
      WHERE chat.id = NEW.chat_id)
  IS NOT (SELECT agent.world_id FROM chat JOIN agent ON agent.id = chat.agent_id
          WHERE chat.id = NEW.source_chat_id)
BEGIN
    SELECT RAISE(ABORT, 'a chat can only continue chats of its own world');
END;

-- A chat turn is everything one event (a player message, entering the world, a deadline) triggers,
-- across all agents. An agent turn is one agent's run of inferences and tool calls until it stops
-- calling tools. They were called "sequence" and "invocation". IDs and rows are unchanged.
ALTER TABLE sequence RENAME TO chat_turn;
ALTER TABLE sequence_cause RENAME TO chat_turn_cause;
ALTER TABLE invocation RENAME TO agent_turn;

ALTER TABLE chat_turn_cause RENAME COLUMN child_sequence_id TO child_chat_turn_id;
ALTER TABLE action RENAME COLUMN sequence_id TO chat_turn_id;
ALTER TABLE inference RENAME COLUMN sequence_id TO chat_turn_id;
ALTER TABLE inference RENAME COLUMN invocation_id TO agent_turn_id;
ALTER TABLE agent_turn RENAME COLUMN sequence_id TO chat_turn_id;
ALTER TABLE message RENAME COLUMN trigger_sequence_id TO trigger_chat_turn_id;
ALTER TABLE npc_candidate RENAME COLUMN decision_invocation_id TO decision_agent_turn_id;
ALTER TABLE npc_candidate RENAME COLUMN execution_sequence_id TO execution_chat_turn_id;
ALTER TABLE npc_discussion RENAME COLUMN root_sequence_id TO root_chat_turn_id;
ALTER TABLE npc_discussion RENAME COLUMN failure_sequence_id TO failure_chat_turn_id;
ALTER TABLE npc_response_collection RENAME COLUMN root_sequence_id TO root_chat_turn_id;
ALTER TABLE pending_action RENAME COLUMN sequence_id TO chat_turn_id;
ALTER TABLE pending_compaction RENAME COLUMN sequence_id TO chat_turn_id;

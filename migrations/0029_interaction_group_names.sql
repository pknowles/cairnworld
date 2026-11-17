-- An interaction group is the characters who can currently interact with one another, the chat
-- they share and the coarse location that bounds them. The old name "group" led models to expect
-- a faction. IDs, rows and history are unchanged.
DROP INDEX npc_collection_one_collecting_per_group;
DROP INDEX npc_collection_one_selected_per_group;

ALTER TABLE "group" RENAME TO interaction_group;
ALTER TABLE character_group RENAME TO character_interaction_group;
ALTER TABLE character_interaction_group RENAME COLUMN group_id TO interaction_group_id;
ALTER TABLE chat RENAME COLUMN group_id TO interaction_group_id;
ALTER TABLE chat RENAME COLUMN group_name TO interaction_group_name;
ALTER TABLE npc_response_collection RENAME COLUMN group_id TO interaction_group_id;
ALTER TABLE presence_narration RENAME COLUMN group_id TO interaction_group_id;

CREATE UNIQUE INDEX npc_collection_one_collecting_per_interaction_group
    ON npc_response_collection(interaction_group_id) WHERE state = 'collecting';
CREATE UNIQUE INDEX npc_collection_one_selected_per_interaction_group
    ON npc_response_collection(interaction_group_id) WHERE state IN ('selected', 'executing');

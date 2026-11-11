-- A GM is an ordinary agent with one chat, as every other agent has; there is no world-wide
-- GM playing several groups. A group points at its current chat (`group.branch_id`), whose
-- agent is its GM, and a group whose characters change gets a new GM agent and chat.
-- This records which group each GM agent is or was the GM of.
DROP TABLE world_gm;

CREATE TABLE gm_agent (
    agent_id INTEGER PRIMARY KEY NOT NULL REFERENCES agent(id),
    group_id INTEGER NOT NULL REFERENCES "group"(id)
);

CREATE UNIQUE INDEX history_branch_one_per_agent ON history_branch (agent_id);

-- A chat continues chats of other agents (the group it was split from, or the group that
-- joined it), so a parent is no longer an agent's own chat. It must still be in the same world.
CREATE TABLE history_parent_across_agents (
    branch_id INTEGER NOT NULL REFERENCES history_branch(id),
    ordinal INTEGER NOT NULL,
    parent_branch_id INTEGER NOT NULL REFERENCES history_branch(id),
    through_position INTEGER NOT NULL,
    PRIMARY KEY (branch_id, ordinal),
    CHECK (parent_branch_id < branch_id)
);
INSERT INTO history_parent_across_agents (branch_id, ordinal, parent_branch_id, through_position)
    SELECT branch_id, ordinal, parent_branch_id, through_position FROM history_parent;
DROP TABLE history_parent;
ALTER TABLE history_parent_across_agents RENAME TO history_parent;

CREATE TRIGGER history_parent_same_world BEFORE INSERT ON history_parent
WHEN (SELECT agent.world_id FROM history_branch JOIN agent ON agent.id = history_branch.agent_id
      WHERE history_branch.id = NEW.branch_id)
  IS NOT (SELECT agent.world_id FROM history_branch JOIN agent ON agent.id = history_branch.agent_id
          WHERE history_branch.id = NEW.parent_branch_id)
BEGIN
    SELECT RAISE(ABORT, 'a chat can only continue chats of its own world');
END;

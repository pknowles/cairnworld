-- Group changes check active groups for emptiness while holding the write transaction.
CREATE INDEX interaction_group_active_by_world ON interaction_group (world_id) WHERE retired_at IS NULL;

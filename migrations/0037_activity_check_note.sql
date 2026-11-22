-- What the GM asked to look at when it set a check on a long move, so it is told again when the
-- check comes (design.md: UpdateActivityCheckTime).
ALTER TABLE activity_check ADD COLUMN note TEXT NOT NULL DEFAULT '';

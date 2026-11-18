-- A prompt part is one stored piece of a model's input: static text, a range of chat messages or a
-- summary. They were called "segments". The stored values are unchanged.
ALTER TABLE inference RENAME COLUMN segments TO prompt_parts;

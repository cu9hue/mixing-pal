-- No-card 7-day free trial granted after accepting Terms. Cleared when a paid plan or comp takes over.
ALTER TABLE members ADD COLUMN trial INTEGER NOT NULL DEFAULT 0;

-- A first / temporary password (one the account must change at sign-in)
-- stops working after a while. NULL = no expiry: accounts that already
-- carried a pending change before this migration keep working.
ALTER TABLE users ADD COLUMN IF NOT EXISTS initial_password_expires_at TIMESTAMPTZ;

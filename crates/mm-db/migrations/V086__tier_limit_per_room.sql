-- V086: the limit of five tiers is per room, as V025 means it.
--
-- V009's trigger counted every active tier of a creator in one sum: the tiers of all rooms
-- together, although V025 gives each room five of its own, and the free Spectator level (V032),
-- which the server adds to every room a creator looks at. After five rooms a creator could not
-- sell a single tier.
--
-- The limit needs no trigger. V025's unique index allows one row per creator, room and level, and
-- V032's check allows no level above 5, so two requests at once cannot make a sixth. That a paid
-- tier has a level from 1 to 5 is checked by the route that creates it.
--
-- Re-runnable. LAST on purpose: the adoption probe in run_pg_migrations keys on the marker table
-- this migration's last statement creates.
DROP TRIGGER IF EXISTS enforce_max_tiers ON mm_subscription_tiers;
DROP FUNCTION IF EXISTS check_max_tiers();

CREATE TABLE IF NOT EXISTS mm_tier_limit_per_room_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

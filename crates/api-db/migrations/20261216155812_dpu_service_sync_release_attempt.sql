-- Keep an earlier DPF hold release from completing a later attempt on the same host.
ALTER TABLE machine_pending_actions ADD COLUMN release_attempt uuid;

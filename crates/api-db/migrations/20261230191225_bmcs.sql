-- Per-BMC state, keyed by MAC. `pending_actions` lists the actions NICo still
-- owes the BMC, such as applying its account policy, and is empty once none are
-- left. Preingestion and ingestion wait while it is not empty.
CREATE TABLE bmcs (
    bmc_mac_address macaddr PRIMARY KEY,
    pending_actions jsonb NOT NULL DEFAULT '[]'
);

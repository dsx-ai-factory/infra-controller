-- Permanently reserve each settled segment ID so a delayed create cannot reuse it after deletion.
CREATE TABLE cancelled_network_segment_creations (
    segment_id UUID PRIMARY KEY,
    vpc_id UUID NOT NULL,
    prefix CIDR NOT NULL
);

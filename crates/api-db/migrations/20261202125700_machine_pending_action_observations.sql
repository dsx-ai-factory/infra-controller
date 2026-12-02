-- Concurrent observers of the same work share a token until a release invalidates it.
CREATE TABLE machine_pending_action_observations (
    machine_id varchar(64) NOT NULL REFERENCES machines(id) ON UPDATE CASCADE ON DELETE CASCADE,
    kind machine_pending_action_kind NOT NULL,
    token bigint GENERATED ALWAYS AS IDENTITY,
    PRIMARY KEY (machine_id, kind)
);

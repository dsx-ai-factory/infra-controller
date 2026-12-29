-- PostgreSQL providers use the same saved binding and cleanup records as gRPC providers.
ALTER TABLE resource_pool_binding
    DROP CONSTRAINT resource_pool_binding_backend_kind_check,
    ADD CONSTRAINT resource_pool_binding_backend_kind_check
        CHECK (backend_kind IN ('integrated', 'grpc', 'postgres'));

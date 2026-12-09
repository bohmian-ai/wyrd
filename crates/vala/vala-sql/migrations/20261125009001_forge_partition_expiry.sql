-- Admit the partition-expiry maintenance strategy to Forge task state.

ALTER TABLE vala.forge_tasks
    DROP CONSTRAINT forge_tasks_strategy_check,
    ADD CONSTRAINT forge_tasks_strategy_check
        CHECK (strategy IN ('scribe_promotion','small_files','snapshot_expiry','expired_cleanup','orphan_cleanup','manifest_rewrite','partition_expiry'));

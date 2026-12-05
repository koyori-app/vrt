use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        // 外部 HTTP runner。`tenant_id` が NULL ならサービス全体で共有、
        // 値があればそのテナント専属。トークンは平文を保存せず HMAC だけを持つ。
        db.execute_unprepared(
            "CREATE TABLE render_runners (
                id UUID PRIMARY KEY,
                tenant_id UUID NULL REFERENCES tenants(id) ON DELETE CASCADE,
                name VARCHAR(100) NOT NULL,
                token_hash VARCHAR(255) NOT NULL UNIQUE,
                token_last_four VARCHAR(4) NOT NULL,
                revoked BOOLEAN NOT NULL DEFAULT FALSE,
                revoked_at TIMESTAMPTZ,
                created_by UUID REFERENCES users(id) ON DELETE SET NULL,
                last_seen_at TIMESTAMPTZ,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX idx_render_runners_tenant_created_at \
             ON render_runners (tenant_id, created_at DESC)",
        )
        .await?;
        // どの runner がビルドを claim したか（内部 runner は RUNNER_NAME か worker ID）。
        db.execute_unprepared("ALTER TABLE builds ADD COLUMN claimed_by VARCHAR(255)")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("ALTER TABLE builds DROP COLUMN IF EXISTS claimed_by")
            .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS render_runners")
            .await?;
        Ok(())
    }
}

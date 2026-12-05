pub use sea_orm_migration::prelude::*;

mod m20260728000000_initial_schema;
mod m20260729000000_build_logs;
mod m20260730000000_build_retention_limit;
mod m20260801000000_build_approval_evidence;
mod m20260802000000_build_capture_plan;
mod m20260803000000_content_hash_decode_skip;
mod m20260811000000_reduced_motion;
mod m20260825000000_build_failure_classification;
mod m20260826000000_user_language;
mod m20260904000000_build_recompare;
mod m20261201000000_render_runners;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260728000000_initial_schema::Migration),
            Box::new(m20260729000000_build_logs::Migration),
            Box::new(m20260730000000_build_retention_limit::Migration),
            Box::new(m20260801000000_build_approval_evidence::Migration),
            Box::new(m20260802000000_build_capture_plan::Migration),
            Box::new(m20260803000000_content_hash_decode_skip::Migration),
            Box::new(m20260811000000_reduced_motion::Migration),
            Box::new(m20260825000000_build_failure_classification::Migration),
            Box::new(m20260826000000_user_language::Migration),
            Box::new(m20260904000000_build_recompare::Migration),
            Box::new(m20261201000000_render_runners::Migration),
        ]
    }
}

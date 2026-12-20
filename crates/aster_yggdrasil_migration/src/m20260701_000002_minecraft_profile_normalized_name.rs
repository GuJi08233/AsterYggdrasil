//! Add case-insensitive uniqueness for Minecraft profile names.

#![expect(
    clippy::disallowed_methods,
    reason = "historical fork migration whose DDL is frozen as shipped"
)]

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Superseded by upstream `m20261212_000003_player_name_keys`, which
        // establishes cross-database case-insensitive uniqueness via `name_key`
        // and retires any legacy `normalized_name` column on upgraded fork DBs.
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager
            .has_index(
                "minecraft_profiles",
                "idx_minecraft_profiles_normalized_name_unique",
            )
            .await?
        {
            drop_normalized_name_unique_index(manager).await?;
        }
        if manager
            .has_column("minecraft_profiles", "normalized_name")
            .await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(MinecraftProfiles::Table)
                        .drop_column(MinecraftProfiles::NormalizedName)
                        .to_owned(),
                )
                .await?;
            create_profile_name_unique_index(manager).await?;
        }
        Ok(())
    }
}

async fn create_profile_name_unique_index(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.get_database_backend() == DatabaseBackend::MySql {
        return execute_unprepared(
            manager,
            "CREATE UNIQUE INDEX idx_minecraft_profiles_name_unique \
             ON minecraft_profiles (name)",
        )
        .await;
    }

    manager
        .create_index(
            Index::create()
                .name("idx_minecraft_profiles_name_unique")
                .table(MinecraftProfiles::Table)
                .col(MinecraftProfiles::Name)
                .unique()
                .if_not_exists()
                .to_owned(),
        )
        .await
}

async fn drop_normalized_name_unique_index(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    match manager.get_database_backend() {
        DatabaseBackend::MySql => {
            execute_unprepared(
                manager,
                "DROP INDEX idx_minecraft_profiles_normalized_name_unique ON minecraft_profiles",
            )
            .await
        }
        _ => {
            manager
                .drop_index(
                    Index::drop()
                        .name("idx_minecraft_profiles_normalized_name_unique")
                        .table(MinecraftProfiles::Table)
                        .if_exists()
                        .to_owned(),
                )
                .await
        }
    }
}

async fn execute_unprepared(manager: &SchemaManager<'_>, sql: &str) -> Result<(), DbErr> {
    manager.get_connection().execute_unprepared(sql).await?;
    Ok(())
}

#[derive(DeriveIden)]
enum MinecraftProfiles {
    Table,
    Name,
    NormalizedName,
}

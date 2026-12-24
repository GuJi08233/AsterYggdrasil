//! Database persistence and official texture sync for completed Microsoft
//! official Minecraft account bindings.

use chrono::Utc;
use sea_orm::sea_query::{Alias, Expr, Query};
use sea_orm::{ConnectionTrait, ExprTrait as _};

use crate::api::error_code::AsterErrorCode;
use crate::db::repository::{account_profile_repo, minecraft_profile_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use aster_forge_db::clock::WaitBound;
use aster_yggdrasil_model::entities::{external_auth_provider, minecraft_profile};
use aster_yggdrasil_model::types::user::UserRole;
use aster_yggdrasil_model::types::yggdrasil::{MinecraftProfileSource, MinecraftTextureType};

use super::super::MINECRAFT_IDENTITY_NAMESPACE;
use super::MicrosoftMinecraftAccount;

pub(super) struct ApplyBindingResult {
    pub(super) identity_id: i64,
    pub(super) profile: minecraft_profile::Model,
    pub(super) identity_linked: bool,
    pub(super) profile_created: bool,
}

pub(super) async fn sync_official_minecraft_textures(
    state: &impl SharedRuntimeState,
    profile: &minecraft_profile::Model,
    account: &MicrosoftMinecraftAccount,
) {
    if let Some(official) = account.official_textures.skin.as_ref()
        && let Err(error) = crate::services::texture::import_official_texture_to_profile(
            state,
            profile,
            MinecraftTextureType::Skin,
            official.texture_model,
            &official.url,
        )
        .await
    {
        tracing::warn!(
            error = ?error,
            profile_id = profile.id,
            profile_uuid = %profile.uuid,
            texture_type = MinecraftTextureType::Skin.as_str(),
            "failed to sync official Minecraft profile texture"
        );
    }

    if let Some(official) = account.official_textures.cape.as_ref()
        && let Err(error) = crate::services::texture::import_official_texture_to_profile(
            state,
            profile,
            MinecraftTextureType::Cape,
            official.texture_model,
            &official.url,
        )
        .await
    {
        tracing::warn!(
            error = ?error,
            profile_id = profile.id,
            profile_uuid = %profile.uuid,
            texture_type = MinecraftTextureType::Cape.as_str(),
            "failed to sync official Minecraft profile texture"
        );
    }
}

pub(super) async fn user_role_for_binding(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<UserRole> {
    Ok(account_profile_repo::find_by_id(state.reader_db(), user_id)
        .await?
        .map_or(UserRole::User, |profile| profile.role))
}

pub(super) async fn apply_minecraft_binding(
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    user_id: i64,
    user_role: UserRole,
    account: &MicrosoftMinecraftAccount,
) -> Result<ApplyBindingResult> {
    crate::services::user::ban::ensure_user_not_banned(
        state,
        user_id,
        aster_yggdrasil_model::types::permission::capability::profile::MANAGE,
    )
    .await?;
    aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        let now = state
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(AsterError::from)?;
        let (identity_id, identity_linked) =
            ensure_minecraft_identity(txn, user_id, provider, account, now).await?;
        let (profile, profile_created) =
            ensure_minecraft_profile(txn, state, user_id, user_role, account).await?;
        Ok(ApplyBindingResult {
            identity_id,
            profile,
            identity_linked,
            profile_created,
        })
    })
    .await
}

async fn ensure_minecraft_identity<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    provider: &external_auth_provider::Model,
    account: &MicrosoftMinecraftAccount,
    now: chrono::DateTime<Utc>,
) -> Result<(i64, bool)> {
    let backend = db.get_database_backend();
    let table = Alias::new("aster_forge_external_auth_identities");

    let by_subject = Query::select()
        .columns([Alias::new("id"), Alias::new("account_id")])
        .from(table.clone())
        .and_where(Expr::col(Alias::new("identity_namespace")).eq(MINECRAFT_IDENTITY_NAMESPACE))
        .and_where(Expr::col(Alias::new("subject")).eq(account.uuid.as_str()))
        .to_owned();
    if let Some(row) = db
        .query_one_raw(backend.build(&by_subject))
        .await
        .map_err(|error| {
            AsterError::database_operation(format!("find minecraft identity: {error}"))
        })?
    {
        let id: i64 = row.try_get("", "id").map_err(|error| {
            AsterError::database_operation(format!("read identity id: {error}"))
        })?;
        let account_id: i64 = row.try_get("", "account_id").map_err(|error| {
            AsterError::database_operation(format!("read identity account_id: {error}"))
        })?;
        if account_id != user_id {
            return Err(AsterError::auth_forbidden_code(
                AsterErrorCode::ExternalAuthIdentityConflict,
                "Minecraft account is already linked to another user",
            ));
        }
        let touch = Query::update()
            .table(table)
            .value(
                Alias::new("display_name_snapshot"),
                Expr::val(Some(account.name.clone())),
            )
            .value(Alias::new("updated_at"), Expr::val(now))
            .value(Alias::new("last_login_at"), Expr::val(Some(now)))
            .and_where(Expr::col(Alias::new("id")).eq(id))
            .to_owned();
        db.execute_raw(backend.build(&touch))
            .await
            .map_err(|error| {
                AsterError::database_operation(format!("touch minecraft identity: {error}"))
            })?;
        return Ok((id, false));
    }

    let by_provider = Query::select()
        .column(Alias::new("provider_id"))
        .from(table.clone())
        .and_where(Expr::col(Alias::new("provider_id")).eq(provider.id))
        .and_where(Expr::col(Alias::new("account_id")).eq(user_id))
        .to_owned();
    if let Some(row) = db
        .query_one_raw(backend.build(&by_provider))
        .await
        .map_err(|error| {
            AsterError::database_operation(format!("find user provider identity: {error}"))
        })?
    {
        let existing_provider_id: i64 = row.try_get("", "provider_id").map_err(|error| {
            AsterError::database_operation(format!("read identity provider_id: {error}"))
        })?;
        return Err(AsterError::auth_forbidden_code(
            AsterErrorCode::ExternalAuthIdentityConflict,
            format!(
                "user already linked a different account for external auth provider #{existing_provider_id}"
            ),
        ));
    }

    let insert = Query::insert()
        .into_table(table.clone())
        .columns([
            Alias::new("account_id"),
            Alias::new("provider_id"),
            Alias::new("identity_namespace"),
            Alias::new("subject"),
            Alias::new("email_snapshot"),
            Alias::new("display_name_snapshot"),
            Alias::new("created_at"),
            Alias::new("updated_at"),
            Alias::new("last_login_at"),
        ])
        .values_panic([
            user_id.into(),
            provider.id.into(),
            MINECRAFT_IDENTITY_NAMESPACE.into(),
            account.uuid.clone().into(),
            Option::<String>::None.into(),
            Some(account.name.clone()).into(),
            now.into(),
            now.into(),
            Some(now).into(),
        ])
        .to_owned();
    db.execute_raw(backend.build(&insert))
        .await
        .map_err(|error| {
            AsterError::database_operation(format!("insert minecraft identity: {error}"))
        })?;

    let created = db
        .query_one_raw(backend.build(&by_subject))
        .await
        .map_err(|error| {
            AsterError::database_operation(format!("reload inserted minecraft identity: {error}"))
        })?
        .ok_or_else(|| {
            AsterError::internal_error("inserted minecraft external identity not found")
        })?;
    let id: i64 = created.try_get("", "id").map_err(|error| {
        AsterError::database_operation(format!("read inserted identity id: {error}"))
    })?;
    Ok((id, true))
}

async fn ensure_minecraft_profile<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user_id: i64,
    user_role: UserRole,
    account: &MicrosoftMinecraftAccount,
) -> Result<(minecraft_profile::Model, bool)> {
    if let Some(existing) = minecraft_profile_repo::find_by_uuid(db, &account.uuid).await? {
        if existing.user_id != user_id {
            return Err(AsterError::validation_error_code(
                AsterErrorCode::MinecraftProfileUuidTaken,
                "Minecraft profile UUID is already bound to another user",
            ));
        }
        return Ok((existing, false));
    }

    let profile = crate::services::yggdrasil::create_profile_with_uuid_in_connection(
        state,
        db,
        user_id,
        user_role,
        &account.uuid,
        &account.name,
        MinecraftProfileSource::Microsoft,
    )
    .await?;
    Ok((profile, true))
}

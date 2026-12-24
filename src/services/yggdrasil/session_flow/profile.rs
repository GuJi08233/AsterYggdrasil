use crate::api::error_code::AsterErrorCode;
use crate::db::repository::{account_profile_repo, minecraft_profile_repo, yggdrasil_session_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{
    CacheRuntimeState, DatabaseRuntimeState, RuntimeConfigRuntimeState, TextureStorageRuntimeState,
};
use crate::services::commit_effects::CommitEffects;
use crate::services::user::ResourceWriter;
use crate::services::{texture, user};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::{InTransaction, with_transaction_effects};
use aster_yggdrasil_model::entities::minecraft_profile;
use aster_yggdrasil_model::types::{
    permission::capability, user::UserRole, yggdrasil::MinecraftProfileSource,
};
use aster_yggdrasil_protocol::{YggdrasilProfile, minecraft_profile_name_is_valid};
use serde::Serialize;

/// Outcome of deleting a Minecraft profile: the profile snapshot plus the
/// cleanup performed alongside it.
#[derive(Debug, Clone)]
pub struct DeleteMinecraftProfileResult {
    /// The profile row as it looked right before deletion.
    pub profile: minecraft_profile::Model,
    /// Number of texture bindings removed with the profile.
    pub deleted_texture_count: usize,
    /// Number of tokens revoked because they selected this profile.
    pub revoked_token_count: u64,
}

/// Outcome of a profile rename, keeping the old name and the token state
/// change triggered by it.
#[derive(Debug, Clone)]
pub struct RenameMinecraftProfileResult {
    /// The profile row after the rename.
    pub profile: minecraft_profile::Model,
    /// Name the profile had before the rename.
    pub old_name: String,
    /// Number of bound tokens temporarily invalidated so launchers must
    /// refresh to pick up the new name.
    pub temporarily_invalidated_token_count: u64,
}

/// User-facing Minecraft profile summary returned by `/api/v1/me/minecraft-profiles`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct ProjectMinecraftProfile {
    /// Unsigned (dash-less) lowercase profile UUID, 32 hex characters.
    pub id: String,
    /// Current player name.
    pub name: String,
    /// Origin of this profile (`local` or `microsoft`).
    pub source: MinecraftProfileSource,
}

/// Administrative/user-facing info about a Minecraft profile.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MinecraftProfileInfo {
    /// Profile row id.
    pub id: i64,
    /// Owning user's row id.
    pub user_id: i64,
    /// Profile UUID (unhyphenated 32-char hex) used as the Yggdrasil player id.
    pub uuid: String,
    /// Current player name.
    pub name: String,
    /// Origin of this profile (`local` or `microsoft`).
    pub source: MinecraftProfileSource,
    /// Number of user-initiated renames consumed so far.
    pub rename_count: i32,
    /// Comma-separated texture types the profile may upload (skin/cape).
    pub uploadable_textures: String,
    /// Default skin arm model used when no skin texture overrides it.
    pub texture_model: aster_yggdrasil_model::types::yggdrasil::MinecraftTextureModel,
    /// When the profile was created (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// When the profile was last updated (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Client-facing message for a rejected Minecraft profile name. The rule
/// itself lives in the protocol crate (`minecraft_profile_name_is_valid`);
/// this text mirrors the protocol validator's message so every layer answers
/// with the same wording.
const PROFILE_NAME_INVALID_MESSAGE: &str =
    "profile name must be 3-16 ASCII letters, numbers, or underscores";

/// Validates a Minecraft profile name against the protocol rule (3-16 ASCII
/// letters, digits, or underscores).
pub fn validate_profile_name(name: &str) -> Result<()> {
    if minecraft_profile_name_is_valid(name) {
        Ok(())
    } else {
        Err(AsterError::validation_error(PROFILE_NAME_INVALID_MESSAGE))
    }
}

fn profile_name_taken_error() -> AsterError {
    AsterError::validation_error_code(
        AsterErrorCode::MinecraftProfileNameTaken,
        "profile name already exists",
    )
}

/// Resolves which constraint a failed profile write violated, following the
/// same approach as account creation: the classified database error kind
/// tells a unique violation apart, and a fresh lookup decides whether the
/// name is the colliding value. The lookup runs after the transaction ended
/// (PostgreSQL rejects statements in an aborted transaction). Anything else —
/// UUID collisions included — propagates unchanged.
async fn map_profile_name_conflict<S>(
    state: &S,
    error: AsterError,
    name: &str,
    profile_id: Option<i64>,
) -> AsterError
where
    S: DatabaseRuntimeState,
{
    if error.database_error_kind() != Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) {
        return error;
    }
    match minecraft_profile_repo::find_by_name(state.writer_db(), name).await {
        Ok(Some(existing)) if Some(existing.id) != profile_id => profile_name_taken_error(),
        _ => error,
    }
}

/// Projects a profile row into the minimal Yggdrasil profile shape
/// (`id`/`name`, no properties) used in protocol listings.
pub fn profile_summary(profile: &minecraft_profile::Model) -> YggdrasilProfile {
    YggdrasilProfile {
        id: profile.uuid.clone(),
        name: profile.name.clone(),
        properties: None,
    }
}

/// Projects a profile row into [`ProjectMinecraftProfile`] including its
/// origin (`local` or `microsoft`) for site API responses.
pub fn project_profile_summary(profile: &minecraft_profile::Model) -> ProjectMinecraftProfile {
    ProjectMinecraftProfile {
        id: profile.uuid.clone(),
        name: profile.name.clone(),
        source: profile.source,
    }
}

/// Projects a profile row into [`MinecraftProfileInfo`]; pure mapping.
pub fn profile_info(profile: &minecraft_profile::Model) -> MinecraftProfileInfo {
    MinecraftProfileInfo {
        id: profile.id,
        user_id: profile.user_id,
        uuid: profile.uuid.clone(),
        name: profile.name.clone(),
        source: profile.source,
        rename_count: profile.rename_count,
        uploadable_textures: profile.uploadable_textures.clone(),
        texture_model: profile.texture_model,
        created_at: profile.created_at,
        updated_at: profile.updated_at,
    }
}

fn validate_reserved_profile_name(name: &str, allow_reserved_linuxdo_name: bool) -> Result<()> {
    if allow_reserved_linuxdo_name {
        return Ok(());
    }
    crate::services::auth::local::validate_reserved_username(name)
}

async fn ensure_name_not_reserved_by_mojang<S>(state: &S, name: &str) -> Result<()>
where
    S: RuntimeConfigRuntimeState,
{
    let policy = state.runtime_config().yggdrasil();
    if !policy.mojang_name_check_enabled {
        return Ok(());
    }
    match super::mojang::lookup_profile_name(state, name).await? {
        super::mojang::MojangProfileNameLookup::NotFound => Ok(()),
        super::mojang::MojangProfileNameLookup::Found(profile) => {
            tracing::debug!(
                profile_name = %name,
                mojang_profile_name = %profile.name,
                mojang_profile_uuid = %profile.uuid,
                "minecraft profile name rejected because it exists on Mojang"
            );
            Err(AsterError::validation_error_code(
                AsterErrorCode::MinecraftProfileNameReservedByMojang,
                "profile name is already used by an official Minecraft account",
            ))
        }
    }
}

/// Creates a Minecraft profile for the user: name is validated (3-16 ASCII
/// letters/digits/underscores), checked against per-user profile limits and
/// optional Mojang name reservation, and must be unique among live profiles.
pub async fn create_profile<S>(
    state: &S,
    user_id: i64,
    name: &str,
) -> Result<minecraft_profile::Model>
where
    S: DatabaseRuntimeState + RuntimeConfigRuntimeState,
{
    create_profile_inner(state, user_id, name, false).await
}

/// Creates a Minecraft profile automatically during external authentication
/// (such as LinuxDO first-login auto-provisioning).
pub async fn create_profile_for_external_auth<S>(
    state: &S,
    user_id: i64,
    name: &str,
) -> Result<minecraft_profile::Model>
where
    S: DatabaseRuntimeState + RuntimeConfigRuntimeState,
{
    create_profile_inner(state, user_id, name, true).await
}

async fn create_profile_inner<S>(
    state: &S,
    user_id: i64,
    name: &str,
    allow_reserved_linuxdo_name: bool,
) -> Result<minecraft_profile::Model>
where
    S: DatabaseRuntimeState + RuntimeConfigRuntimeState,
{
    tracing::debug!(user_id, name_len = name.len(), "creating minecraft profile");
    user::ban::ensure_user_not_banned(state, user_id, capability::profile::MANAGE).await?;
    validate_profile_name(name)?;
    validate_reserved_profile_name(name, allow_reserved_linuxdo_name)?;
    let user_role = account_profile_repo::find_by_id(state.reader_db(), user_id)
        .await?
        .map_or(UserRole::User, |profile| profile.role);
    let policy = state.runtime_config().yggdrasil();
    if !user_role.is_admin() {
        let existing_count =
            minecraft_profile_repo::count_by_user(state.reader_db(), user_id).await?;
        if existing_count >= policy.max_profiles_per_user {
            tracing::debug!(
                user_id,
                existing_count,
                max = policy.max_profiles_per_user,
                "minecraft profile creation rejected because user reached profile limit"
            );
            return Err(AsterError::validation_error_code(
                AsterErrorCode::MinecraftProfileLimitExceeded,
                "profile limit reached for this user",
            ));
        }
    }
    ensure_name_not_reserved_by_mojang(state, name).await?;
    let profile = aster_forge_db::transaction::with_transaction(
        state.writer_db(),
        async |txn| -> Result<minecraft_profile::Model> {
            let now = state
                .clock()
                .now_unlocked(WaitBound::RowLocksOf("a Minecraft profile transaction"))?;
            if !user_role.is_admin() {
                let existing_count = minecraft_profile_repo::count_by_user(txn, user_id).await?;
                if existing_count >= policy.max_profiles_per_user {
                    return Err(AsterError::validation_error_code(
                        AsterErrorCode::MinecraftProfileLimitExceeded,
                        "profile limit reached for this user",
                    ));
                }
            }
            if minecraft_profile_repo::find_by_name(txn, name)
                .await?
                .is_some()
            {
                tracing::debug!(
                    user_id,
                    profile_name = name,
                    "minecraft profile creation rejected because name is taken"
                );
                return Err(profile_name_taken_error());
            }
            minecraft_profile_repo::create_with_source(
                txn,
                user_id,
                &aster_forge_utils::id::new_short_token(),
                name,
                MinecraftProfileSource::Local,
                aster_yggdrasil_model::types::yggdrasil::MinecraftTextureModel::Default,
                &policy.uploadable_textures_value(),
                now,
            )
            .await
        },
    )
    .await;
    let profile = match profile {
        Ok(profile) => profile,
        Err(error) => return Err(map_profile_name_conflict(state, error, name, None).await),
    };
    tracing::debug!(
        user_id,
        profile_id = profile.id,
        profile_uuid = %profile.uuid,
        uploadable_textures = %profile.uploadable_textures,
        "created minecraft profile"
    );
    Ok(profile)
}

/// Creates a Minecraft profile with an explicit UUID and source inside an
/// active database connection/transaction (used by Microsoft official account
/// binding). Callers must verify user ban status before starting the
/// transaction so single-connection SQLite pools cannot deadlock.
pub async fn create_profile_with_uuid_in_connection<S, C>(
    state: &S,
    db: &C,
    user_id: i64,
    user_role: UserRole,
    uuid: &str,
    name: &str,
    source: MinecraftProfileSource,
) -> Result<minecraft_profile::Model>
where
    S: DatabaseRuntimeState + RuntimeConfigRuntimeState,
    C: sea_orm::ConnectionTrait,
{
    let policy = state.runtime_config().yggdrasil();
    if !user_role.is_admin() {
        let existing_count = minecraft_profile_repo::count_by_user(db, user_id).await?;
        if existing_count >= policy.max_profiles_per_user {
            return Err(AsterError::validation_error_code(
                AsterErrorCode::MinecraftProfileLimitExceeded,
                "profile limit reached for this user",
            ));
        }
    }
    validate_profile_name(name)?;
    if source == MinecraftProfileSource::Local {
        validate_reserved_profile_name(name, false)?;
        ensure_name_not_reserved_by_mojang(state, name).await?;
    }
    if minecraft_profile_repo::find_by_uuid(db, uuid)
        .await?
        .is_some()
    {
        return Err(AsterError::validation_error_code(
            AsterErrorCode::MinecraftProfileUuidTaken,
            "profile uuid already exists",
        ));
    }
    if minecraft_profile_repo::find_by_name(db, name)
        .await?
        .is_some()
    {
        return Err(profile_name_taken_error());
    }
    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a Minecraft profile transaction"))?;
    minecraft_profile_repo::create_with_source(
        db,
        user_id,
        uuid,
        name,
        source,
        aster_yggdrasil_model::types::yggdrasil::MinecraftTextureModel::Default,
        &policy.uploadable_textures_value(),
        now,
    )
    .await
}

/// Deletes one of the user's profiles by UUID: removes its texture bindings
/// and assets, revokes tokens bound to it, then deletes the row, all in one
/// transaction. `None` when the UUID does not belong to this user.
pub async fn delete_profile_for_user<S>(
    state: &S,
    user_id: i64,
    uuid: &str,
) -> Result<Option<DeleteMinecraftProfileResult>>
where
    S: CacheRuntimeState + DatabaseRuntimeState + TextureStorageRuntimeState,
{
    tracing::debug!(
        user_id,
        profile_uuid = uuid,
        "deleting minecraft profile for user"
    );
    user::ban::ensure_user_not_banned(state, user_id, capability::profile::MANAGE).await?;
    delete_profile(state, ResourceWriter::Owner, user_id, uuid).await
}

/// Administrative profile deletion: same lifecycle as
/// [`delete_profile_for_user`] without the owner's capability-ban check, so an
/// administrator can remove profiles of restricted accounts. `staff` must be allowed to manage
/// the owner (`ResourceWriter`), judged in the deletion's transaction.
pub async fn delete_profile_as_admin<S>(
    state: &S,
    staff: aster_forge_auth::AccountId,
    user_id: i64,
    uuid: &str,
) -> Result<Option<DeleteMinecraftProfileResult>>
where
    S: CacheRuntimeState + DatabaseRuntimeState + TextureStorageRuntimeState,
{
    tracing::debug!(
        user_id,
        profile_uuid = uuid,
        "admin deleting minecraft profile"
    );
    delete_profile(state, ResourceWriter::Staff(staff), user_id, uuid).await
}

async fn delete_profile<S>(
    state: &S,
    writer: ResourceWriter,
    user_id: i64,
    uuid: &str,
) -> Result<Option<DeleteMinecraftProfileResult>>
where
    S: CacheRuntimeState + DatabaseRuntimeState + TextureStorageRuntimeState,
{
    let result = with_transaction_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| -> Result<_> {
            writer.ensure_in(txn, &[user_id]).await?;
            let Some(profile) =
                minecraft_profile_repo::find_by_uuid_for_user(txn, uuid, user_id).await?
            else {
                return Ok(None);
            };
            delete_profile_on(txn, effects, &profile, state.clock())
                .await
                .map(Some)
        },
    )
    .await?;
    match result.as_ref() {
        Some(result) => tracing::debug!(
            user_id,
            profile_id = result.profile.id,
            profile_uuid = %result.profile.uuid,
            deleted_texture_count = result.deleted_texture_count,
            revoked_token_count = result.revoked_token_count,
            "deleted minecraft profile"
        ),
        None => tracing::debug!(
            user_id,
            profile_uuid = uuid,
            "minecraft profile delete skipped because profile was not found"
        ),
    }
    Ok(result)
}

/// Deletes a profile inside the caller's transaction: texture bindings and
/// unreferenced assets, every token that selected it, and the row itself. The
/// cache invalidations are recorded in `effects`, so a committed-but-unreported
/// deletion never leaves cached tokens or properties behind.
pub(crate) async fn delete_profile_on(
    txn: &impl InTransaction,
    effects: &mut CommitEffects,
    profile: &minecraft_profile::Model,
    clock: &aster_forge_db::clock::TxnClock,
) -> Result<DeleteMinecraftProfileResult> {
    let deleted_textures =
        texture::delete_all_textures_for_profile_on(txn, effects, profile.id, clock).await?;
    let revoked_token_count = yggdrasil_session_repo::delete_for_profile(txn, profile.id).await?;
    effects.invalidate_profile_textures(profile.id);
    effects.invalidate_profile_name(&profile.name);
    let deleted_profile = minecraft_profile_repo::delete_by_id(txn, profile.id)
        .await?
        .unwrap_or_else(|| profile.clone());
    Ok(DeleteMinecraftProfileResult {
        profile: deleted_profile,
        deleted_texture_count: deleted_textures.len(),
        revoked_token_count,
    })
}

/// User-facing rename: checks ban status, name validity, official-profile
/// readonly guard, rename quota, and Mojang name reservation, then renames
/// atomically. `None` when the UUID does not belong to this user.
pub async fn rename_profile_for_user<S>(
    state: &S,
    user_id: i64,
    uuid: &str,
    new_name: &str,
) -> Result<Option<RenameMinecraftProfileResult>>
where
    S: CacheRuntimeState
        + DatabaseRuntimeState
        + RuntimeConfigRuntimeState
        + TextureStorageRuntimeState,
{
    tracing::debug!(
        user_id,
        profile_uuid = uuid,
        new_name_len = new_name.len(),
        "renaming minecraft profile for user"
    );
    user::ban::ensure_user_not_banned(state, user_id, capability::profile::MANAGE).await?;
    validate_profile_name(new_name)?;
    validate_reserved_profile_name(new_name, false)?;
    let Some(profile) =
        minecraft_profile_repo::find_by_uuid_for_user(state.reader_db(), uuid, user_id).await?
    else {
        tracing::debug!(
            user_id,
            profile_uuid = uuid,
            "minecraft profile rename skipped because profile was not found"
        );
        return Ok(None);
    };
    if profile.name == new_name {
        return Ok(Some(RenameMinecraftProfileResult {
            old_name: profile.name.clone(),
            profile,
            temporarily_invalidated_token_count: 0,
        }));
    }
    if profile.source == MinecraftProfileSource::Microsoft {
        return Err(AsterError::validation_error_code(
            AsterErrorCode::MinecraftProfileOfficialNameReadonly,
            "official Minecraft profile name cannot be changed on this site",
        ));
    }
    let policy = state.runtime_config().yggdrasil();
    if u64::try_from(profile.rename_count).unwrap_or(0) >= policy.max_profile_renames {
        return Err(AsterError::validation_error_code(
            AsterErrorCode::MinecraftProfileRenameLimitExceeded,
            "profile rename limit reached",
        ));
    }
    ensure_name_not_reserved_by_mojang(state, new_name).await?;
    let max_renames = i64::try_from(policy.max_profile_renames).unwrap_or(i64::MAX);
    rename_profile_inner(
        state,
        ResourceWriter::Owner,
        profile,
        new_name,
        Some(max_renames),
    )
    .await
    .map(Some)
}

/// Renames a profile inside a transaction: UUID, texture bindings, and audit
/// trail stay intact, tokens bound to the profile are temporarily invalidated
/// so launchers must call refresh to observe the new name. Same-name requests
/// are a counted no-op. Staff (`writer`) must be allowed to manage the owner, judged in the
/// rename's transaction.
pub async fn rename_profile<S>(
    state: &S,
    writer: ResourceWriter,
    profile: minecraft_profile::Model,
    new_name: &str,
) -> Result<RenameMinecraftProfileResult>
where
    S: CacheRuntimeState + DatabaseRuntimeState + TextureStorageRuntimeState,
{
    rename_profile_inner(state, writer, profile, new_name, None).await
}

async fn rename_profile_inner<S>(
    state: &S,
    writer: ResourceWriter,
    profile: minecraft_profile::Model,
    new_name: &str,
    max_renames: Option<i64>,
) -> Result<RenameMinecraftProfileResult>
where
    S: CacheRuntimeState + DatabaseRuntimeState + TextureStorageRuntimeState,
{
    validate_profile_name(new_name)?;
    if profile.name == new_name {
        tracing::debug!(
            profile_id = profile.id,
            profile_uuid = %profile.uuid,
            "minecraft profile rename no-op because name is unchanged"
        );
        return Ok(RenameMinecraftProfileResult {
            old_name: profile.name.clone(),
            profile,
            temporarily_invalidated_token_count: 0,
        });
    }

    // Cheap writer-side pre-check before any cache churn: a name already
    // taken by another profile fails here without evicting token cache
    // entries. The in-transaction re-check below still guards races.
    let name_taken = minecraft_profile_repo::find_by_name(state.writer_db(), new_name)
        .await?
        .is_some_and(|existing| existing.id != profile.id);
    if name_taken {
        return Err(profile_name_taken_error());
    }
    let result = with_transaction_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| -> Result<_> {
            writer.ensure_in(txn, &[profile.user_id]).await?;
            effects.invalidate_profile_name(&profile.name);
            effects.invalidate_profile_name(new_name);
            // The name actually being replaced is read on the locked row: a
            // concurrent rename may have committed since the caller's snapshot.
            let locked = minecraft_profile_repo::lock_by_id(txn, profile.id)
                .await?
                .ok_or_else(|| {
                    AsterError::record_not_found(format!("minecraft profile '{}'", profile.uuid))
                })?;
            let now = state.clock().now(&locked)?;
            let locked = locked.into_row();
            if locked.name == new_name {
                return Ok(RenameMinecraftProfileResult {
                    old_name: locked.name.clone(),
                    profile: locked,
                    temporarily_invalidated_token_count: 0,
                });
            }
            effects.invalidate_profile_name(&locked.name);
            // Name-uniqueness is re-checked inside the rename transaction; the
            // unique index backstops a concurrent collision and keeps the
            // friendly name-taken error instead of a raw DB error.
            let existing = minecraft_profile_repo::find_by_name(txn, new_name).await?;
            if existing.is_some_and(|existing| existing.id != profile.id) {
                tracing::debug!(
                    profile_id = profile.id,
                    profile_uuid = %profile.uuid,
                    new_profile_name = new_name,
                    "minecraft profile rename rejected because name is taken"
                );
                return Err(profile_name_taken_error());
            }
            let updated = if let Some(limit) = max_renames {
                match minecraft_profile_repo::update_name_by_id_with_limit(
                    txn,
                    profile.id,
                    new_name,
                    Some(limit),
                    now,
                )
                .await?
                {
                    Some(updated) => updated,
                    None => {
                        return Err(AsterError::validation_error_code(
                            AsterErrorCode::MinecraftProfileRenameLimitExceeded,
                            "profile rename limit reached",
                        ));
                    }
                }
            } else {
                minecraft_profile_repo::update_name_by_id(txn, profile.id, new_name, now)
                    .await?
                    .ok_or_else(|| {
                        AsterError::record_not_found(format!(
                            "minecraft profile '{}'",
                            profile.uuid
                        ))
                    })?
            };
            let temporarily_invalidated_token_count =
                yggdrasil_session_repo::temporarily_invalidate_for_profile(txn, profile.id, now)
                    .await?;
            Ok(RenameMinecraftProfileResult {
                profile: updated,
                old_name: locked.name,
                temporarily_invalidated_token_count,
            })
        },
    )
    .await;
    match result {
        Ok(result) => Ok(result),
        Err(error) => {
            Err(map_profile_name_conflict(state, error, new_name, Some(profile.id)).await)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ResourceWriter, rename_profile};
    use crate::db::repository::minecraft_profile_repo;
    use aster_yggdrasil_model::types::{user::UserRole, yggdrasil::MinecraftTextureModel};

    #[tokio::test]
    async fn rename_reports_the_name_it_actually_replaced() {
        let now = crate::runtime::clock::system_clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .expect("the system clock should read");
        let state = crate::runtime::test_support::setup_state().await;
        let user = crate::runtime::test_support::create_account(
            &state,
            "renamer",
            "renamer@example.test",
            UserRole::User,
        )
        .await;
        let snapshot = minecraft_profile_repo::create(
            state.writer_db(),
            user.id(),
            "33333333333333333333333333333333",
            "NameA",
            MinecraftTextureModel::Default,
            "skin,cape",
            now,
        )
        .await
        .unwrap();
        // A concurrent rename commits after the caller read `snapshot`.
        rename_profile(&state, ResourceWriter::Owner, snapshot.clone(), "NameB")
            .await
            .unwrap();

        let renamed = rename_profile(&state, ResourceWriter::Owner, snapshot.clone(), "NameC")
            .await
            .unwrap();
        assert_eq!(renamed.old_name, "NameB");
        assert_eq!(renamed.profile.name, "NameC");

        // Renaming to the current name is a no-op even from a stale snapshot.
        let unchanged = rename_profile(&state, ResourceWriter::Owner, snapshot, "NameC")
            .await
            .unwrap();
        assert_eq!(unchanged.old_name, "NameC");
        assert_eq!(unchanged.temporarily_invalidated_token_count, 0);
    }
}

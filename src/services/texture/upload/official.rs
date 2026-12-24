//! Official Mojang texture download and profile synchronization helpers.

use std::path::PathBuf;

use aster_yggdrasil_model::entities::minecraft_profile;
use aster_yggdrasil_model::types::yggdrasil::{
    MinecraftTextureModel, MinecraftTextureSource, MinecraftTextureType,
};
use futures::StreamExt;
use reqwest::Url;
use tokio::io::AsyncWriteExt;

use crate::db::repository::minecraft_profile_texture_repo;
use crate::errors::AsterError;
use crate::runtime::{
    CacheRuntimeState, DatabaseRuntimeState, RuntimeConfigRuntimeState, TextureStorageRuntimeState,
};
use crate::services::texture::asset::deletion;
use crate::services::texture::shared::PNG_CONTENT_TYPE;
use crate::services::texture::{
    TEXTURE_TRANSACTIONS, TextureError, TextureErrorKind, invalidate_profile_texture_caches,
    invalidate_texture_hash_caches,
};
use crate::utils::OUTBOUND_HTTP_USER_AGENT;

use super::{StoreTextureAssetInput, store_or_reuse_wardrobe_texture};

const OFFICIAL_TEXTURE_DOWNLOAD_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfficialTextureBindingMode {
    PreserveLocal,
    ReplaceCurrent,
}

fn official_texture_display_name(texture_type: MinecraftTextureType) -> &'static str {
    match texture_type {
        MinecraftTextureType::Skin => "Official Minecraft Skin",
        MinecraftTextureType::Cape => "Official Minecraft Cape",
    }
}

/// Downloads and imports an official Mojang texture (`textures.minecraft.net`)
/// into the user's wardrobe and binds it to `profile` unless a local override
/// is currently equipped.
pub async fn import_official_texture_to_profile<S>(
    state: &S,
    profile: &minecraft_profile::Model,
    texture_type: MinecraftTextureType,
    texture_model: MinecraftTextureModel,
    source_url: &str,
) -> std::result::Result<(), TextureError>
where
    S: CacheRuntimeState
        + DatabaseRuntimeState
        + RuntimeConfigRuntimeState
        + TextureStorageRuntimeState,
{
    import_official_texture_to_profile_with_mode(
        state,
        profile,
        texture_type,
        texture_model,
        source_url,
        OfficialTextureBindingMode::PreserveLocal,
    )
    .await
}

/// Downloads and imports an official Mojang texture (`textures.minecraft.net`)
/// and forcibly equips it on `profile`, replacing any local override.
pub async fn apply_official_texture_to_profile<S>(
    state: &S,
    profile: &minecraft_profile::Model,
    texture_type: MinecraftTextureType,
    texture_model: MinecraftTextureModel,
    source_url: &str,
) -> std::result::Result<(), TextureError>
where
    S: CacheRuntimeState
        + DatabaseRuntimeState
        + RuntimeConfigRuntimeState
        + TextureStorageRuntimeState,
{
    import_official_texture_to_profile_with_mode(
        state,
        profile,
        texture_type,
        texture_model,
        source_url,
        OfficialTextureBindingMode::ReplaceCurrent,
    )
    .await
}

async fn import_official_texture_to_profile_with_mode<S>(
    state: &S,
    profile: &minecraft_profile::Model,
    texture_type: MinecraftTextureType,
    texture_model: MinecraftTextureModel,
    source_url: &str,
    binding_mode: OfficialTextureBindingMode,
) -> std::result::Result<(), TextureError>
where
    S: CacheRuntimeState
        + DatabaseRuntimeState
        + RuntimeConfigRuntimeState
        + TextureStorageRuntimeState,
{
    let policy = state.runtime_config().yggdrasil();
    let source_path =
        download_official_texture_to_temp_file(source_url, policy.max_texture_upload_bytes).await?;
    let result = async {
        let wardrobe_texture = store_or_reuse_wardrobe_texture(
            state,
            StoreTextureAssetInput {
                user_id: profile.user_id,
                texture_type,
                source: MinecraftTextureSource::Mojang,
                texture_model,
                source_path: source_path.clone(),
                display_name: Some(official_texture_display_name(texture_type)),
                cleanup_reason: "official texture import failure",
            },
        )
        .await?;
        let previous = minecraft_profile_texture_repo::find_by_profile_and_type(
            state.reader_db(),
            profile.id,
            texture_type,
        )
        .await
        .map_err(TextureError::from)?;
        let should_bind = binding_mode == OfficialTextureBindingMode::ReplaceCurrent
            || previous.as_ref().is_none_or(|previous| {
                previous.texture.source == MinecraftTextureSource::Mojang
                    && previous.texture.texture_type == texture_type
            });
        if !should_bind {
            invalidate_texture_hash_caches(state, &wardrobe_texture.hash).await;
            return Ok(());
        }

        let texture = minecraft_profile_texture_repo::upsert_for_profile(
            state.writer_db(),
            minecraft_profile_texture_repo::UpsertMinecraftProfileTexture {
                profile_id: profile.id,
                texture_id: wardrobe_texture.id,
                texture_type,
            },
            state
                .clock()
                .now_unlocked(TEXTURE_TRANSACTIONS)
                .map_err(AsterError::from)?,
        )
        .await;
        let texture = match texture {
            Ok(texture) => texture,
            Err(error) => {
                if let Err(cleanup_error) = deletion::delete_asset(
                    state,
                    wardrobe_texture.id,
                    deletion::AssetDeletionGuard::Unreferenced,
                    "official texture bind failure",
                )
                .await
                {
                    tracing::warn!(
                        ?cleanup_error,
                        "unreferenced official texture cleanup failed"
                    );
                }
                return Err(TextureError::from(error));
            }
        };

        if let Some(previous) = previous.as_ref()
            && previous.texture.id != texture.texture.id
            && let Err(cleanup_error) = deletion::delete_asset(
                state,
                previous.texture.id,
                deletion::AssetDeletionGuard::Unreferenced,
                "official texture sync",
            )
            .await
        {
            tracing::warn!(?cleanup_error, "unreferenced texture cleanup failed");
        }
        invalidate_profile_texture_caches(state, profile.id).await;
        invalidate_texture_hash_caches(state, &texture.texture.hash).await;
        if let Some(previous) = previous.as_ref() {
            invalidate_texture_hash_caches(state, &previous.texture.hash).await;
        }
        Ok(())
    }
    .await;
    aster_forge_utils::fs::cleanup_temp_file(&source_path).await;
    result
}

async fn download_official_texture_to_temp_file(
    source_url: &str,
    max_texture_bytes: u64,
) -> std::result::Result<PathBuf, TextureError> {
    let url = parse_official_texture_url(source_url)?;
    let temp_path = std::env::temp_dir().join(format!(
        "asteryggdrasil-official-texture-{}.png",
        uuid::Uuid::new_v4().simple()
    ));
    let result = async {
        let http_client = reqwest::Client::builder()
            .user_agent(OUTBOUND_HTTP_USER_AGENT)
            .timeout(std::time::Duration::from_secs(
                OFFICIAL_TEXTURE_DOWNLOAD_TIMEOUT_SECS,
            ))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                TextureError::with_detail(
                    TextureErrorKind::Storage,
                    format!("Failed to build official texture HTTP client: {error}"),
                )
            })?;
        let response = http_client
            .get(url)
            .header("Accept", PNG_CONTENT_TYPE)
            .send()
            .await
            .map_err(|error| {
                TextureError::with_detail(
                    TextureErrorKind::Storage,
                    format!("Failed to download official texture: {error}"),
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(TextureError::with_detail(
                TextureErrorKind::Storage,
                format!("Official texture download returned {status}"),
            ));
        }
        if let Some(content_length) = response.content_length()
            && content_length > max_texture_bytes
        {
            return Err(TextureError::with_detail(
                TextureErrorKind::InvalidDimensions,
                format!("Official texture exceeds {max_texture_bytes} bytes."),
            ));
        }

        let mut file = tokio::fs::File::create(&temp_path).await.map_err(|error| {
            TextureError::with_detail(
                TextureErrorKind::Storage,
                format!("Failed to create official texture temp file: {error}"),
            )
        })?;
        let mut written: u64 = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                TextureError::with_detail(
                    TextureErrorKind::Storage,
                    format!("Failed to read official texture response: {error}"),
                )
            })?;
            let chunk_len =
                aster_forge_utils::numbers::usize_to_u64(chunk.len(), "official texture chunk")
                    .map_err(AsterError::from)
                    .map_err(TextureError::from)?;
            written = written.checked_add(chunk_len).ok_or_else(|| {
                TextureError::with_detail(
                    TextureErrorKind::InvalidDimensions,
                    "Official texture is too large.",
                )
            })?;
            if written > max_texture_bytes {
                return Err(TextureError::with_detail(
                    TextureErrorKind::InvalidDimensions,
                    format!("Official texture exceeds {max_texture_bytes} bytes."),
                ));
            }
            file.write_all(&chunk).await.map_err(|error| {
                TextureError::with_detail(
                    TextureErrorKind::Storage,
                    format!("Failed to write official texture temp file: {error}"),
                )
            })?;
        }
        file.flush().await.map_err(|error| {
            TextureError::with_detail(
                TextureErrorKind::Storage,
                format!("Failed to flush official texture temp file: {error}"),
            )
        })?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        aster_forge_utils::fs::cleanup_temp_file(&temp_path).await;
        return Err(error);
    }
    Ok(temp_path)
}

fn parse_official_texture_url(source_url: &str) -> std::result::Result<Url, TextureError> {
    let mut url = Url::parse(source_url).map_err(|error| {
        TextureError::with_detail(
            TextureErrorKind::InvalidContentType,
            format!("Invalid official texture URL: {error}"),
        )
    })?;
    let is_official_host = url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("textures.minecraft.net"));
    if !matches!(url.scheme(), "http" | "https") || !is_official_host {
        return Err(TextureError::with_detail(
            TextureErrorKind::InvalidContentType,
            "Official texture URL must use textures.minecraft.net.",
        ));
    }
    if url.scheme() == "http" {
        url.set_scheme("https").map_err(|()| {
            TextureError::with_detail(
                TextureErrorKind::InvalidContentType,
                "Invalid official texture URL scheme.",
            )
        })?;
    }
    Ok(url)
}

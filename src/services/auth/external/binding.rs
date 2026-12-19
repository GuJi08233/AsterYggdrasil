//! Microsoft official Minecraft account binding (authorization code flow & device code flow).

use chrono::{Duration, Utc};
use reqwest::Url;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::{Alias, Expr, Query};
use sea_orm::{ConnectionTrait, ExprTrait as _};
use serde::{Deserialize, Serialize};

use crate::api::error_code::AsterErrorCode;
use crate::db::repository::{
    account_profile_repo, external_auth_binding_flow_repo, external_auth_provider_repo,
    minecraft_profile_repo,
};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::utils::OUTBOUND_HTTP_USER_AGENT;
use aster_forge_db::clock::WaitBound;
use aster_forge_external_auth::provider::default_registry;
use aster_forge_external_auth::provider::microsoft::normalize_microsoft_tenant_input;
use aster_forge_utils::numbers::u64_to_i64;
use aster_yggdrasil_model::entities::{
    external_auth_binding_flow, external_auth_provider, minecraft_profile,
};
use aster_yggdrasil_model::types::external_auth::ExternalAuthProviderKind;
use aster_yggdrasil_model::types::user::UserRole;
use aster_yggdrasil_model::types::yggdrasil::{
    MinecraftProfileSource, MinecraftTextureModel, MinecraftTextureType,
};

use super::normalize::{
    binding_callback_redirect_uri, normalize_key, normalize_return_path, state_hash,
};
use super::provider_config::{driver_config, stored_product_options};
use super::{
    ExternalAuthCallbackQuery, ExternalAuthStartLoginResponse, FLOW_TTL_SECS,
    MICROSOFT_PROVIDER_PUBLIC_KEY, MINECRAFT_IDENTITY_NAMESPACE,
};

const MICROSOFT_LOGIN_BASE: &str = "https://login.microsoftonline.com";
const LIVE_TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
const DEVICE_CODE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const DEVICE_TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";

const MICROSOFT_MINECRAFT_SCOPES: &str = "XboxLive.signin offline_access";
const XBOX_LIVE_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTHORIZE_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MINECRAFT_LOGIN_WITH_XBOX_URL: &str =
    "https://api.minecraftservices.com/authentication/login_with_xbox";
const MINECRAFT_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const BINDING_HTTP_TIMEOUT_SECS: u64 = 10;
const ERROR_RESPONSE_LOG_BODY_CHARS: usize = 2048;

/// Outcome of completing a Microsoft Minecraft account binding flow.
pub struct ExternalAuthMinecraftBindingCallbackResult {
    /// Local account ID that initiated the binding.
    pub user_id: i64,
    /// Provider row ID used for the binding.
    pub provider_id: i64,
    /// Linked external identity row ID.
    pub identity_id: i64,
    /// Official Minecraft profile created or matched for this account.
    pub profile: minecraft_profile::Model,
    /// True when the external identity link was newly created.
    pub identity_linked: bool,
    /// True when the Minecraft profile row was newly created.
    pub profile_created: bool,
    /// Normalized in-app path to redirect the browser back to.
    pub return_path: String,
}

#[derive(Debug, Clone)]
struct MicrosoftMinecraftAccount {
    uuid: String,
    name: String,
    official_textures: OfficialMinecraftTextures,
}

#[derive(Debug, Clone, Default)]
struct OfficialMinecraftTextures {
    skin: Option<OfficialMinecraftTexture>,
    cape: Option<OfficialMinecraftTexture>,
}

#[derive(Debug, Clone)]
struct OfficialMinecraftTexture {
    url: String,
    texture_model: MinecraftTextureModel,
}

struct MicrosoftOAuthEndpoints {
    token_url: String,
}

struct MinecraftServicesEndpoints {
    xbox_live_auth_url: String,
    xsts_authorize_url: String,
    minecraft_login_with_xbox_url: String,
    minecraft_profile_url: String,
}

/// Starts a Microsoft official Minecraft account binding flow for `user_id`.
///
/// Uses the OAuth2 authorization code flow when the provider has a configured
/// client secret, or the Microsoft public-client device code flow otherwise.
pub async fn start_minecraft_binding(
    state: &impl SharedRuntimeState,
    req: &actix_web::HttpRequest,
    user_id: i64,
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
    return_path: Option<&str>,
) -> Result<ExternalAuthStartLoginResponse> {
    ensure_minecraft_binding_provider_kind(provider_kind)?;
    let provider = find_minecraft_binding_provider(state, provider_kind, provider_key).await?;
    ensure_provider_enabled(&provider)?;

    if provider.sealed_client_secret.is_some() {
        start_authorization_code_binding_flow(state, req, user_id, &provider, return_path).await
    } else {
        start_device_code_flow(state, user_id, &provider, return_path).await
    }
}

fn public_provider_key(kind: ExternalAuthProviderKind, stored_key: &str) -> &str {
    if kind == ExternalAuthProviderKind::Microsoft {
        MICROSOFT_PROVIDER_PUBLIC_KEY
    } else {
        stored_key
    }
}

fn provider_key_matches(
    kind: ExternalAuthProviderKind,
    stored_key: &str,
    requested_key: &str,
) -> bool {
    if stored_key.eq_ignore_ascii_case(requested_key) {
        return true;
    }
    kind == ExternalAuthProviderKind::Microsoft
        && requested_key.eq_ignore_ascii_case(MICROSOFT_PROVIDER_PUBLIC_KEY)
}

async fn find_minecraft_binding_provider(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
    provider_key: &str,
) -> Result<external_auth_provider::Model> {
    let provider_key = normalize_key(provider_key)?;
    if let Some(provider) = external_auth_provider_repo::find_by_kind_key(
        state.writer_db(),
        provider_kind,
        &provider_key,
    )
    .await?
    {
        return Ok(provider);
    }

    if provider_kind == ExternalAuthProviderKind::Microsoft
        && provider_key == MICROSOFT_PROVIDER_PUBLIC_KEY
    {
        let providers =
            external_auth_provider_repo::find_enabled_by_kind(state.writer_db(), provider_kind)
                .await?;
        let mut providers = providers.into_iter();
        return match (providers.next(), providers.next()) {
            (Some(provider), None) => Ok(provider),
            (None, _) => Err(AsterError::record_not_found(format!(
                "external auth provider '{}:{provider_key}'",
                provider_kind.as_str()
            ))),
            _ => Err(AsterError::validation_error_code(
                AsterErrorCode::ExternalAuthProviderMisconfigured,
                "multiple enabled Microsoft providers are configured; keep only one enabled Microsoft provider for the fixed callback URL",
            )),
        };
    }

    Err(AsterError::record_not_found(format!(
        "external auth provider '{}:{provider_key}'",
        provider_kind.as_str()
    )))
}

async fn start_authorization_code_binding_flow(
    state: &impl SharedRuntimeState,
    req: &actix_web::HttpRequest,
    user_id: i64,
    provider: &external_auth_provider::Model,
    return_path: Option<&str>,
) -> Result<ExternalAuthStartLoginResponse> {
    let return_path = normalize_return_path(return_path)?;
    let redirect_provider_key = public_provider_key(provider.provider_kind, &provider.key);
    let redirect_uri =
        binding_callback_redirect_uri(state, req, provider.provider_kind, redirect_provider_key)?;
    let mut provider_config = driver_config(state.config(), provider)?;
    provider_config.scopes = MICROSOFT_MINECRAFT_SCOPES.to_string();
    let auth_start = default_registry()
        .get_driver(provider.provider_kind.into())?
        .start_authorization(&provider_config, &redirect_uri)
        .await?;

    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(AsterError::from)?;
    let ttl = u64_to_i64(FLOW_TTL_SECS, "external auth binding flow ttl")?;
    let expires_at = now
        .checked_add_signed(Duration::seconds(ttl))
        .ok_or_else(|| AsterError::internal_error("external auth binding flow expiry overflow"))?;
    let flow = external_auth_binding_flow::ActiveModel {
        user_id: Set(user_id),
        provider_id: Set(provider.id),
        state_hash: Set(state_hash(&auth_start.state)),
        nonce: Set(auth_start.nonce),
        pkce_verifier: Set(auth_start.pkce_verifier),
        redirect_uri: Set(redirect_uri),
        return_path: Set(Some(return_path)),
        created_at: Set(now),
        expires_at: Set(expires_at),
        consumed_at: Set(None),
        ..Default::default()
    };
    external_auth_binding_flow_repo::create(state.writer_db(), flow).await?;

    Ok(ExternalAuthStartLoginResponse {
        authorization_url: auth_start.authorization_url,
        device_code: None,
        user_code: None,
        verification_uri: None,
        expires_in: None,
        interval: None,
    })
}

async fn start_device_code_flow(
    state: &impl SharedRuntimeState,
    user_id: i64,
    provider: &external_auth_provider::Model,
    return_path: Option<&str>,
) -> Result<ExternalAuthStartLoginResponse> {
    let return_path = normalize_return_path(return_path)?;
    let http_client = reqwest::Client::builder()
        .user_agent(OUTBOUND_HTTP_USER_AGENT)
        .timeout(std::time::Duration::from_secs(BINDING_HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|error| AsterError::internal_error(format!("build HTTP client: {error}")))?;
    let device_code_url = microsoft_device_code_url(provider)?;

    let response = http_client
        .post(device_code_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_urlencoded_body(&[
            ("client_id", provider.client_id.clone()),
            ("scope", MICROSOFT_MINECRAFT_SCOPES.to_string()),
        ]))
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!("Device code request failed: {error}"))
        })?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if !status.is_success() {
        tracing::warn!(status = %status, body = %body, "Device code request failed");
        return Err(AsterError::auth_invalid_credentials(
            "Device code request failed",
        ));
    }

    let device_code_response: serde_json::Value = serde_json::from_str(&body).map_err(|error| {
        AsterError::auth_invalid_credentials(format!("Device code response parse failed: {error}"))
    })?;

    let device_code = device_code_response
        .get("device_code")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AsterError::auth_invalid_credentials("Missing device_code in response"))?;
    let user_code = device_code_response
        .get("user_code")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AsterError::auth_invalid_credentials("Missing user_code in response"))?;
    let verification_uri = device_code_response
        .get("verification_uri")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AsterError::auth_invalid_credentials("Missing verification_uri in response")
        })?;
    let expires_in = device_code_response
        .get("expires_in")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(900);
    let interval = device_code_response
        .get("interval")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(5);

    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(AsterError::from)?;
    let ttl_secs = expires_in.clamp(1, 900);
    let ttl = u64_to_i64(ttl_secs, "external auth device code flow ttl")?;
    let expires_at = now
        .checked_add_signed(Duration::seconds(ttl))
        .ok_or_else(|| AsterError::internal_error("device code flow expiry overflow"))?;
    let flow = external_auth_binding_flow::ActiveModel {
        user_id: Set(user_id),
        provider_id: Set(provider.id),
        state_hash: Set(state_hash(device_code)),
        nonce: Set(None),
        pkce_verifier: Set(None),
        redirect_uri: Set(verification_uri.to_string()),
        return_path: Set(Some(return_path)),
        created_at: Set(now),
        expires_at: Set(expires_at),
        consumed_at: Set(None),
        ..Default::default()
    };
    external_auth_binding_flow_repo::create(state.writer_db(), flow).await?;

    Ok(ExternalAuthStartLoginResponse {
        authorization_url: verification_uri.to_string(),
        device_code: Some(device_code.to_string()),
        user_code: Some(user_code.to_string()),
        verification_uri: Some(verification_uri.to_string()),
        expires_in: Some(expires_in),
        interval: Some(interval),
    })
}

/// Completes the OAuth2 authorization code callback for Microsoft Minecraft account binding.
pub async fn finish_minecraft_binding_callback(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
    provider_key: Option<&str>,
    query: &ExternalAuthCallbackQuery,
) -> Result<ExternalAuthMinecraftBindingCallbackResult> {
    ensure_minecraft_binding_provider_kind(provider_kind)?;
    if let Some(error) = query.error.as_deref() {
        let description = query
            .error_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(error);
        return Err(AsterError::auth_invalid_credentials(format!(
            "external auth provider returned error: {description}"
        )));
    }
    let code = query.code.as_deref().ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth binding callback missing code")
    })?;
    let state_value = query.state.as_deref().ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth binding callback missing state")
    })?;

    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(AsterError::from)?;
    let flow = external_auth_binding_flow_repo::consume_by_state_hash(
        state.writer_db(),
        &state_hash(state_value),
        now,
    )
    .await?
    .ok_or_else(|| {
        AsterError::auth_invalid_credentials("external auth binding state is invalid or expired")
    })?;
    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), flow.provider_id).await?;
    if provider.provider_kind != provider_kind {
        return Err(AsterError::auth_invalid_credentials(
            "external auth binding callback provider kind does not match flow",
        ));
    }
    if let Some(provider_key) = provider_key {
        let expected_key = normalize_key(provider_key)?;
        if !provider_key_matches(provider.provider_kind, &provider.key, &expected_key) {
            return Err(AsterError::auth_invalid_credentials(
                "external auth binding callback provider does not match flow",
            ));
        }
    }
    ensure_provider_enabled(&provider)?;

    let account = exchange_microsoft_minecraft_account(
        state,
        &provider,
        code,
        &flow.redirect_uri,
        flow.pkce_verifier.as_deref(),
    )
    .await?;
    let applied = apply_minecraft_binding(
        state,
        &provider,
        flow.user_id,
        user_role_for_binding(state, flow.user_id).await?,
        &account,
    )
    .await?;
    sync_official_minecraft_textures(state, &applied.profile, &account).await;

    Ok(ExternalAuthMinecraftBindingCallbackResult {
        user_id: flow.user_id,
        provider_id: provider.id,
        identity_id: applied.identity_id,
        profile: applied.profile,
        identity_linked: applied.identity_linked,
        profile_created: applied.profile_created,
        return_path: flow
            .return_path
            .unwrap_or_else(|| crate::config::frontend::app_path("/account")),
    })
}

/// Polls the status of a Microsoft device code binding flow; returns `Ok(None)`
/// while authorization is still pending, or `Ok(Some(...))` once bound.
pub async fn check_device_code_status(
    state: &impl SharedRuntimeState,
    user_id: i64,
    device_code: &str,
) -> Result<Option<ExternalAuthMinecraftBindingCallbackResult>> {
    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(AsterError::from)?;
    let Some(flow) = external_auth_binding_flow_repo::find_active_by_state_hash(
        state.writer_db(),
        &state_hash(device_code),
        now,
    )
    .await?
    else {
        return Ok(None);
    };

    if flow.user_id != user_id {
        return Err(AsterError::auth_forbidden_code(
            AsterErrorCode::ExternalAuthIdentityConflict,
            "Device code flow does not belong to this user",
        ));
    }

    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), flow.provider_id).await?;
    ensure_provider_enabled(&provider)?;

    let http_client = reqwest::Client::builder()
        .user_agent(OUTBOUND_HTTP_USER_AGENT)
        .timeout(std::time::Duration::from_secs(BINDING_HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|error| AsterError::internal_error(format!("build HTTP client: {error}")))?;

    let token_url = microsoft_device_token_url(&provider)?;
    let token_status =
        poll_device_code_token(&http_client, &token_url, &provider.client_id, device_code).await?;
    let access_token = match token_status {
        DeviceCodeTokenStatus::Pending | DeviceCodeTokenStatus::SlowDown => return Ok(None),
        DeviceCodeTokenStatus::Expired => {
            let consumed_at = state
                .clock()
                .now_unlocked(WaitBound::NoLock)
                .map_err(AsterError::from)?;
            let _ = external_auth_binding_flow_repo::consume_by_id(
                state.writer_db(),
                flow.id,
                consumed_at,
            )
            .await?;
            return Err(AsterError::auth_invalid_credentials(
                "Microsoft device code has expired",
            ));
        }
        DeviceCodeTokenStatus::Authorized { access_token } => access_token,
    };

    let consumed_at = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(AsterError::from)?;
    if !external_auth_binding_flow_repo::consume_by_id(state.writer_db(), flow.id, consumed_at)
        .await?
    {
        return Ok(None);
    }

    let account =
        exchange_microsoft_minecraft_account_with_token(&http_client, &provider, &access_token)
            .await?;
    let applied = apply_minecraft_binding(
        state,
        &provider,
        flow.user_id,
        user_role_for_binding(state, flow.user_id).await?,
        &account,
    )
    .await?;
    sync_official_minecraft_textures(state, &applied.profile, &account).await;

    Ok(Some(ExternalAuthMinecraftBindingCallbackResult {
        user_id: flow.user_id,
        provider_id: provider.id,
        identity_id: applied.identity_id,
        profile: applied.profile,
        identity_linked: applied.identity_linked,
        profile_created: applied.profile_created,
        return_path: flow
            .return_path
            .unwrap_or_else(|| crate::config::frontend::app_path("/account")),
    }))
}

enum DeviceCodeTokenStatus {
    Authorized { access_token: String },
    Pending,
    SlowDown,
    Expired,
}

#[derive(Deserialize)]
struct DeviceCodeTokenResponse {
    access_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn poll_device_code_token(
    http_client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DeviceCodeTokenStatus> {
    let response = http_client
        .post(token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_urlencoded_body(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code".to_string(),
            ),
            ("device_code", device_code.to_string()),
            ("client_id", client_id.to_string()),
        ]))
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!(
                "Device code token request failed: {error}"
            ))
        })?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let token_response: DeviceCodeTokenResponse = serde_json::from_str(&body).map_err(|error| {
        AsterError::auth_invalid_credentials(format!("Token response parse failed: {error}"))
    })?;

    if let Some(error) = token_response.error.as_deref() {
        return match error {
            "authorization_pending" => Ok(DeviceCodeTokenStatus::Pending),
            "slow_down" => Ok(DeviceCodeTokenStatus::SlowDown),
            "expired_token" => Ok(DeviceCodeTokenStatus::Expired),
            _ => {
                let description = token_response
                    .error_description
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(error);
                tracing::warn!(
                    status = %status,
                    error,
                    error_description = %description,
                    "Device code token request returned error"
                );
                Err(AsterError::auth_invalid_credentials(format!(
                    "Microsoft device code token request failed: {description}"
                )))
            }
        };
    }

    if !status.is_success() {
        tracing::warn!(status = %status, body = %body, "Device code token request failed");
        return Err(AsterError::auth_invalid_credentials(
            "Device code token request failed",
        ));
    }

    let access_token = token_response
        .access_token
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AsterError::auth_invalid_credentials("Missing access_token in response"))?;
    Ok(DeviceCodeTokenStatus::Authorized { access_token })
}

async fn exchange_microsoft_minecraft_account_with_token(
    http_client: &reqwest::Client,
    provider: &external_auth_provider::Model,
    access_token: &str,
) -> Result<MicrosoftMinecraftAccount> {
    let endpoints = microsoft_oauth_endpoints(provider)?;
    let minecraft_endpoints = minecraft_services_endpoints(&endpoints.token_url)?;

    let xbox_live = authenticate_xbox_live(
        http_client,
        &minecraft_endpoints.xbox_live_auth_url,
        access_token,
    )
    .await?;
    let xsts = authorize_xsts(
        http_client,
        &minecraft_endpoints.xsts_authorize_url,
        &xbox_live.token,
    )
    .await?;
    let minecraft_token = login_minecraft_with_xbox(
        http_client,
        &minecraft_endpoints.minecraft_login_with_xbox_url,
        &xsts.user_hash,
        &xsts.token,
    )
    .await?;
    let profile = fetch_minecraft_profile(
        http_client,
        &minecraft_endpoints.minecraft_profile_url,
        &minecraft_token.access_token,
    )
    .await?;
    let official_textures = profile.official_textures();

    Ok(MicrosoftMinecraftAccount {
        uuid: normalize_minecraft_uuid(&profile.id)?,
        name: profile.name,
        official_textures,
    })
}

fn ensure_minecraft_binding_provider_kind(provider_kind: ExternalAuthProviderKind) -> Result<()> {
    if provider_kind == ExternalAuthProviderKind::Microsoft {
        return Ok(());
    }
    Err(AsterError::validation_error_code(
        AsterErrorCode::ExternalAuthProviderMisconfigured,
        "Minecraft account binding requires a Microsoft external auth provider",
    ))
}

fn ensure_provider_enabled(provider: &external_auth_provider::Model) -> Result<()> {
    if provider.enabled {
        return Ok(());
    }
    Err(AsterError::auth_forbidden_code(
        AsterErrorCode::ExternalAuthProviderDisabled,
        "external auth provider is disabled",
    ))
}

fn microsoft_oauth_endpoints(
    provider: &external_auth_provider::Model,
) -> Result<MicrosoftOAuthEndpoints> {
    let has_manual_authorization_url = provider
        .authorization_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let has_manual_token_url = provider
        .token_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if has_manual_authorization_url || has_manual_token_url {
        let token_url = provider
            .token_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(LIVE_TOKEN_URL);
        return Ok(MicrosoftOAuthEndpoints {
            token_url: token_url.to_string(),
        });
    }

    let options = stored_product_options(provider)?;
    let use_legacy = options
        .microsoft
        .as_ref()
        .and_then(|m| m.legacy)
        .unwrap_or(false);
    if use_legacy {
        return Ok(MicrosoftOAuthEndpoints {
            token_url: LIVE_TOKEN_URL.to_string(),
        });
    }

    let token_url = microsoft_oauth_endpoint_from_provider(provider, "token")?;
    parse_http_url(&token_url, "Microsoft token_url")?;
    Ok(MicrosoftOAuthEndpoints { token_url })
}

fn microsoft_device_code_url(provider: &external_auth_provider::Model) -> Result<String> {
    let endpoints = microsoft_oauth_endpoints(provider)?;
    let token_url = parse_http_url(&endpoints.token_url, "Microsoft token_url")?;
    if token_url.host_str().is_some_and(is_loopback_host) {
        return Ok(format!("{}/devicecode", url_origin(&token_url)));
    }
    Ok(DEVICE_CODE_URL.to_string())
}

fn microsoft_device_token_url(provider: &external_auth_provider::Model) -> Result<String> {
    let endpoints = microsoft_oauth_endpoints(provider)?;
    let token_url = parse_http_url(&endpoints.token_url, "Microsoft token_url")?;
    if token_url.host_str().is_some_and(is_loopback_host) {
        return Ok(endpoints.token_url);
    }
    Ok(DEVICE_TOKEN_URL.to_string())
}

fn microsoft_oauth_endpoint_from_provider(
    provider: &external_auth_provider::Model,
    endpoint: &str,
) -> Result<String> {
    let tenant = microsoft_provider_tenant(provider)?;
    Ok(format!(
        "{MICROSOFT_LOGIN_BASE}/{tenant}/oauth2/v2.0/{endpoint}"
    ))
}

fn microsoft_provider_tenant(provider: &external_auth_provider::Model) -> Result<String> {
    let options = stored_product_options(provider)?;
    if let Some(options) = options.microsoft.as_ref() {
        return Ok(normalize_microsoft_tenant_input(Some(
            options.tenant.clone(),
        ))?);
    }
    if let Some(issuer_url) = provider
        .issuer_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && let Ok(url) = Url::parse(issuer_url)
        && let Some(tenant) = tenant_from_issuer_url(&url)
    {
        return Ok(normalize_microsoft_tenant_input(Some(tenant))?);
    }
    Ok(normalize_microsoft_tenant_input(None)?)
}

fn tenant_from_issuer_url(url: &Url) -> Option<String> {
    let segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.len() == 2
        && segments
            .get(1)
            .is_some_and(|segment| segment.eq_ignore_ascii_case("v2.0"))
        && let Some(first) = segments.first()
        && !first.is_empty()
    {
        return Some((*first).to_string());
    }
    None
}

async fn exchange_microsoft_minecraft_account(
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: Option<&str>,
) -> Result<MicrosoftMinecraftAccount> {
    let pkce_verifier = pkce_verifier.ok_or_else(|| {
        AsterError::internal_error("stored Microsoft binding PKCE verifier is missing")
    })?;
    let http_client = reqwest::Client::builder()
        .user_agent(OUTBOUND_HTTP_USER_AGENT)
        .timeout(std::time::Duration::from_secs(BINDING_HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|error| AsterError::internal_error(format!("build HTTP client: {error}")))?;
    let endpoints = microsoft_oauth_endpoints(provider)?;
    let opened_secret = driver_config(state.config(), provider)?.client_secret;
    let microsoft_token = exchange_microsoft_code_for_token(
        &http_client,
        provider,
        opened_secret.as_deref(),
        &endpoints.token_url,
        code,
        redirect_uri,
        pkce_verifier,
    )
    .await?;
    exchange_microsoft_minecraft_account_with_token(
        &http_client,
        provider,
        &microsoft_token.access_token,
    )
    .await
}

#[derive(Deserialize)]
struct MicrosoftOAuthTokenResponse {
    access_token: String,
}

async fn exchange_microsoft_code_for_token(
    http_client: &reqwest::Client,
    provider: &external_auth_provider::Model,
    client_secret: Option<&str>,
    token_url: &str,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
) -> Result<MicrosoftOAuthTokenResponse> {
    let options = stored_product_options(provider)?;
    let use_legacy = options
        .microsoft
        .as_ref()
        .and_then(|m| m.legacy)
        .unwrap_or(false);

    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", provider.client_id.clone()),
        ("code", code.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("code_verifier", pkce_verifier.to_string()),
    ];
    if let Some(client_secret) = client_secret
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && !use_legacy
    {
        form.push(("client_secret", client_secret.to_string()));
    }
    let response = http_client
        .post(token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_urlencoded_body(&form))
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!(
                "Microsoft token exchange failed: {error}"
            ))
        })?;
    parse_json_response(response, "Microsoft token exchange").await
}

fn form_urlencoded_body(fields: &[(&str, String)]) -> String {
    fields
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding::encode(key),
                urlencoding::encode(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Serialize)]
struct XboxLiveAuthRequest {
    #[serde(rename = "Properties")]
    properties: XboxLiveAuthProperties,
    #[serde(rename = "RelyingParty")]
    relying_party: &'static str,
    #[serde(rename = "TokenType")]
    token_type: &'static str,
}

#[derive(Serialize)]
struct XboxLiveAuthProperties {
    #[serde(rename = "AuthMethod")]
    auth_method: &'static str,
    #[serde(rename = "SiteName")]
    site_name: &'static str,
    #[serde(rename = "RpsTicket")]
    rps_ticket: String,
}

#[derive(Serialize)]
struct XstsAuthorizeRequest<'a> {
    #[serde(rename = "Properties")]
    properties: XstsAuthorizeProperties<'a>,
    #[serde(rename = "RelyingParty")]
    relying_party: &'static str,
    #[serde(rename = "TokenType")]
    token_type: &'static str,
}

#[derive(Serialize)]
struct XstsAuthorizeProperties<'a> {
    #[serde(rename = "SandboxId")]
    sandbox_id: &'static str,
    #[serde(rename = "UserTokens")]
    user_tokens: Vec<&'a str>,
}

#[derive(Deserialize)]
struct XboxAuthResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XboxDisplayClaims,
}

#[derive(Deserialize)]
struct XboxDisplayClaims {
    #[serde(default)]
    xui: Vec<XboxUserClaim>,
}

#[derive(Deserialize)]
struct XboxUserClaim {
    uhs: Option<String>,
}

struct XboxToken {
    token: String,
    user_hash: String,
}

async fn authenticate_xbox_live(
    http_client: &reqwest::Client,
    url: &str,
    microsoft_access_token: &str,
) -> Result<XboxToken> {
    let request = XboxLiveAuthRequest {
        properties: XboxLiveAuthProperties {
            auth_method: "RPS",
            site_name: "user.auth.xboxlive.com",
            rps_ticket: format!("d={microsoft_access_token}"),
        },
        relying_party: "http://auth.xboxlive.com",
        token_type: "JWT",
    };
    let response = http_client
        .post(url)
        .header("Accept", "application/json")
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!(
                "Xbox Live authentication failed: {error}"
            ))
        })?;
    let response: XboxAuthResponse =
        parse_json_response(response, "Xbox Live authentication").await?;
    Ok(XboxToken {
        user_hash: xbox_user_hash(&response)?,
        token: response.token,
    })
}

async fn authorize_xsts(
    http_client: &reqwest::Client,
    url: &str,
    xbox_token: &str,
) -> Result<XboxToken> {
    let request = XstsAuthorizeRequest {
        properties: XstsAuthorizeProperties {
            sandbox_id: "RETAIL",
            user_tokens: vec![xbox_token],
        },
        relying_party: "rp://api.minecraftservices.com/",
        token_type: "JWT",
    };
    let response = http_client
        .post(url)
        .header("Accept", "application/json")
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!("XSTS authorization failed: {error}"))
        })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::BAD_REQUEST {
        tracing::warn!(status = %status, body = %body, "XSTS authorization returned error");
        if body.contains("2148916227") {
            return Err(AsterError::auth_invalid_credentials(
                "Xbox account is banned",
            ));
        } else if body.contains("2148916233") {
            return Err(AsterError::auth_invalid_credentials(
                "Xbox account not found, please register first",
            ));
        } else if body.contains("2148916235") {
            return Err(AsterError::auth_invalid_credentials(
                "Xbox service is not available in your region",
            ));
        } else if body.contains("2148916238") {
            return Err(AsterError::auth_invalid_credentials(
                "Xbox account age restriction, please update your birth date",
            ));
        }
        return Err(AsterError::auth_invalid_credentials(format!(
            "XSTS authorization failed: {body}"
        )));
    }

    if !status.is_success() {
        tracing::warn!(status = %status, body = %body, "XSTS authorization failed");
        return Err(AsterError::auth_invalid_credentials(
            "XSTS authorization failed",
        ));
    }

    let response: XboxAuthResponse = serde_json::from_str(&body).map_err(|error| {
        AsterError::auth_invalid_credentials(format!("XSTS response parse failed: {error}"))
    })?;
    Ok(XboxToken {
        user_hash: xbox_user_hash(&response)?,
        token: response.token,
    })
}

fn xbox_user_hash(response: &XboxAuthResponse) -> Result<String> {
    response
        .display_claims
        .xui
        .iter()
        .find_map(|claim| claim.uhs.as_deref())
        .map(str::to_string)
        .ok_or_else(|| AsterError::auth_invalid_credentials("Xbox response missing user hash"))
}

#[derive(Serialize)]
struct MinecraftLoginWithXboxRequest {
    #[serde(rename = "identityToken")]
    identity_token: String,
}

#[derive(Deserialize)]
struct MinecraftLoginResponse {
    access_token: String,
}

async fn login_minecraft_with_xbox(
    http_client: &reqwest::Client,
    url: &str,
    user_hash: &str,
    xsts_token: &str,
) -> Result<MinecraftLoginResponse> {
    let request = MinecraftLoginWithXboxRequest {
        identity_token: format!("XBL3.0 x={user_hash};{xsts_token}"),
    };
    let response = http_client
        .post(url)
        .header("Accept", "application/json")
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!(
                "Minecraft Services login failed: {error}"
            ))
        })?;
    parse_json_response(response, "Minecraft Services login").await
}

#[derive(Deserialize)]
struct MinecraftProfileResponse {
    id: String,
    name: String,
    #[serde(default)]
    skins: Vec<MinecraftProfileSkinResponse>,
    #[serde(default)]
    capes: Vec<MinecraftProfileCapeResponse>,
}

#[derive(Deserialize)]
struct MinecraftProfileSkinResponse {
    state: Option<String>,
    url: Option<String>,
    variant: Option<String>,
}

#[derive(Deserialize)]
struct MinecraftProfileCapeResponse {
    state: Option<String>,
    url: Option<String>,
}

impl MinecraftProfileResponse {
    fn official_textures(&self) -> OfficialMinecraftTextures {
        OfficialMinecraftTextures {
            skin: self
                .skins
                .iter()
                .find_map(MinecraftProfileSkinResponse::active_texture),
            cape: self
                .capes
                .iter()
                .find_map(MinecraftProfileCapeResponse::active_texture),
        }
    }
}

impl MinecraftProfileSkinResponse {
    fn active_texture(&self) -> Option<OfficialMinecraftTexture> {
        if !is_active_minecraft_profile_texture(self.state.as_deref()) {
            return None;
        }
        let url = self.url.as_deref()?.trim();
        if url.is_empty() {
            return None;
        }
        let texture_model = match self.variant.as_deref().map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("SLIM") => MinecraftTextureModel::Slim,
            _ => MinecraftTextureModel::Default,
        };
        Some(OfficialMinecraftTexture {
            url: url.to_string(),
            texture_model,
        })
    }
}

impl MinecraftProfileCapeResponse {
    fn active_texture(&self) -> Option<OfficialMinecraftTexture> {
        if !is_active_minecraft_profile_texture(self.state.as_deref()) {
            return None;
        }
        let url = self.url.as_deref()?.trim();
        if url.is_empty() {
            return None;
        }
        Some(OfficialMinecraftTexture {
            url: url.to_string(),
            texture_model: MinecraftTextureModel::Default,
        })
    }
}

fn is_active_minecraft_profile_texture(state: Option<&str>) -> bool {
    state
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("ACTIVE"))
}

async fn fetch_minecraft_profile(
    http_client: &reqwest::Client,
    url: &str,
    minecraft_access_token: &str,
) -> Result<MinecraftProfileResponse> {
    let response = http_client
        .get(url)
        .header("Accept", "application/json")
        .bearer_auth(minecraft_access_token)
        .send()
        .await
        .map_err(|error| {
            AsterError::auth_invalid_credentials(format!("Minecraft profile fetch failed: {error}"))
        })?;
    parse_json_response(response, "Minecraft profile fetch").await
}

async fn parse_json_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    context: &str,
) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let body = truncate_log_body(&body, ERROR_RESPONSE_LOG_BODY_CHARS);
        tracing::warn!(
            status = %status,
            context,
            response_body = %body,
            "Microsoft Minecraft binding HTTP step failed"
        );
        return Err(AsterError::auth_invalid_credentials(format!(
            "{context} returned non-success status"
        )));
    }
    response.json::<T>().await.map_err(|error| {
        AsterError::auth_invalid_credentials(format!("{context} response parse failed: {error}"))
    })
}

fn truncate_log_body(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_none() {
        return truncated;
    }
    format!("{truncated}...<truncated>")
}

fn minecraft_services_endpoints(token_url: &str) -> Result<MinecraftServicesEndpoints> {
    let token_url = parse_http_url(token_url, "Microsoft token_url")?;
    if token_url.host_str().is_some_and(is_loopback_host) {
        let origin = url_origin(&token_url);
        return Ok(MinecraftServicesEndpoints {
            xbox_live_auth_url: format!("{origin}/user/authenticate"),
            xsts_authorize_url: format!("{origin}/xsts/authorize"),
            minecraft_login_with_xbox_url: format!("{origin}/authentication/login_with_xbox"),
            minecraft_profile_url: format!("{origin}/minecraft/profile"),
        });
    }
    Ok(MinecraftServicesEndpoints {
        xbox_live_auth_url: XBOX_LIVE_AUTH_URL.to_string(),
        xsts_authorize_url: XSTS_AUTHORIZE_URL.to_string(),
        minecraft_login_with_xbox_url: MINECRAFT_LOGIN_WITH_XBOX_URL.to_string(),
        minecraft_profile_url: MINECRAFT_PROFILE_URL.to_string(),
    })
}

fn parse_http_url(value: &str, field: &str) -> Result<Url> {
    let url = Url::parse(value)
        .map_err(|error| AsterError::validation_error(format!("invalid {field}: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AsterError::validation_error(format!(
            "{field} must use http or https"
        )));
    }
    Ok(url)
}

fn url_origin(url: &Url) -> String {
    let mut origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    origin
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("::1")
}

fn normalize_minecraft_uuid(value: &str) -> Result<String> {
    let uuid = uuid::Uuid::parse_str(value.trim()).map_err(|_| {
        AsterError::validation_error_code(
            AsterErrorCode::MinecraftProfileUuidInvalid,
            "Minecraft profile id is not a valid UUID",
        )
    })?;
    Ok(uuid.simple().to_string())
}

async fn sync_official_minecraft_textures(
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

struct ApplyBindingResult {
    identity_id: i64,
    profile: minecraft_profile::Model,
    identity_linked: bool,
    profile_created: bool,
}

async fn user_role_for_binding(state: &impl SharedRuntimeState, user_id: i64) -> Result<UserRole> {
    Ok(account_profile_repo::find_by_id(state.reader_db(), user_id)
        .await?
        .map_or(UserRole::User, |profile| profile.role))
}

async fn apply_minecraft_binding(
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

#[cfg(test)]
mod tests {
    use super::*;
    use aster_yggdrasil_model::types::external_auth::{
        ExternalAuthAccountCreation, ExternalAuthProtocol, ExternalAuthProviderKind,
        StoredExternalAuthProviderOptions,
    };

    fn microsoft_provider(
        options: &str,
        issuer_url: Option<&str>,
    ) -> external_auth_provider::Model {
        let now = crate::runtime::clock::system_clock()
            .now_unlocked(WaitBound::NoLock)
            .expect("system clock");
        external_auth_provider::Model {
            id: 1,
            key: "microsoft".to_string(),
            display_name: "Microsoft".to_string(),
            icon_url: None,
            provider_kind: ExternalAuthProviderKind::Microsoft,
            protocol: ExternalAuthProtocol::Oidc,
            options: StoredExternalAuthProviderOptions(options.to_string()),
            issuer_url: issuer_url.map(str::to_string),
            authorization_url: None,
            token_url: None,
            userinfo_url: None,
            client_id: "client-id".to_string(),
            sealed_client_secret: None,
            scopes: "openid profile email".to_string(),
            enabled: true,
            account_creation: ExternalAuthAccountCreation::AfterMailConfirmation,
            subject_claim: None,
            username_claim: None,
            display_name_claim: None,
            email_claim: None,
            email_verified_claim: None,
            groups_claim: None,
            avatar_url_claim: None,
            allowed_domains: None,
            authoritative_domains: None,
            trusted_tenant: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn microsoft_provider_tenant_prefers_options_over_legacy_issuer_url() {
        let provider = microsoft_provider(
            r#"{"microsoft":{"tenant":"consumers"}}"#,
            Some("https://login.microsoftonline.com/common/v2.0"),
        );

        let endpoint = microsoft_oauth_endpoint_from_provider(&provider, "authorize").unwrap();

        assert_eq!(
            endpoint,
            "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize"
        );
    }

    #[test]
    fn microsoft_provider_tenant_falls_back_to_legacy_issuer_url() {
        let provider = microsoft_provider(
            "{}",
            Some("https://login.microsoftonline.com/consumers/v2.0"),
        );

        let endpoint = microsoft_oauth_endpoint_from_provider(&provider, "token").unwrap();

        assert_eq!(
            endpoint,
            "https://login.microsoftonline.com/consumers/oauth2/v2.0/token"
        );
    }

    #[test]
    fn minecraft_profile_response_extracts_active_official_textures() {
        let profile: MinecraftProfileResponse = serde_json::from_str(
            r#"{
                "id": "069a79f444e94726a5befca90e38aaf5",
                "name": "Notch",
                "skins": [
                    {
                        "state": "INACTIVE",
                        "url": "https://textures.minecraft.net/texture/inactive",
                        "variant": "CLASSIC"
                    },
                    {
                        "state": "ACTIVE",
                        "url": "https://textures.minecraft.net/texture/skin",
                        "variant": "SLIM"
                    }
                ],
                "capes": [
                    {
                        "state": "ACTIVE",
                        "url": "https://textures.minecraft.net/texture/cape",
                        "alias": "vanilla"
                    }
                ]
            }"#,
        )
        .unwrap();

        let textures = profile.official_textures();

        let skin = textures.skin.unwrap();
        assert_eq!(skin.url, "https://textures.minecraft.net/texture/skin");
        assert_eq!(skin.texture_model, MinecraftTextureModel::Slim);

        let cape = textures.cape.unwrap();
        assert_eq!(cape.url, "https://textures.minecraft.net/texture/cape");
        assert_eq!(cape.texture_model, MinecraftTextureModel::Default);
    }
}

//! Microsoft official Minecraft account binding (authorization code flow & device code flow).

use chrono::Duration;
use reqwest::Url;
use sea_orm::ActiveValue::Set;
use serde::Deserialize;

use crate::api::error_code::AsterErrorCode;
use crate::db::repository::{external_auth_binding_flow_repo, external_auth_provider_repo};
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
use aster_yggdrasil_model::types::yggdrasil::MinecraftTextureModel;

use super::normalize::{
    binding_callback_redirect_uri, normalize_key, normalize_return_path, state_hash,
};
use super::provider_config::{driver_config, stored_product_options};
use super::{
    ExternalAuthCallbackQuery, ExternalAuthStartLoginResponse, FLOW_TTL_SECS,
    MICROSOFT_PROVIDER_PUBLIC_KEY,
};

mod persist;
#[cfg(test)]
mod tests;
mod xbox_minecraft;

use persist::{apply_minecraft_binding, sync_official_minecraft_textures, user_role_for_binding};
use xbox_minecraft::{
    exchange_microsoft_minecraft_account, exchange_microsoft_minecraft_account_with_token,
    form_urlencoded_body, is_loopback_host, parse_http_url, url_origin,
};

const MICROSOFT_LOGIN_BASE: &str = "https://login.microsoftonline.com";
const LIVE_TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
const DEVICE_CODE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const DEVICE_TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";

const MICROSOFT_MINECRAFT_SCOPES: &str = "XboxLive.signin offline_access";
const BINDING_HTTP_TIMEOUT_SECS: u64 = 10;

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

//! Microsoft OAuth token exchange, Xbox Live / XSTS authentication, and
//! Minecraft Services profile lookup for official account binding.

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::api::error_code::AsterErrorCode;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::utils::OUTBOUND_HTTP_USER_AGENT;
use aster_yggdrasil_model::entities::external_auth_provider;
use aster_yggdrasil_model::types::yggdrasil::MinecraftTextureModel;

use super::super::provider_config::{driver_config, stored_product_options};
use super::{
    BINDING_HTTP_TIMEOUT_SECS, MicrosoftMinecraftAccount, OfficialMinecraftTexture,
    OfficialMinecraftTextures, microsoft_oauth_endpoints,
};

const XBOX_LIVE_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTHORIZE_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MINECRAFT_LOGIN_WITH_XBOX_URL: &str =
    "https://api.minecraftservices.com/authentication/login_with_xbox";
const MINECRAFT_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const ERROR_RESPONSE_LOG_BODY_CHARS: usize = 2048;

struct MinecraftServicesEndpoints {
    xbox_live_auth_url: String,
    xsts_authorize_url: String,
    minecraft_login_with_xbox_url: String,
    minecraft_profile_url: String,
}

pub(super) async fn exchange_microsoft_minecraft_account_with_token(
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

pub(super) async fn exchange_microsoft_minecraft_account(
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

pub(super) fn form_urlencoded_body(fields: &[(&str, String)]) -> String {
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
pub(super) struct MinecraftProfileResponse {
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
    pub(super) fn official_textures(&self) -> OfficialMinecraftTextures {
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

pub(super) fn parse_http_url(value: &str, field: &str) -> Result<Url> {
    let url = Url::parse(value)
        .map_err(|error| AsterError::validation_error(format!("invalid {field}: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AsterError::validation_error(format!(
            "{field} must use http or https"
        )));
    }
    Ok(url)
}

pub(super) fn url_origin(url: &Url) -> String {
    let mut origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    origin
}

pub(super) fn is_loopback_host(host: &str) -> bool {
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

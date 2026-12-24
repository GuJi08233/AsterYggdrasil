//! Microsoft official Minecraft account binding routes under `/auth/external-auth`.

use super::{ExternalAuthProviderCursorQuery, found, parse_kind};
use crate::api::dto::{ExternalAuthCallbackQuery, StartExternalAuthReq, validate_request};
use crate::api::response::ApiResponse;
use crate::config::frontend::app_path;
use crate::config::site_url;
use crate::errors::{AsterError, Result};
use crate::runtime::AppState;
use crate::services::auth::external;
use crate::services::auth::local::AuthUserInfo;
use crate::services::ops::audit;
use actix_web::{HttpRequest, HttpResponse, web};
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};
use aster_forge_api::{LimitQuery, parse_string_id_cursor};
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_yggdrasil_model::types::external_auth::ExternalAuthProviderKind;
use serde::{Deserialize, Serialize};

#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/{kind}/binding/providers",
    tag = "external-auth",
    operation_id = "auth_external_auth_list_minecraft_binding_providers",
    params(("kind" = ExternalAuthProviderKind, Path, description = "External auth provider kind"), LimitQuery, ExternalAuthProviderCursorQuery),
    responses(
        (status = 200, description = "Enabled Microsoft providers available for Minecraft account binding", body = inline(ApiResponse<CursorPage<external::ExternalAuthPublicProvider, StringIdCursor>>)),
        (status = 400, description = "Provider kind cannot be used for Minecraft account binding"),
        (status = 401, description = "Not authenticated"),
        (status = 404, description = "Provider kind not found"),
        (status = 429, description = "Per-IP api rate limit"),
    ),
    security(("bearer" = [])),
)]
/// Lists enabled Microsoft providers eligible for official Minecraft account binding.
pub async fn list_minecraft_binding_providers(
    state: web::Data<AppState>,
    path: web::Path<String>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<ExternalAuthProviderCursorQuery>,
) -> Result<HttpResponse> {
    let kind = parse_kind(&path)?;
    let after = parse_string_id_cursor(
        cursor.after_display_name.clone(),
        cursor.after_id,
        "external auth provider",
    )?;
    let providers = external::list_minecraft_binding_providers_by_kind_paginated(
        state.get_ref(),
        kind,
        page.limit_or(20, 100),
        after,
    )
    .await?;
    Ok(HttpResponse::Ok().json(ApiResponse::ok(providers)))
}

#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/external-auth/{kind}/{provider}/binding/start",
    tag = "external-auth",
    operation_id = "auth_external_auth_start_minecraft_binding",
    params(
        ("kind" = ExternalAuthProviderKind, Path, description = "External auth provider kind"),
        ("provider" = String, Path, description = "External auth provider slug"),
    ),
    request_body = StartExternalAuthReq,
    responses(
        (status = 200, description = "Microsoft Minecraft binding authorization or device-code start response", body = inline(ApiResponse<external::ExternalAuthStartLoginResponse>)),
        (status = 400, description = "Provider is misconfigured or request is invalid"),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Provider is disabled"),
        (status = 404, description = "Provider not found"),
        (status = 429, description = "Per-IP auth rate limit"),
    ),
    security(("bearer" = [])),
)]
/// Starts a Microsoft official Minecraft account binding flow (authorization code or device code).
pub async fn start_minecraft_binding(
    state: web::Data<AppState>,
    req: HttpRequest,
    user: web::ReqData<AuthUserInfo>,
    path: web::Path<(String, String)>,
    body: web::Json<StartExternalAuthReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let (kind, provider) = path.into_inner();
    let kind = parse_kind(&kind)?;
    let data = external::start_minecraft_binding(
        state.get_ref(),
        &req,
        user.id,
        kind,
        &provider,
        body.return_path.as_deref(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(ApiResponse::ok(data)))
}

#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/{kind}/{provider}/binding/callback",
    tag = "external-auth",
    operation_id = "auth_external_auth_finish_minecraft_binding",
    params(
        ("kind" = ExternalAuthProviderKind, Path, description = "External auth provider kind"),
        ("provider" = String, Path, description = "External auth provider slug"),
        ExternalAuthCallbackQuery,
    ),
    responses(
        (status = 302, description = "Minecraft account binding callback completed and redirected"),
    ),
)]
/// Completes a Microsoft Minecraft account binding OAuth2 callback and redirects back into the app.
pub async fn finish_minecraft_binding(
    state: web::Data<AppState>,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    query: web::Query<ExternalAuthCallbackQuery>,
) -> Result<HttpResponse> {
    validate_request(&*query)?;
    let (kind, provider) = path.into_inner();
    let kind = match parse_kind(&kind) {
        Ok(kind) => kind,
        Err(error) => {
            return Ok(external_auth_binding_error_redirect_response(
                state.get_ref(),
                &error,
            ));
        }
    };
    let query = external::ExternalAuthCallbackQuery {
        code: query.code.clone(),
        state: query.state.clone(),
        error: query.error.clone(),
        error_description: query.error_description.clone(),
    };
    let result = match external::finish_minecraft_binding_callback(
        state.get_ref(),
        kind,
        Some(&provider),
        &query,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            return Ok(external_auth_binding_error_redirect_response(
                state.get_ref(),
                &error,
            ));
        }
    };

    log_minecraft_binding_audit(state.get_ref(), &req, &result).await;
    Ok(external_auth_binding_success_redirect_response(
        state.get_ref(),
        &result,
    ))
}

/// Request body for polling a Microsoft device code binding flow.
#[derive(Debug, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct DeviceCodeCheckRequest {
    /// Device code returned by `/binding/start`.
    pub device_code: String,
}

/// Bound Minecraft profile summary returned when a device code flow completes.
#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct DeviceCodeCheckProfile {
    /// Unsigned lowercase Minecraft profile UUID.
    pub uuid: String,
    /// Official Minecraft player name.
    pub name: String,
}

/// Status response for polling a Microsoft device code binding flow.
#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct DeviceCodeCheckResponse {
    /// Either `"pending"` or `"completed"`.
    pub status: &'static str,
    /// Bound profile summary once completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<DeviceCodeCheckProfile>,
    /// Whether the Minecraft profile row was newly created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_created: Option<bool>,
    /// Whether the external identity row was newly created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_linked: Option<bool>,
}

#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/external-auth/device-code/check",
    tag = "external-auth",
    operation_id = "auth_external_auth_check_device_code_status",
    request_body = DeviceCodeCheckRequest,
    responses(
        (status = 200, description = "Microsoft Minecraft device code binding status", body = inline(ApiResponse<DeviceCodeCheckResponse>)),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Device code flow belongs to another user"),
        (status = 429, description = "Per-IP api rate limit"),
    ),
    security(("bearer" = [])),
)]
/// Polls the current user's Microsoft device code binding flow.
pub async fn check_device_code_status(
    state: web::Data<AppState>,
    req: HttpRequest,
    user: web::ReqData<AuthUserInfo>,
    body: web::Json<DeviceCodeCheckRequest>,
) -> Result<HttpResponse> {
    let result =
        external::check_device_code_status(state.get_ref(), user.id, &body.device_code).await?;

    match result {
        Some(binding_result) => {
            log_minecraft_binding_audit(state.get_ref(), &req, &binding_result).await;
            let profile = &binding_result.profile;
            Ok(
                HttpResponse::Ok().json(ApiResponse::ok(DeviceCodeCheckResponse {
                    status: "completed",
                    profile: Some(DeviceCodeCheckProfile {
                        uuid: profile.uuid.clone(),
                        name: profile.name.clone(),
                    }),
                    profile_created: Some(binding_result.profile_created),
                    identity_linked: Some(binding_result.identity_linked),
                })),
            )
        }
        None => Ok(
            HttpResponse::Ok().json(ApiResponse::ok(DeviceCodeCheckResponse {
                status: "pending",
                profile: None,
                profile_created: None,
                identity_linked: None,
            })),
        ),
    }
}

async fn log_minecraft_binding_audit(
    state: &AppState,
    req: &HttpRequest,
    result: &external::ExternalAuthMinecraftBindingCallbackResult,
) {
    let ctx = audit::AuditContext::from_request(req, result.user_id);
    if result.identity_linked {
        audit::log_with_details(
            state,
            &ctx,
            audit::AuditAction::UserExternalAuthLink,
            audit::AuditEntityType::ExternalAuthIdentity,
            Some(result.identity_id),
            Some(&result.profile.name),
            || None,
        )
        .await;
    }
    if result.profile_created {
        audit::log_with_details(
            state,
            &ctx,
            audit::AuditAction::MinecraftProfileCreate,
            audit::AuditEntityType::MinecraftProfile,
            Some(result.profile.id),
            Some(&result.profile.name),
            || {
                audit::details(audit::MinecraftProfileAuditDetails {
                    profile_uuid: &result.profile.uuid,
                    profile_name: &result.profile.name,
                    deleted_texture_count: None,
                    revoked_token_count: None,
                })
            },
        )
        .await;
    }
}

fn external_auth_binding_success_redirect_response(
    state: &AppState,
    result: &external::ExternalAuthMinecraftBindingCallbackResult,
) -> HttpResponse {
    let redirect_url = add_query_params(
        site_url::public_app_url_or_path(state.runtime_config(), &result.return_path),
        &[
            ("minecraft_binding", "success".to_string()),
            ("profile_uuid", result.profile.uuid.clone()),
            ("profile_created", result.profile_created.to_string()),
        ],
    );
    found(redirect_url)
}

fn external_auth_binding_error_redirect_response(
    state: &AppState,
    error: &AsterError,
) -> HttpResponse {
    tracing::warn!(error = %error, "external auth Minecraft binding callback failed");
    let mut params = vec![("minecraft_binding", "error".to_string())];
    if !error.status_code().is_server_error() {
        params.push(("code", error.api_error_code().as_str().to_string()));
    }
    let redirect_url = add_query_params(
        site_url::public_app_url_or_path(state.runtime_config(), &app_path("/account")),
        &params,
    );
    found(redirect_url)
}

fn add_query_params(location: String, params: &[(&str, String)]) -> String {
    let (base, hash) = location
        .split_once('#')
        .map_or((location.as_str(), ""), |(base, hash)| (base, hash));
    let mut next = base.to_string();
    for (index, (key, value)) in params.iter().enumerate() {
        let separator = if index == 0 {
            if next.contains('?') { '&' } else { '?' }
        } else {
            '&'
        };
        next.push(separator);
        next.push_str(&urlencoding::encode(key));
        next.push('=');
        next.push_str(&urlencoding::encode(value));
    }
    if !hash.is_empty() {
        next.push('#');
        next.push_str(hash);
    }
    next
}

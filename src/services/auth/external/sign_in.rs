//! A sign-in through an external provider on Forge's external flows: the start (the driver's
//! authorization URL and the login flow, bound to the browser by Forge's cookie) and the callback
//! (the login flow consumed in that browser, the code exchanged with no transaction open, then
//! Forge's decision). Every answer carries the cookies Forge set or cleared, refusals included:
//! the route copies them onto its response whatever it answers. An identity already linked signs its account in; a new one creates an
//! account only when the provider vouches for a free address and creation is immediate. An address
//! an account has is never linked by itself: its owner signs in and links on the link page.

use actix_web::HttpRequest;
use aster_forge_auth::cookies::{Answered, CookieHeaders};
use aster_forge_auth::external::sign_in::{
    ExternalRejection, ExternalSignIn, LoginStart, PendingLink, SignedInHow,
};
use aster_forge_external_auth::flow::{
    EmailVerification, ExternalAuthCallback, ExternalAuthProfile,
};
use aster_forge_external_auth::provider::{ExternalAuthProviderConfig, default_registry};
use aster_yggdrasil_model::types::external_auth::ExternalAuthProviderKind;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use super::normalize::{callback_url, normalize_key, normalize_return_path};
use super::provider_config::{
    LINUXDO_TOKEN_URL, LINUXDO_USERINFO_URL, driver_config, stored_product_options,
};
use super::{ExternalAuthCallbackQuery, LINUXDO_IDENTITY_NAMESPACE};
use crate::api::error_code::AsterErrorCode;
use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::{
    FactorRecheck, LINUXDO_PLACEHOLDER_EMAIL_DOMAIN, PanelSession, RequestClient,
    issue_panel_session,
};
use crate::services::auth::request::request_origin;
use crate::services::ops::audit::{self, AuditRequestInfo};
use crate::utils::OUTBOUND_HTTP_USER_AGENT;

/// What a callback ended with.
#[derive(Debug)]
pub enum ExternalCallbackOutcome {
    /// Signed in: a new panel session.
    SignedIn {
        /// The session.
        session: PanelSession,
        /// Where the browser goes after.
        return_path: String,
    },
    /// An account has the address the provider vouches for: its owner signs in, then links the
    /// identity on the link page.
    SignInToLink {
        /// The pending sign-in.
        pending: PendingLink,
    },
    /// The address must be confirmed by mail first (the mail step page).
    VerificationRequired {
        /// The pending sign-in.
        pending: PendingLink,
    },
}

/// How an external sign-in signed the account in, for its audit entry.
#[derive(Serialize)]
struct ExternalLoginAuditDetails<'a> {
    provider_key: &'a str,
    created: bool,
}

/// Starts a sign-in through the enabled provider `kind`/`key`: the driver's authorization URL for
/// this instance's callback, and the login flow Forge keeps for 10 minutes, bound to this browser
/// by the cookie the answer sets.
///
/// # Errors
///
/// Not found for an unknown provider, forbidden for a disabled one or one with login disabled,
/// a validation error for a bad return path or while no public origin is configured (the callback
/// URL), and the driver's or store's error.
pub async fn start_login<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    kind: ExternalAuthProviderKind,
    key: &str,
    return_path: Option<&str>,
) -> Result<Answered<LoginStart>> {
    let provider = enabled_provider(state, kind, key).await?;
    if !stored_product_options(&provider)?.allow_login {
        return Err(AsterError::auth_forbidden_code(
            AsterErrorCode::ExternalAuthProviderLoginDisabled,
            "external auth provider login is disabled",
        ));
    }
    let return_path = normalize_return_path(return_path)?;
    let redirect_uri = callback_url(state, &request_origin(req)?).ok_or_else(|| {
        AsterError::validation_error_code(
            AsterErrorCode::ExternalAuthCallbackRedirectUriRequired,
            "cannot build external auth callback redirect URI; configure public_site_url",
        )
    })?;
    let driver = default_registry().get_driver(provider.provider_kind.into())?;
    let config = driver_config(state.config(), &provider)?;
    let started = state
        .accounts()
        .external()
        .start_login(&config, driver.as_ref(), &redirect_uri, &return_path)
        .await?;
    tracing::debug!(provider_id = provider.id, "external sign-in started");
    Ok(started)
}

/// Takes the callback, the same URL for every provider, in the browser that started the sign-in
/// (`cookies`, the request's): consumes the login flow, which names the provider and the redirect
/// URI the code was issued for, exchanges the code with that provider's driver, and lets Forge
/// decide. The answer's cookies (the sign-in's, cleared once it ended) go onto the response
/// whatever it is, a refusal included.
///
/// # Errors
///
/// The outer error is a failure (the driver, the stores): no cookie changed. The answer's own
/// error is the provider's error answer, a missing code or state, an unknown, used, expired or
/// other browser's flow ("start again"), or a rejection (as its error code).
pub async fn finish_login<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    query: &ExternalAuthCallbackQuery,
    cookies: CookieHeaders<'_>,
) -> Result<Answered<Result<ExternalCallbackOutcome>>> {
    let refused = |error| Answered {
        answer: Err(error),
        cookies: Vec::new(),
    };
    if let Some(error) = query.error.as_deref() {
        tracing::debug!(error, "the provider answered the callback with an error");
        return Ok(refused(AsterError::auth_forbidden_code(
            AsterErrorCode::ExternalAuthCallbackFailed,
            "the provider did not sign you in",
        )));
    }
    let (Some(code), Some(flow_state)) = (query.code.as_deref(), query.state.as_deref()) else {
        return Ok(refused(AsterError::validation_error_code(
            AsterErrorCode::ExternalAuthStateInvalid,
            "the callback carries no code or state",
        )));
    };
    let external = state.accounts().external();
    let Answered {
        answer: callback,
        cookies: mut cleared,
    } = external.begin_callback(flow_state, cookies).await?;
    let Some(callback) = callback else {
        return Ok(Answered {
            answer: Err(start_again()),
            cookies: cleared,
        });
    };
    let provider =
        external_auth_provider_repo::find_by_id(state.writer_db(), callback.provider().get())
            .await?;
    let product_options = stored_product_options(&provider)?;
    if !product_options.allow_login {
        return Ok(Answered {
            answer: Err(AsterError::auth_forbidden_code(
                AsterErrorCode::ExternalAuthProviderLoginDisabled,
                "external auth provider login is disabled",
            )),
            cookies: cleared,
        });
    }
    let config = driver_config(state.config(), &provider)?;
    let (profile, linuxdo_username) = if provider.provider_kind == ExternalAuthProviderKind::LinuxDo
    {
        let min_trust_level = product_options
            .linuxdo
            .as_ref()
            .map_or(0, |opts| opts.min_trust_level);
        let exchanged = exchange_linuxdo_callback(
            &config,
            &callback.exchange(code.to_owned()),
            min_trust_level,
        )
        .await;
        match exchanged {
            Ok((profile, username)) => (profile, Some(username)),
            Err(error) => {
                return Ok(Answered {
                    answer: Err(error),
                    cookies: cleared,
                });
            }
        }
    } else {
        let driver = default_registry().get_driver(provider.provider_kind.into())?;
        let profile = driver
            .exchange_callback(&config, callback.exchange(code.to_owned()))
            .await?;
        (profile, None)
    };
    let info = AuditRequestInfo::from_request(req);
    let decided = external.finish_callback(callback, &profile, &info).await?;
    cleared.extend(decided.cookies);
    let answer = match decided.answer {
        ExternalSignIn::SignedIn {
            first_factor,
            how,
            return_path,
            checked,
        } => {
            // The provider's redirect is a cross-site navigation, which the source check refuses:
            // the proof is the flow binding's (this browser started the sign-in and brought back
            // its state, once), handed out with the sign-in.
            let session = issue_panel_session(
                state,
                checked,
                &first_factor,
                FactorRecheck::Nothing,
                &RequestClient::of(req)?,
            )
            .await?
            .ok_or_else(|| AsterError::auth_invalid_credentials("invalid credentials"));
            match session {
                Ok(session) => {
                    if how == SignedInHow::Created
                        && provider.provider_kind == ExternalAuthProviderKind::LinuxDo
                        && product_options
                            .linuxdo
                            .as_ref()
                            .is_some_and(|opts| opts.auto_create_profile)
                    {
                        let preferred_name = linuxdo_username
                            .as_deref()
                            .unwrap_or_else(|| session.username());
                        auto_create_linuxdo_profile(state, session.account().get(), preferred_name)
                            .await;
                    }
                    audit::log(
                        state,
                        &audit::AuditContext::from_request(req, session.account().get()),
                        audit::AuditAction::UserExternalAuthLogin,
                        audit::AuditEntityType::AuthSession,
                        None,
                        Some(session.username()),
                        audit::details(ExternalLoginAuditDetails {
                            provider_key: &provider.key,
                            created: how == SignedInHow::Created,
                        }),
                    )
                    .await;
                    Ok(ExternalCallbackOutcome::SignedIn {
                        session,
                        return_path,
                    })
                }
                Err(error) => Err(error),
            }
        }
        ExternalSignIn::SignInToLink { link, .. } => {
            Ok(ExternalCallbackOutcome::SignInToLink { pending: link })
        }
        ExternalSignIn::VerificationRequired { link, .. } => {
            Ok(ExternalCallbackOutcome::VerificationRequired { pending: link })
        }
        ExternalSignIn::Rejected(rejection) => Err(rejected(rejection)),
    };
    Ok(Answered {
        answer,
        cookies: cleared,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxDoTokenAuthMethod {
    Basic,
    ClientSecretPost,
}

#[derive(Deserialize)]
struct LinuxDoTokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct LinuxDoUserInfo {
    id: u64,
    username: String,
    name: Option<String>,
    trust_level: Option<i32>,
}

#[derive(Clone, Copy)]
struct LinuxDoTokenRequest<'a> {
    http_client: &'a reqwest::Client,
    token_url: &'a str,
    client_id: &'a str,
    client_secret: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
    pkce_verifier: Option<&'a str>,
    auth_method: LinuxDoTokenAuthMethod,
}

async fn exchange_linuxdo_callback(
    config: &ExternalAuthProviderConfig,
    callback: &ExternalAuthCallback,
    min_trust_level: i32,
) -> Result<(ExternalAuthProfile, String)> {
    let client_secret = config.client_secret.as_deref().ok_or_else(|| {
        AsterError::internal_error_code(
            AsterErrorCode::ExternalAuthProviderMisconfigured,
            "LinuxDO provider is missing client_secret",
        )
    })?;
    let token_url = config.token_url.as_deref().unwrap_or(LINUXDO_TOKEN_URL);
    let userinfo_url = config
        .userinfo_url
        .as_deref()
        .unwrap_or(LINUXDO_USERINFO_URL);
    let http_client = reqwest::Client::builder()
        .user_agent(OUTBOUND_HTTP_USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|err| AsterError::internal_error(format!("failed to build HTTP client: {err}")))?;

    let token_data = request_linuxdo_token(LinuxDoTokenRequest {
        http_client: &http_client,
        token_url,
        client_id: &config.client_id,
        client_secret,
        code: &callback.code,
        redirect_uri: &callback.redirect_uri,
        pkce_verifier: callback.pkce_verifier.as_deref(),
        auth_method: LinuxDoTokenAuthMethod::Basic,
    })
    .await?;

    let userinfo_response = http_client
        .get(userinfo_url)
        .header(
            "Authorization",
            format!("Bearer {}", token_data.access_token),
        )
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| {
            AsterError::internal_error(format!("LinuxDO userinfo fetch failed: {err}"))
        })?;

    if !userinfo_response.status().is_success() {
        let status = userinfo_response.status();
        let body = userinfo_response.text().await.unwrap_or_default();
        tracing::warn!(
            status = %status,
            body = %body,
            "LinuxDO userinfo returned non-success status"
        );
        return Err(AsterError::auth_invalid_credentials(
            "LinuxDO userinfo fetch failed",
        ));
    }

    let user_info: LinuxDoUserInfo = userinfo_response.json().await.map_err(|err| {
        AsterError::internal_error(format!("failed to parse LinuxDO userinfo response: {err}"))
    })?;

    let trust_level = user_info.trust_level.unwrap_or(0);
    if trust_level < min_trust_level {
        return Err(AsterError::auth_forbidden(format!(
            "LinuxDO trust level {trust_level} is below minimum required level {min_trust_level}"
        )));
    }

    let subject = user_info.id.to_string();
    let mut profile =
        ExternalAuthProfile::new(LINUXDO_IDENTITY_NAMESPACE.to_owned(), subject.clone());
    profile.preferred_username = Some(format!("linuxdo_{subject}"));
    profile.display_name = user_info
        .name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| Some(user_info.username.clone()));
    profile.email = Some(format!(
        "linuxdo-{subject}@{LINUXDO_PLACEHOLDER_EMAIL_DOMAIN}"
    ));
    profile.email_verification = EmailVerification::Verified;

    Ok((profile, user_info.username))
}

async fn request_linuxdo_token(
    token_request: LinuxDoTokenRequest<'_>,
) -> Result<LinuxDoTokenResponse> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", token_request.code.to_string()),
        ("redirect_uri", token_request.redirect_uri.to_string()),
    ];
    if let Some(verifier) = token_request.pkce_verifier {
        form.push(("code_verifier", verifier.to_string()));
    }

    let mut authorization = None;
    match token_request.auth_method {
        LinuxDoTokenAuthMethod::Basic => {
            let credentials = format!(
                "{}:{}",
                token_request.client_id, token_request.client_secret
            );
            let basic_auth =
                base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
            authorization = Some(format!("Basic {basic_auth}"));
        }
        LinuxDoTokenAuthMethod::ClientSecretPost => {
            form.push(("client_id", token_request.client_id.to_string()));
            form.push(("client_secret", token_request.client_secret.to_string()));
        }
    }

    let mut request = token_request
        .http_client
        .post(token_request.token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(linuxdo_form_body(&form));
    if let Some(authorization) = authorization {
        request = request.header("Authorization", authorization);
    }

    let token_response = request.send().await.map_err(|err| {
        AsterError::internal_error(format!("LinuxDO token exchange failed: {err}"))
    })?;

    if token_response.status().is_success() {
        return token_response.json().await.map_err(|err| {
            AsterError::internal_error(format!("failed to parse LinuxDO token response: {err}"))
        });
    }

    let status = token_response.status();
    let body = token_response.text().await.unwrap_or_default();
    tracing::warn!(
        status = %status,
        auth_method = ?token_request.auth_method,
        body = %body,
        "LinuxDO token exchange returned non-success status"
    );

    if token_request.auth_method == LinuxDoTokenAuthMethod::Basic
        && (status == reqwest::StatusCode::UNAUTHORIZED
            || (status == reqwest::StatusCode::BAD_REQUEST
                && body.to_ascii_lowercase().contains("invalid_client")))
    {
        tracing::debug!("retrying LinuxDO token exchange with client_secret_post");
        return Box::pin(request_linuxdo_token(LinuxDoTokenRequest {
            auth_method: LinuxDoTokenAuthMethod::ClientSecretPost,
            ..token_request
        }))
        .await;
    }

    Err(AsterError::auth_invalid_credentials(
        "LinuxDO token exchange failed",
    ))
}

fn linuxdo_form_body(fields: &[(&str, String)]) -> String {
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

async fn auto_create_linuxdo_profile<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    preferred_name: &str,
) {
    let existing = match crate::db::repository::minecraft_profile_repo::count_by_user(
        state.writer_db(),
        user_id,
    )
    .await
    {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(user_id, %error, "failed to count profiles before LinuxDO auto-create");
            return;
        }
    };
    if existing > 0 {
        return;
    }
    let sanitized: String = preferred_name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .take(16)
        .collect();
    let candidate = if sanitized.len() >= 3 {
        sanitized
    } else {
        format!("LD_{user_id}")
    };
    if let Err(error) =
        crate::services::yggdrasil::create_profile_for_external_auth(state, user_id, &candidate)
            .await
    {
        tracing::warn!(
            user_id,
            candidate = %candidate,
            %error,
            "LinuxDO auto-create Minecraft profile skipped"
        );
    }
}

/// The provider `kind`/`key`, enabled.
async fn enabled_provider<S: SharedRuntimeState>(
    state: &S,
    kind: ExternalAuthProviderKind,
    key: &str,
) -> Result<aster_yggdrasil_model::entities::external_auth_provider::Model> {
    let key = normalize_key(key)?;
    let provider = external_auth_provider_repo::find_by_kind_key(state.writer_db(), kind, &key)
        .await?
        .ok_or_else(|| {
            AsterError::record_not_found_code(
                AsterErrorCode::ExternalAuthProviderNotFound,
                format!("external auth provider '{}:{key}'", kind.as_str()),
            )
        })?;
    if !provider.enabled {
        return Err(provider_unavailable());
    }
    Ok(provider)
}

/// The pending sign-in id a browser brought back.
///
/// # Errors
///
/// "Start again" when it isn't one.
pub(super) fn pending_link(value: &str) -> Result<PendingLink> {
    PendingLink::parse(value.trim()).ok_or_else(start_again)
}

/// The pending sign-in `pending` names, or the answer refusing a malformed one ("start again";
/// no cookie changed).
pub(super) fn pending_answer<T>(
    pending: &str,
) -> std::result::Result<PendingLink, Answered<Result<T>>> {
    pending_link(pending).map_err(|error| Answered {
        answer: Err(error),
        cookies: Vec::new(),
    })
}

/// The sign-in is gone, expired, used or another browser's.
pub(super) fn start_again() -> AsterError {
    AsterError::validation_error_code(
        AsterErrorCode::ExternalAuthStateExpired,
        "the sign-in is no longer valid; start again",
    )
}

/// The provider is gone or off.
pub(super) fn provider_unavailable() -> AsterError {
    AsterError::auth_forbidden_code(
        AsterErrorCode::ExternalAuthProviderDisabled,
        "external auth provider is disabled",
    )
}

/// The address is outside the provider's domain list.
pub(super) fn domain_not_allowed() -> AsterError {
    AsterError::auth_forbidden_code(
        AsterErrorCode::AuthEmailNotAllowlisted,
        "the address is not allowed for this provider",
    )
}

/// The instance takes no new accounts.
pub(super) fn registration_closed() -> AsterError {
    AsterError::auth_forbidden_code(
        AsterErrorCode::AuthRegistrationDisabled,
        "registration is closed",
    )
}

/// No free username came of the provider's claims.
pub(super) fn try_again() -> AsterError {
    AsterError::conflict_code(
        AsterErrorCode::ExternalAuthCallbackFailed,
        "no free username was found; try again",
    )
}

fn rejected(rejection: ExternalRejection) -> AsterError {
    match rejection {
        ExternalRejection::ProviderUnavailable => provider_unavailable(),
        ExternalRejection::DomainNotAllowed => domain_not_allowed(),
        ExternalRejection::LinkedThroughAnotherProvider => AsterError::conflict_code(
            AsterErrorCode::ExternalAuthIdentityConflict,
            "the identity is linked through another provider",
        ),
        // The one answer every sign-in refusal gets.
        ExternalRejection::AccountUnavailable => {
            AsterError::auth_invalid_credentials("invalid credentials")
        }
        ExternalRejection::RegistrationClosed => registration_closed(),
        ExternalRejection::TryAgain => try_again(),
        ExternalRejection::ProviderChanged | ExternalRejection::LoginExpired => start_again(),
    }
}

use actix_web::{HttpMessage, HttpRequest};
use aster_forge_db::clock::WaitBound;
use rand::RngExt;
use std::time::Duration;
use validator::Validate;

use crate::db::repository::{minecraft_profile_repo, yggdrasil_session_forward_server_repo};
use crate::runtime::{
    AccountRuntimeState, AppConfigRuntimeState, CacheRuntimeState, DatabaseRuntimeState,
    RuntimeConfigRuntimeState, SharedRuntimeState, YggdrasilSessionForwardRuntimeState,
};
use crate::services::{ops::audit, user};
use aster_forge_crypto::sha256_hex;
use aster_forge_utils::net::ClientAddress;
use aster_yggdrasil_model::entities::yggdrasil_session_forward_server;
use aster_yggdrasil_model::types::permission::capability;
use aster_yggdrasil_model::types::{
    yggdrasil::YggdrasilSessionForwardEndpointKind, yggdrasil::YggdrasilSessionForwardProviderKind,
};
use aster_yggdrasil_protocol::{YggdrasilJoinReq, YggdrasilProfile};

use super::error::{YggdrasilError, YggdrasilErrorKind};
use super::forward_body::read_forwarded_body;
use super::properties;
use super::token::{TokenUse, live};

mod forward_texture;
pub use forward_texture::forwarded_texture_url;
use forward_texture::rewrite_forwarded_texture_urls;
#[cfg(test)]
use forward_texture::{
    FORWARD_TEXTURE_TICKET_KEY_LABEL, FORWARD_TEXTURE_TICKET_TTL_SECS,
    encode_forwarded_texture_ticket, forwarded_texture_ticket_key,
};

const DEFAULT_FORWARD_TIMEOUT_MS: u64 = 1500;
const MIN_FORWARD_TIMEOUT_MS: u64 = 100;
const MAX_FORWARD_TIMEOUT_MS: u64 = 10_000;

/// Yggdrasil `POST /sessionserver/session/minecraft/join`: binds the token's
/// selected profile to the server id for the subsequent `hasJoined` check.
/// Rejects tokens without a selected profile, users banned from joining, and
/// profiles that do not match the token; stores the join session in cache and
/// writes an audit entry.
pub async fn join<S>(
    state: &S,
    body: YggdrasilJoinReq,
    req: &HttpRequest,
) -> std::result::Result<(), YggdrasilError>
where
    S: SharedRuntimeState,
{
    let server_id_hash = sha256_hex(body.server_id.as_bytes());
    tracing::debug!(
        selected_profile_uuid = %body.selected_profile,
        server_id_hash = %server_id_hash,
        "starting yggdrasil join"
    );
    let token = live(state, &body.access_token, None, TokenUse::Act).await?;
    let Some(selected_profile_id) = token.selected_profile_id() else {
        tracing::debug!(
            user_id = token.user_id(),
            "yggdrasil join rejected because token has no selected profile"
        );
        return Err(YggdrasilError::new(YggdrasilErrorKind::InvalidToken));
    };
    if user::ban::is_user_banned(state, token.user_id(), capability::yggdrasil::JOIN)
        .await
        .map_err(YggdrasilError::from)?
    {
        tracing::debug!(
            user_id = token.user_id(),
            "yggdrasil join rejected because user is banned from joining servers"
        );
        return Err(YggdrasilError::new(YggdrasilErrorKind::InvalidToken));
    }
    let profile = minecraft_profile_repo::find_by_id(state.reader_db(), selected_profile_id)
        .await
        .map_err(YggdrasilError::from)?;
    if profile.uuid != body.selected_profile {
        tracing::debug!(
            profile_id = profile.id,
            expected_profile_uuid = %profile.uuid,
            requested_profile_uuid = %body.selected_profile,
            "yggdrasil join rejected because selected profile did not match token"
        );
        return Err(YggdrasilError::new(YggdrasilErrorKind::InvalidToken));
    }

    // The authlib-injector hasJoined `ip` parameter is the client IP the
    // Minecraft server observes: Forge's middleware resolved it from the
    // trusted proxies, so prevent-proxy-connections checks match.
    let client = req
        .extensions()
        .get::<ClientAddress>()
        .copied()
        .ok_or_else(|| {
            tracing::error!(
                "yggdrasil join has no client address: ClientAddressMiddleware is missing"
            );
            YggdrasilError::new(YggdrasilErrorKind::Internal)
        })?;
    let session = super::cache::YggdrasilJoinSession {
        session_id: token.session().as_str().to_owned(),
        profile_id: profile.id,
        profile_uuid: profile.uuid.clone(),
        profile_name: profile.name.clone(),
        server_id: body.server_id.clone(),
        ip_address: Some(client.ip().to_string()),
    };
    super::cache::set_join_session(state, &body.server_id, &session).await;
    let ctx = audit::AuditContext::from_request(req, token.user_id());
    audit::log_with_details(
        state,
        &ctx,
        audit::AuditAction::YggdrasilJoinServer,
        audit::AuditEntityType::YggdrasilSession,
        Some(profile.id),
        Some(&profile.name),
        || {
            audit::details(audit::YggdrasilJoinAuditDetails {
                profile_uuid: &profile.uuid,
                profile_name: &profile.name,
                server_id_hash: &server_id_hash,
            })
        },
    )
    .await;
    tracing::debug!(
        user_id = token.user_id(),
        profile_id = profile.id,
        profile_uuid = %profile.uuid,
        server_id_hash = %server_id_hash,
        has_ip_address = session.ip_address.is_some(),
        "yggdrasil join recorded"
    );
    Ok(())
}

/// Yggdrasil `GET /sessionserver/session/minecraft/hasJoined`: verifies a
/// client that joined a server under the given server id. When forward
/// servers are configured the check is orchestrated across them (own cache
/// first, then upstreams); otherwise the local join-session cache decides.
/// Returns the profile, or `None` when no matching join session exists.
pub async fn has_joined<S>(
    state: &S,
    username: &str,
    server_id: &str,
    ip: Option<&str>,
    request_info: audit::AuditRequestInfo,
) -> std::result::Result<Option<YggdrasilProfile>, YggdrasilError>
where
    S: YggdrasilSessionForwardRuntimeState,
{
    let servers = enabled_session_forward_servers(state).await?;
    if servers.is_empty() {
        return local_has_joined(state, username, server_id, ip).await;
    }
    orchestrated_has_joined(state, servers, username, server_id, ip, &request_info).await
}

pub(crate) async fn invalidate_session_forward_server_cache<S>(state: &S)
where
    S: CacheRuntimeState,
{
    super::cache::invalidate_session_forward_servers(state).await;
}

async fn enabled_session_forward_servers<S>(
    state: &S,
) -> std::result::Result<Vec<yggdrasil_session_forward_server::Model>, YggdrasilError>
where
    S: CacheRuntimeState + DatabaseRuntimeState,
{
    if let Some(servers) = super::cache::get_enabled_session_forward_servers(state).await {
        tracing::debug!(
            count = servers.len(),
            "yggdrasil session forward server cache hit"
        );
        return Ok(servers);
    }

    let servers = yggdrasil_session_forward_server_repo::list_enabled_ordered(state.reader_db())
        .await
        .map_err(YggdrasilError::from)?;
    super::cache::set_enabled_session_forward_servers(state, &servers).await;
    tracing::debug!(
        count = servers.len(),
        "cached yggdrasil session forward server list"
    );
    Ok(servers)
}

async fn local_has_joined<S>(
    state: &S,
    username: &str,
    server_id: &str,
    ip: Option<&str>,
) -> std::result::Result<Option<YggdrasilProfile>, YggdrasilError>
where
    S: AccountRuntimeState
        + AppConfigRuntimeState
        + DatabaseRuntimeState
        + RuntimeConfigRuntimeState
        + CacheRuntimeState,
{
    let server_id_hash = sha256_hex(server_id.as_bytes());
    tracing::debug!(
        username,
        server_id_hash = %server_id_hash,
        has_ip = ip.is_some(),
        "checking yggdrasil hasJoined"
    );
    let Some(session) = super::cache::get_join_session(state, server_id).await else {
        tracing::debug!(
            username,
            server_id_hash = %server_id_hash,
            "yggdrasil hasJoined cache miss"
        );
        return Ok(None);
    };
    if session.server_id != server_id || session.profile_name != username {
        tracing::debug!(
            username,
            cached_profile_name = %session.profile_name,
            server_id_hash = %server_id_hash,
            "yggdrasil hasJoined cache record did not match request"
        );
        return Ok(None);
    }
    if let Some(ip) = ip
        && session.ip_address.as_deref() != Some(ip)
    {
        tracing::debug!(
            username,
            server_id_hash = %server_id_hash,
            has_cached_ip = session.ip_address.is_some(),
            "yggdrasil hasJoined rejected because client ip did not match"
        );
        return Ok(None);
    }

    let profile = minecraft_profile_repo::find_by_id(state.reader_db(), session.profile_id)
        .await
        .map_err(YggdrasilError::from)?;
    // The join answers only while the launcher session that made it is live (not revoked or
    // expired, its account's sessions not ended, the account still allowed to sign in), the
    // session is the profile owner's, and the owner is not banned from Yggdrasil access.
    let Ok(sid) = aster_forge_auth::SessionId::new(session.session_id.as_str()) else {
        return Ok(None);
    };
    let live = state
        .accounts()
        .sessions()
        .bearer_by_id(&sid)
        .await
        .map_err(|error| YggdrasilError::from(crate::errors::AsterError::from(error)))?;
    if live.is_none_or(|request| request.account().id().get() != profile.user_id) {
        tracing::debug!(
            profile_id = profile.id,
            server_id_hash = %server_id_hash,
            "yggdrasil hasJoined ignored cached session because its launcher session ended"
        );
        return Ok(None);
    }
    if user::ban::is_user_banned(state, profile.user_id, capability::yggdrasil::ACCESS)
        .await
        .map_err(YggdrasilError::from)?
    {
        tracing::debug!(
            profile_id = profile.id,
            user_id = profile.user_id,
            server_id_hash = %server_id_hash,
            "yggdrasil hasJoined ignored cached session because user is banned from yggdrasil access"
        );
        return Ok(None);
    }
    if user::ban::is_user_banned(state, profile.user_id, capability::yggdrasil::JOIN)
        .await
        .map_err(YggdrasilError::from)?
    {
        tracing::debug!(
            profile_id = profile.id,
            user_id = profile.user_id,
            server_id_hash = %server_id_hash,
            "yggdrasil hasJoined ignored cached session because user is banned from joining servers"
        );
        return Ok(None);
    }
    tracing::debug!(
        profile_id = profile.id,
        profile_uuid = %profile.uuid,
        server_id_hash = %server_id_hash,
        "yggdrasil hasJoined matched profile"
    );
    Ok(Some(
        properties::profile_with_properties(state, &profile, true).await?,
    ))
}

async fn orchestrated_has_joined<S>(
    state: &S,
    servers: Vec<yggdrasil_session_forward_server::Model>,
    username: &str,
    server_id: &str,
    ip: Option<&str>,
    request_info: &audit::AuditRequestInfo,
) -> std::result::Result<Option<YggdrasilProfile>, YggdrasilError>
where
    S: YggdrasilSessionForwardRuntimeState,
{
    let server_id_hash = sha256_hex(server_id.as_bytes());
    for upstream in weighted_forward_order(servers) {
        // No lock: the time leaves the database.
        let checked_at = state
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(crate::errors::AsterError::from)?;
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            provider_kind = %upstream.provider_kind.as_str(),
            endpoint_kind = %upstream.endpoint_kind.as_str(),
            server_id_hash = %server_id_hash,
            username,
            has_ip = ip.is_some(),
            "checking yggdrasil hasJoined upstream"
        );
        let result = match upstream.provider_kind {
            YggdrasilSessionForwardProviderKind::Local => {
                local_has_joined(state, username, server_id, ip)
                    .await
                    .map_err(|error| error.protocol_message())
            }
            YggdrasilSessionForwardProviderKind::Remote => {
                query_forward_server(
                    state.yggdrasil_session_forward_http_client(),
                    &upstream,
                    username,
                    server_id,
                    ip,
                )
                .await
            }
        };
        let result = match result {
            Ok(Some(profile))
                if requires_bound_microsoft_profile(&upstream)
                    && !forwarded_mojang_profile_is_bound(state, &profile).await? =>
            {
                tracing::debug!(
                    upstream_id = upstream.id,
                    upstream_name = %upstream.display_name,
                    profile_uuid = %profile.id,
                    profile_name = %profile.name,
                    server_id_hash = %server_id_hash,
                    "yggdrasil Mojang forwarded profile is not bound to a local Microsoft profile"
                );
                Ok(None)
            }
            other => other,
        };
        // A matched profile from an upstream with texture forwarding is only
        // complete once its texture URLs point at this instance's proxy:
        // serving the raw upstream URLs would bypass the policy the operator
        // configured (and the property would keep the upstream's signature,
        // which clients verify against this instance's public key). A failed
        // rewrite is therefore judged this upstream's failure, the same path
        // a failed upstream check takes below.
        let result = match result {
            Ok(Some(mut profile)) if upstream.texture_forward_enabled => {
                match rewrite_forwarded_texture_urls(state, &upstream, &mut profile).await {
                    Ok(rewritten_count) => {
                        tracing::debug!(
                            upstream_id = upstream.id,
                            upstream_name = %upstream.display_name,
                            profile_uuid = %profile.id,
                            rewritten_count,
                            "finished forwarded yggdrasil texture URL rewrite"
                        );
                        Ok(Some(profile))
                    }
                    Err(error) => Err(error),
                }
            }
            other => other,
        };
        match result {
            Ok(Some(profile)) => {
                if let Err(error) = yggdrasil_session_forward_server_repo::mark_success(
                    state.writer_db(),
                    upstream.id,
                    checked_at,
                )
                .await
                {
                    tracing::warn!(
                        error = %error,
                        upstream_id = upstream.id,
                        "failed to record yggdrasil session forward success"
                    );
                }
                tracing::debug!(
                    upstream_id = upstream.id,
                    upstream_name = %upstream.display_name,
                    profile_uuid = %profile.id,
                    server_id_hash = %server_id_hash,
                    "yggdrasil hasJoined forwarded profile matched"
                );
                log_forward_check(
                    state,
                    request_info,
                    ForwardCheckAuditEvent {
                        username,
                        server_id_hash: &server_id_hash,
                        upstream: &upstream,
                        result: "matched",
                        profile_uuid: Some(&profile.id),
                        error: None,
                    },
                )
                .await;
                return Ok(Some(profile));
            }
            Ok(None) => {
                if let Err(error) = yggdrasil_session_forward_server_repo::mark_success(
                    state.writer_db(),
                    upstream.id,
                    checked_at,
                )
                .await
                {
                    tracing::warn!(
                        error = %error,
                        upstream_id = upstream.id,
                        "failed to record yggdrasil session forward no-match check"
                    );
                }
                tracing::debug!(
                    upstream_id = upstream.id,
                    upstream_name = %upstream.display_name,
                    server_id_hash = %server_id_hash,
                    "yggdrasil hasJoined upstream returned no matching session"
                );
                log_forward_check(
                    state,
                    request_info,
                    ForwardCheckAuditEvent {
                        username,
                        server_id_hash: &server_id_hash,
                        upstream: &upstream,
                        result: "no_match",
                        profile_uuid: None,
                        error: None,
                    },
                )
                .await;
            }
            Err(error) => {
                if let Err(record_error) = yggdrasil_session_forward_server_repo::mark_failure(
                    state.writer_db(),
                    upstream.id,
                    checked_at,
                    &error,
                )
                .await
                {
                    tracing::warn!(
                        error = %record_error,
                        upstream_id = upstream.id,
                        "failed to record yggdrasil session forward failure"
                    );
                }
                tracing::warn!(
                    upstream_id = upstream.id,
                    upstream_name = %upstream.display_name,
                    error = %error,
                    server_id_hash = %server_id_hash,
                    "yggdrasil hasJoined upstream failed"
                );
                log_forward_check(
                    state,
                    request_info,
                    ForwardCheckAuditEvent {
                        username,
                        server_id_hash: &server_id_hash,
                        upstream: &upstream,
                        result: "failed",
                        profile_uuid: None,
                        error: Some(&error),
                    },
                )
                .await;
            }
        }
    }

    Ok(None)
}

fn requires_bound_microsoft_profile(upstream: &yggdrasil_session_forward_server::Model) -> bool {
    upstream.provider_kind == YggdrasilSessionForwardProviderKind::Remote
        && upstream.endpoint_kind == YggdrasilSessionForwardEndpointKind::MojangSession
}

async fn forwarded_mojang_profile_is_bound<S>(
    state: &S,
    profile: &YggdrasilProfile,
) -> std::result::Result<bool, YggdrasilError>
where
    S: AccountRuntimeState + DatabaseRuntimeState,
{
    let Some(bound_profile) = minecraft_profile_repo::find_by_uuid(state.reader_db(), &profile.id)
        .await
        .map_err(YggdrasilError::from)?
    else {
        return Ok(false);
    };
    if bound_profile.source
        != aster_yggdrasil_model::types::yggdrasil::MinecraftProfileSource::Microsoft
    {
        return Ok(false);
    }
    let Some(account) = user::account::AccountUser::find(
        state.reader_db(),
        state.accounts().accounts(),
        aster_forge_auth::AccountId::new(bound_profile.user_id),
    )
    .await
    .map_err(YggdrasilError::from)?
    else {
        return Ok(false);
    };
    if account.status() != aster_forge_auth::accounts::AccountStatus::Active
        || account.must_change_password()
    {
        return Ok(false);
    }
    if user::ban::is_user_banned(state, bound_profile.user_id, capability::yggdrasil::ACCESS)
        .await
        .map_err(YggdrasilError::from)?
        || user::ban::is_user_banned(state, bound_profile.user_id, capability::yggdrasil::JOIN)
            .await
            .map_err(YggdrasilError::from)?
    {
        return Ok(false);
    }
    Ok(true)
}

struct ForwardCheckAuditEvent<'a> {
    username: &'a str,
    server_id_hash: &'a str,
    upstream: &'a yggdrasil_session_forward_server::Model,
    result: &'a str,
    profile_uuid: Option<&'a str>,
    error: Option<&'a str>,
}

async fn log_forward_check<S>(
    state: &S,
    request_info: &audit::AuditRequestInfo,
    event: ForwardCheckAuditEvent<'_>,
) where
    S: SharedRuntimeState,
{
    let ctx = request_info.to_context(0);
    let upstream = event.upstream;
    audit::log_with_details(
        state,
        &ctx,
        audit::AuditAction::YggdrasilSessionForwardCheck,
        audit::AuditEntityType::YggdrasilSession,
        Some(upstream.id),
        Some(&upstream.display_name),
        || {
            audit::details(audit::YggdrasilSessionForwardCheckAuditDetails {
                username: event.username,
                server_id_hash: event.server_id_hash,
                upstream_id: upstream.id,
                upstream_name: &upstream.display_name,
                provider_kind: upstream.provider_kind.as_str(),
                endpoint_kind: upstream.endpoint_kind.as_str(),
                result: event.result,
                texture_forward_enabled: upstream.texture_forward_enabled,
                profile_uuid: event.profile_uuid,
                error: event.error,
            })
        },
    )
    .await;
}

async fn query_forward_server(
    client: &aster_forge_http::HttpClient,
    upstream: &yggdrasil_session_forward_server::Model,
    username: &str,
    server_id: &str,
    ip: Option<&str>,
) -> std::result::Result<Option<YggdrasilProfile>, String> {
    let base_url = upstream
        .base_url
        .as_deref()
        .ok_or_else(|| "remote upstream base URL is missing".to_string())?;
    let mut url = reqwest::Url::parse(base_url)
        .map_err(|error| format!("invalid upstream base URL: {error}"))?;
    {
        let mut path = url.path().trim_end_matches('/').to_string();
        path.push_str(session_forward_has_joined_path(upstream.endpoint_kind));
        url.set_path(&path);
        let mut query = url.query_pairs_mut();
        query.append_pair("username", username);
        query.append_pair("serverId", server_id);
        if let Some(ip) = ip {
            query.append_pair("ip", ip);
        }
    }
    tracing::debug!(
        upstream_id = upstream.id,
        upstream_name = %upstream.display_name,
        endpoint_kind = %upstream.endpoint_kind.as_str(),
        upstream_origin = %url.origin().ascii_serialization(),
        upstream_has_joined_path = %url.path(),
        username,
        server_id_hash = %sha256_hex(server_id.as_bytes()),
        has_ip = ip.is_some(),
        "querying yggdrasil hasJoined upstream"
    );

    let timeout = Duration::from_millis(normalize_forward_timeout_ms(upstream.timeout_ms));
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| format!("request failed: {error}"))?;
    let status = response.status();
    if status == reqwest::StatusCode::NO_CONTENT || status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("upstream returned HTTP {status}"));
    }

    let body = read_forwarded_body(response)
        .await
        .map_err(|error| format!("upstream profile body rejected: {error}"))?;
    let profile = serde_json::from_slice::<YggdrasilProfile>(&body)
        .map_err(|error| format!("invalid profile JSON: {error}"))?;
    profile
        .validate()
        .map_err(|error| format!("invalid profile body: {error}"))?;
    Ok(Some(profile))
}

fn session_forward_has_joined_path(kind: YggdrasilSessionForwardEndpointKind) -> &'static str {
    match kind {
        YggdrasilSessionForwardEndpointKind::AuthlibInjector => {
            "/sessionserver/session/minecraft/hasJoined"
        }
        YggdrasilSessionForwardEndpointKind::MojangSession => "/session/minecraft/hasJoined",
    }
}

fn normalize_forward_timeout_ms(timeout_ms: i32) -> u64 {
    let Ok(timeout_ms) = u64::try_from(timeout_ms) else {
        return DEFAULT_FORWARD_TIMEOUT_MS;
    };
    timeout_ms.clamp(MIN_FORWARD_TIMEOUT_MS, MAX_FORWARD_TIMEOUT_MS)
}

fn weighted_forward_order(
    servers: Vec<yggdrasil_session_forward_server::Model>,
) -> Vec<yggdrasil_session_forward_server::Model> {
    let mut ordered = Vec::with_capacity(servers.len());
    let mut servers = servers;
    servers.sort_by_key(|server| (server.priority, server.id));

    // Priority groups are contiguous runs after the sort, so walk them
    // without index arithmetic.
    for group in servers.chunk_by(|left, right| left.priority == right.priority) {
        ordered.extend(weighted_group_order(group.to_vec()));
    }

    ordered
}

fn weighted_group_order(
    mut servers: Vec<yggdrasil_session_forward_server::Model>,
) -> Vec<yggdrasil_session_forward_server::Model> {
    let mut ordered = Vec::with_capacity(servers.len());
    let mut rng = rand::rng();

    while !servers.is_empty() {
        let total_weight: i64 = servers
            .iter()
            .map(|server| i64::from(server.weight.max(1)))
            .sum();
        let mut ticket = rng.random_range(0..total_weight);
        let mut selected_index = 0;
        for (index, server) in servers.iter().enumerate() {
            ticket = ticket.saturating_sub(i64::from(server.weight.max(1)));
            if ticket < 0 {
                selected_index = index;
                break;
            }
        }
        ordered.push(servers.remove(selected_index));
    }

    ordered
}

#[cfg(test)]
mod tests;

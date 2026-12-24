use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{
    AppConfigRuntimeState, CacheRuntimeState, DatabaseRuntimeState, RuntimeConfigRuntimeState,
};
use crate::services::yggdrasil::signature;
use aster_forge_crypto::{HmacAlgorithm, hmac_sign, sha256_hex};
use aster_forge_db::clock::WaitBound;
use aster_yggdrasil_model::entities::yggdrasil_session_forward_server;
use aster_yggdrasil_protocol::{YggdrasilProfile, YggdrasilProfileProperty};
use secrecy::ExposeSecret;

use super::super::error::YggdrasilError;

/// How long a forwarded-texture ticket stays valid, in seconds. A launcher
/// fetches the texture shortly after the profile response hands it the URL,
/// and the fetched PNG response is itself cached long-term, so the ticket only
/// has to cover the first fetch; one day keeps a leaked ticket from being
/// valid forever without breaking clients that fetch late.
pub(super) const FORWARD_TEXTURE_TICKET_TTL_SECS: u64 = 24 * 60 * 60;

/// The HMAC-SHA256 label the forwarded-texture ticket key derives under: the
/// instance JWT secret must not do double duty as the ticket key, so the
/// ticket key is a domain-separated derivation of it (review 2026-12-21 m1).
/// Changing the label invalidates every issued ticket at once — bump it only
/// as part of a rotation.
pub(super) const FORWARD_TEXTURE_TICKET_KEY_LABEL: &[u8] = b"forwarded-texture-ticket-v1";

pub(super) async fn rewrite_forwarded_texture_urls<S>(
    state: &S,
    upstream: &yggdrasil_session_forward_server::Model,
    profile: &mut YggdrasilProfile,
) -> std::result::Result<usize, String>
where
    S: AppConfigRuntimeState + DatabaseRuntimeState + RuntimeConfigRuntimeState + CacheRuntimeState,
{
    let Some(properties) = profile.properties.as_mut() else {
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            profile_uuid = %profile.id,
            "forwarded yggdrasil texture rewrite skipped because profile has no properties"
        );
        return Ok(0);
    };
    let Some(textures_property) = properties
        .iter_mut()
        .find(|property| property.name == "textures")
    else {
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            profile_uuid = %profile.id,
            property_count = properties.len(),
            "forwarded yggdrasil texture rewrite skipped because profile has no textures property"
        );
        return Ok(0);
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&textures_property.value)
        .map_err(|error| format!("textures property is not valid base64: {error}"))?;
    let mut payload: Value = serde_json::from_slice(&decoded)
        .map_err(|error| format!("textures property is not valid JSON: {error}"))?;
    let Some(textures) = payload.get_mut("textures").and_then(Value::as_object_mut) else {
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            profile_uuid = %profile.id,
            "forwarded yggdrasil texture rewrite skipped because textures payload has no textures object"
        );
        return Ok(0);
    };

    let policy = state.runtime_config().yggdrasil();
    let Some(public_base_url) = policy.public_base_urls.first() else {
        return Err("public base URL is required for forwarded texture proxy URLs".to_string());
    };

    let mut rewritten_count: usize = 0;
    for (texture_type, texture) in textures.iter_mut() {
        let Some(url_value) = texture.get_mut("url") else {
            tracing::debug!(
                upstream_id = upstream.id,
                upstream_name = %upstream.display_name,
                profile_uuid = %profile.id,
                texture_type,
                "forwarded yggdrasil texture rewrite skipped texture without url"
            );
            continue;
        };
        let Some(original_url) = url_value.as_str() else {
            tracing::debug!(
                upstream_id = upstream.id,
                upstream_name = %upstream.display_name,
                profile_uuid = %profile.id,
                texture_type,
                "forwarded yggdrasil texture rewrite skipped texture with non-string url"
            );
            continue;
        };
        let original_url = original_url.to_string();
        let texture_hash = forwarded_texture_hash(&original_url);
        let ticket =
            encode_forwarded_texture_ticket(state, upstream.id, &texture_hash, &original_url)
                .map_err(|error| format!("failed to sign forwarded texture ticket: {error}"))?;
        let forwarded_url = format!(
            "{}/sessionserver/session/minecraft/forwardedTextures/{}/{}/{}",
            public_base_url.trim_end_matches('/'),
            upstream.id,
            texture_hash,
            ticket
        );
        let forwarded_host = reqwest::Url::parse(&forwarded_url)
            .ok()
            .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()));
        let forwarded_host_allowed = forwarded_host.as_ref().is_some_and(|host| {
            policy
                .skin_domains
                .iter()
                .any(|domain| skin_domain_matches_host(domain, host))
        });
        // Per-texture routine logging: this runs on every successful rewrite,
        // so it stays at debug to keep the WARN channel for real failures.
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            profile_uuid = %profile.id,
            texture_type,
            texture_hash = %texture_hash,
            forwarded_host = forwarded_host.as_deref().unwrap_or("invalid"),
            forwarded_host_allowed,
            forwarded_texture_path = %reqwest::Url::parse(&forwarded_url)
                .ok()
                .map(|url| url.path().to_string())
                .unwrap_or_else(|| "/sessionserver/session/minecraft/forwardedTextures/<invalid>".to_string()),
            "rewrote forwarded yggdrasil texture URL"
        );
        *url_value = Value::String(forwarded_url);
        rewritten_count = rewritten_count.saturating_add(1);
    }

    if rewritten_count == 0 {
        tracing::debug!(
            upstream_id = upstream.id,
            upstream_name = %upstream.display_name,
            profile_uuid = %profile.id,
            texture_count = textures.len(),
            "forwarded yggdrasil texture rewrite found no texture URLs"
        );
        return Ok(0);
    }

    let encoded = serde_json::to_vec(&payload)
        .map(|payload| base64::engine::general_purpose::STANDARD.encode(payload))
        .map_err(|error| format!("failed to serialize rewritten textures property: {error}"))?;
    let signature =
        signature::sign_texture_property(&policy, &state.config().secrets.keys(), &encoded)
            .map_err(|error| error.to_string())?;
    let Some(signature) = signature else {
        return Err(
            "forwarded texture URL rewrite requires a configured Yggdrasil signature private key"
                .to_string(),
        );
    };
    // Routine re-signing of every rewritten property: debug, not WARN.
    tracing::debug!(
        upstream_id = upstream.id,
        upstream_name = %upstream.display_name,
        profile_uuid = %profile.id,
        value_hash = %sha256_hex(encoded.as_bytes()),
        signature_len = signature.len(),
        "re-signed forwarded yggdrasil textures property"
    );
    *textures_property = YggdrasilProfileProperty {
        name: textures_property.name.clone(),
        value: encoded,
        signature: Some(signature),
    };
    Ok(rewritten_count)
}

fn skin_domain_matches_host(domain: &str, host: &str) -> bool {
    domain
        .strip_prefix('.')
        .is_some_and(|suffix| host.ends_with(suffix))
        || domain == host
}

/// Resolves a forwarded texture request to the upstream texture URL recorded
/// in the signed ticket: the hash must look valid and the ticket (signed with
/// the purpose-bound key derived from the instance JWT secret) must match the
/// requested upstream id, hash, and an http(s) URL. `None` on any mismatch,
/// so invalid tickets never become open redirects.
pub async fn forwarded_texture_url<S>(
    state: &S,
    upstream_id: i64,
    texture_hash: &str,
    ticket: &str,
) -> std::result::Result<Option<String>, YggdrasilError>
where
    S: AppConfigRuntimeState,
{
    if !is_forwarded_texture_hash(texture_hash) {
        tracing::debug!("forwarded texture lookup rejected invalid texture hash");
        return Ok(None);
    }
    let ticket = match decode_forwarded_texture_ticket(state, ticket) {
        Ok(ticket) => ticket,
        Err(error) => {
            tracing::warn!(
                upstream_id,
                texture_hash,
                error = %error,
                "forwarded yggdrasil texture ticket was invalid"
            );
            return Ok(None);
        }
    };
    if ticket.s != upstream_id || ticket.h != texture_hash {
        tracing::warn!(
            upstream_id,
            texture_hash,
            ticket_upstream_id = ticket.s,
            ticket_texture_hash = %ticket.h,
            "forwarded yggdrasil texture ticket did not match request path"
        );
        return Ok(None);
    }
    let parsed_url = match reqwest::Url::parse(&ticket.u) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url,
        Ok(url) => {
            tracing::warn!(
                upstream_id,
                texture_hash,
                scheme = %url.scheme(),
                "forwarded yggdrasil texture ticket rejected unsupported URL scheme"
            );
            return Ok(None);
        }
        Err(error) => {
            tracing::warn!(
                upstream_id,
                texture_hash,
                error = %error,
                "forwarded yggdrasil texture ticket contained invalid URL"
            );
            return Ok(None);
        }
    };
    Ok(Some(parsed_url.to_string()))
}

/// Derives the purpose-bound forwarded-texture ticket key from the instance
/// JWT secret. Both signing and verification derive it through this one
/// function, so a ticket can only ever be read back under the same key.
pub(super) fn forwarded_texture_ticket_key<S>(state: &S) -> crate::errors::Result<Vec<u8>>
where
    S: AppConfigRuntimeState,
{
    hmac_sign(
        HmacAlgorithm::Sha256,
        state.config().auth.jwt_secret.expose_secret().as_bytes(),
        FORWARD_TEXTURE_TICKET_KEY_LABEL,
    )
    .map(|tag| tag.as_bytes().to_vec())
    .map_err(|error| {
        crate::errors::AsterError::internal_error(format!(
            "forwarded texture ticket key derivation failed: {error}"
        ))
    })
}

pub(super) fn encode_forwarded_texture_ticket<S>(
    state: &S,
    upstream_id: i64,
    texture_hash: &str,
    texture_url: &str,
) -> crate::errors::Result<String>
where
    S: AppConfigRuntimeState + DatabaseRuntimeState,
{
    // The exp claim is a persisted timestamp, so it comes from the wall clock.
    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(|error| {
            crate::errors::AsterError::internal_error(format!("ticket clock read: {error}"))
        })?;
    let ticket = ForwardedTextureTicket {
        s: upstream_id,
        h: texture_hash.to_owned(),
        u: texture_url.to_owned(),
        exp: aster_forge_utils::numbers::i64_to_u64(now.timestamp(), "ticket exp")?
            .saturating_add(FORWARD_TEXTURE_TICKET_TTL_SECS),
    };
    let encoding_key =
        EncodingKey::from_secret(&forwarded_texture_ticket_key(state)?).map_err(|error| {
            crate::errors::AsterError::internal_error(format!("jwt encoding key: {error}"))
        })?;
    encode(&Header::new(Algorithm::HS256), &ticket, &encoding_key).map_err(|error| {
        crate::errors::AsterError::internal_error(format!(
            "failed to sign forwarded texture ticket: {error}"
        ))
    })
}

fn decode_forwarded_texture_ticket<S>(
    state: &S,
    ticket: &str,
) -> crate::errors::Result<ForwardedTextureTicket>
where
    S: AppConfigRuntimeState,
{
    // `exp` is validated and required: a ticket is a time-boxed proxy grant
    // (the window is `FORWARD_TEXTURE_TICKET_TTL_SECS`), so an expired or
    // exp-less ticket is rejected.
    let validation = Validation::new(Algorithm::HS256);
    let decoding_key =
        DecodingKey::from_secret(&forwarded_texture_ticket_key(state)?).map_err(|error| {
            crate::errors::AsterError::internal_error(format!("jwt decoding key: {error}"))
        })?;
    decode::<ForwardedTextureTicket>(ticket, &decoding_key, &validation)
        .map(|data| data.claims)
        .map_err(|error| {
            crate::errors::AsterError::internal_error(format!(
                "forwarded texture ticket was invalid: {error}"
            ))
        })
}

fn forwarded_texture_hash(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|segments| {
                    segments
                        .rev()
                        .find(|segment| is_forwarded_texture_hash(segment))
                })
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| sha256_hex(url.as_bytes()))
}

fn is_forwarded_texture_hash(value: &str) -> bool {
    matches!(value.len(), 32 | 40 | 64) && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ForwardedTextureTicket {
    s: i64,
    h: String,
    u: String,
    /// Expiry as seconds since the Unix epoch, stamped at signing and
    /// enforced by the JWT validation.
    exp: u64,
}

//! A provider row as the external sign-in reads it: the driver's configuration, with its client
//! secret opened, and the policy Forge's external flows judge a sign-in with.

use aster_forge_auth::external::sign_in::{AccountCreation, ProviderPolicy};
use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderOptions as ForgeExternalAuthProviderOptions,
    MicrosoftTenantId, microsoft,
};
use aster_yggdrasil_migration::secrets::{SealedSecretSubject, SecretKeys};
use aster_yggdrasil_model::entities::external_auth_provider;
use aster_yggdrasil_model::types::external_auth::{
    ExternalAuthAccountCreation, ExternalAuthProviderKind, ExternalAuthProviderOptions,
};

use crate::api::error_code::AsterErrorCode;
use crate::config::Config;
use crate::errors::{AsterError, Result};
use crate::utils::OUTBOUND_HTTP_USER_AGENT;

use super::normalize::parse_allowed_domains;

/// Fixed LinuxDO OAuth2 authorization endpoint.
pub(super) const LINUXDO_AUTHORIZATION_URL: &str = "https://connect.linux.do/oauth2/authorize";
/// Fixed LinuxDO OAuth2 token endpoint.
pub(super) const LINUXDO_TOKEN_URL: &str = "https://connect.linux.do/oauth2/token";
/// Fixed LinuxDO userinfo endpoint.
pub(super) const LINUXDO_USERINFO_URL: &str = "https://connect.linux.do/api/user";

/// The driver configuration of `provider`, its client secret opened with the master key.
///
/// # Errors
///
/// A configuration error naming the provider when its stored secret does not open (the master
/// key is not the one it was sealed with): restore that key, or set the secret again. The
/// [`stored_options`] error when its stored options are unreadable.
pub fn driver_config(
    config: &Config,
    provider: &external_auth_provider::Model,
) -> Result<ExternalAuthProviderConfig> {
    let client_secret = provider
        .sealed_client_secret
        .as_deref()
        .map(|envelope| open_client_secret(&config.secrets.keys(), provider.id, envelope))
        .transpose()?;
    config_with_secret(provider, client_secret)
}

/// The driver configuration of `provider` with `client_secret`: the sealed one opened, a draft's,
/// or none where only the provider's endpoints matter.
///
/// # Errors
///
/// The [`stored_options`] error when the provider's stored options are unreadable.
pub(super) fn config_with_secret(
    provider: &external_auth_provider::Model,
    client_secret: Option<String>,
) -> Result<ExternalAuthProviderConfig> {
    let is_linuxdo = provider.provider_kind == ExternalAuthProviderKind::LinuxDo;
    let authorization_url = provider
        .authorization_url
        .clone()
        .or_else(|| is_linuxdo.then(|| LINUXDO_AUTHORIZATION_URL.to_owned()));
    let token_url = provider
        .token_url
        .clone()
        .or_else(|| is_linuxdo.then(|| LINUXDO_TOKEN_URL.to_owned()));
    let userinfo_url = provider
        .userinfo_url
        .clone()
        .or_else(|| is_linuxdo.then(|| LINUXDO_USERINFO_URL.to_owned()));
    Ok(ExternalAuthProviderConfig {
        id: provider.id,
        key: provider.key.clone(),
        provider_kind: provider.provider_kind.into(),
        protocol: provider.protocol.into(),
        options: stored_options(provider)?,
        issuer_url: provider.issuer_url.clone(),
        authorization_url,
        token_url,
        userinfo_url,
        client_id: provider.client_id.clone(),
        client_secret,
        scopes: provider.scopes.clone(),
        subject_claim: provider.subject_claim.clone(),
        username_claim: provider.username_claim.clone(),
        display_name_claim: provider.display_name_claim.clone(),
        email_claim: provider.email_claim.clone(),
        email_verified_claim: provider.email_verified_claim.clone(),
        groups_claim: provider.groups_claim.clone(),
        avatar_url_claim: provider.avatar_url_claim.clone(),
        outbound_http_user_agent: Some(OUTBOUND_HTTP_USER_AGENT.to_owned()),
        outbound_http_client: None,
    })
}

/// Decodes the full product options (including LinuxDO, Microsoft legacy, and
/// `allow_login`/`allow_unlink`) stored on `provider`.
pub(super) fn stored_product_options(
    provider: &external_auth_provider::Model,
) -> Result<ExternalAuthProviderOptions> {
    let raw = provider.options.as_ref().trim();
    if raw.is_empty() {
        return Ok(ExternalAuthProviderOptions::default());
    }
    serde_json::from_str::<ExternalAuthProviderOptions>(raw)
        .map(ExternalAuthProviderOptions::normalized)
        .map_err(|error| {
            tracing::warn!(
                provider_id = provider.id,
                %error,
                "an external sign-in provider's stored options are unreadable"
            );
            AsterError::internal_error_code(
                AsterErrorCode::ExternalAuthProviderMisconfigured,
                "this sign-in provider's stored options are unreadable; an administrator must save them again",
            )
        })
}

/// The stored options of `provider` projected to Forge's driver option type.
pub(super) fn stored_options(
    provider: &external_auth_provider::Model,
) -> Result<ForgeExternalAuthProviderOptions> {
    Ok(stored_product_options(provider)?.into())
}

fn open_client_secret(keys: &SecretKeys, provider_id: i64, envelope: &str) -> Result<String> {
    keys.open(
        SealedSecretSubject::ProviderClientSecret { provider_id },
        envelope,
    )
    .map_err(|error| {
        tracing::warn!(provider_id, %error, "a provider client secret did not open");
        AsterError::config_error(error.to_string())
    })
}

/// The policy Forge's external flows judge a sign-in through `provider` with; `registration_open`
/// says whether the instance takes new accounts at all.
///
/// A stored trusted tenant that no longer fits the provider (its tenant changed outside the admin
/// form, which refuses that) counts as none, with a warning, so sign-ins go on without the
/// authority instead of failing.
///
/// # Errors
///
/// A configuration error when a stored domain list does not parse.
pub fn provider_policy(
    provider: &external_auth_provider::Model,
    registration_open: bool,
) -> Result<ProviderPolicy> {
    let is_linuxdo = provider.provider_kind == ExternalAuthProviderKind::LinuxDo;
    let allowed_domains = if is_linuxdo {
        Vec::new()
    } else {
        parse_allowed_domains(provider.allowed_domains.as_deref())?
    };
    let mut authoritative_domains =
        parse_allowed_domains(provider.authoritative_domains.as_deref())?;
    if is_linuxdo
        && !authoritative_domains
            .iter()
            .any(|domain| domain == crate::services::auth::local::LINUXDO_PLACEHOLDER_EMAIL_DOMAIN)
    {
        authoritative_domains
            .push(crate::services::auth::local::LINUXDO_PLACEHOLDER_EMAIL_DOMAIN.to_owned());
    }
    Ok(ProviderPolicy {
        enabled: provider.enabled,
        display_name: provider.display_name.clone(),
        kind: provider.provider_kind.into(),
        account_creation: if is_linuxdo {
            AccountCreation::Immediate
        } else {
            match provider.account_creation {
                ExternalAuthAccountCreation::Immediate => AccountCreation::Immediate,
                ExternalAuthAccountCreation::AfterMailConfirmation => {
                    AccountCreation::AfterMailConfirmation
                }
            }
        },
        registration_open,
        allowed_domains: (!allowed_domains.is_empty()).then_some(allowed_domains),
        authoritative_domains,
        trusted_tenant: provider.trusted_tenant.as_deref().and_then(|tenant| {
            trusted_tenant(provider, tenant)
                .inspect_err(|error| {
                    tracing::warn!(
                        provider_id = provider.id,
                        %error,
                        "the trusted tenant no longer fits the provider; treated as none"
                    );
                })
                .ok()
        }),
    })
}

/// `tenant` as the trusted tenant of `provider`: a tenant ID of a Microsoft provider configured
/// with that single tenant. The admin form saves only what this accepts.
///
/// # Errors
///
/// The validation error naming `trusted_tenant` and the problem.
pub(super) fn trusted_tenant(
    provider: &external_auth_provider::Model,
    tenant: &str,
) -> Result<MicrosoftTenantId> {
    microsoft::trusted_tenant(&config_with_secret(provider, None)?, tenant)
        .map_err(AsterError::from)
}

#[cfg(test)]
mod tests;

//! External auth provider option normalization, issuer URL validation, and
//! legacy Microsoft tenant backfill.

use sea_orm::{ActiveValue::Set, DatabaseConnection, IntoActiveModel};

use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use aster_forge_external_auth::provider::microsoft::{
    normalize_microsoft_tenant_input, normalize_microsoft_tenant_or_issuer_url,
};
use aster_forge_external_auth::provider::normalize::{
    self as forge_normalize, EndpointRequirement,
};
use aster_forge_external_auth::provider::parse_external_auth_provider_options;
use aster_yggdrasil_model::types::external_auth::{
    ExternalAuthProviderKind, ExternalAuthProviderOptions, LinuxDoExternalAuthProviderOptions,
    MicrosoftExternalAuthProviderOptions, StoredExternalAuthProviderOptions,
    serialize_external_auth_provider_options,
};

use super::super::EXTERNAL_AUTH_IDENTITY_NAMESPACE_MAX_LEN;

pub(super) fn normalize_provider_issuer_url_input(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
    requirement: EndpointRequirement,
    allow_test_override: bool,
) -> Result<Option<String>> {
    match provider_kind {
        ExternalAuthProviderKind::Oidc | ExternalAuthProviderKind::GenericOAuth2 => {
            forge_normalize::normalize_issuer_url_input(
                value,
                requirement,
                EXTERNAL_AUTH_IDENTITY_NAMESPACE_MAX_LEN,
            )
            .map_err(AsterError::from)
        }
        ExternalAuthProviderKind::Microsoft if allow_test_override => {
            Ok(normalize_microsoft_tenant_or_issuer_url(value)?)
        }
        ExternalAuthProviderKind::Microsoft => normalize_specialized_issuer_url_input(
            provider_kind,
            value,
            "Use options.microsoft.tenant for Microsoft providers",
        ),
        ExternalAuthProviderKind::Google if allow_test_override => {
            forge_normalize::normalize_issuer_url_input(
                value,
                EndpointRequirement::Optional,
                EXTERNAL_AUTH_IDENTITY_NAMESPACE_MAX_LEN,
            )
            .map_err(AsterError::from)
        }
        ExternalAuthProviderKind::GitHub
        | ExternalAuthProviderKind::Google
        | ExternalAuthProviderKind::Qq
        | ExternalAuthProviderKind::LinuxDo => normalize_specialized_issuer_url_input(
            provider_kind,
            value,
            "Dedicated external auth providers use fixed endpoints",
        ),
    }
}

fn normalize_specialized_issuer_url_input(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
    message: &str,
) -> Result<Option<String>> {
    if value.as_deref().is_none_or(|value| value.trim().is_empty()) {
        return Ok(None);
    }
    Err(AsterError::validation_error(format!(
        "issuer_url is not configurable for {} providers. {message}.",
        provider_kind.as_str()
    )))
}

pub(super) fn normalize_provider_options(
    provider_kind: ExternalAuthProviderKind,
    mut options: ExternalAuthProviderOptions,
) -> Result<ExternalAuthProviderOptions> {
    options = options.normalized();
    match provider_kind {
        ExternalAuthProviderKind::Microsoft => {
            let legacy = options.microsoft.as_ref().and_then(|opts| opts.legacy);
            let tenant = normalize_microsoft_tenant_input(
                options
                    .microsoft
                    .as_ref()
                    .map(|options| options.tenant.clone()),
            )?;
            options.microsoft = Some(MicrosoftExternalAuthProviderOptions { tenant, legacy });
            if options.linuxdo.is_some() {
                return Err(AsterError::validation_error(
                    "linuxdo provider options are not valid for microsoft providers",
                ));
            }
        }
        ExternalAuthProviderKind::LinuxDo => {
            if options.microsoft.is_some() {
                return Err(AsterError::validation_error(
                    "microsoft provider options are not valid for linuxdo providers",
                ));
            }
            if options.linuxdo.is_none() {
                options.linuxdo = Some(LinuxDoExternalAuthProviderOptions::new(0));
            }
        }
        _ => {
            if options.microsoft.is_some() {
                return Err(AsterError::validation_error(format!(
                    "microsoft provider options are not valid for {} providers",
                    provider_kind.as_str()
                )));
            }
            if options.linuxdo.is_some() {
                return Err(AsterError::validation_error(format!(
                    "linuxdo provider options are not valid for {} providers",
                    provider_kind.as_str()
                )));
            }
        }
    }
    Ok(options)
}

pub(super) fn normalize_provider_options_from_create(
    provider_kind: ExternalAuthProviderKind,
    options: Option<ExternalAuthProviderOptions>,
) -> Result<ExternalAuthProviderOptions> {
    let mut options = options.unwrap_or_default().normalized();
    if provider_kind == ExternalAuthProviderKind::Microsoft && options.microsoft.is_none() {
        let tenant = normalize_microsoft_tenant_input(None)?;
        options.microsoft = Some(MicrosoftExternalAuthProviderOptions::new(tenant));
    }
    normalize_provider_options(provider_kind, options)
}

pub(super) fn normalize_provider_options_from_test_params(
    provider_kind: ExternalAuthProviderKind,
    options: Option<ExternalAuthProviderOptions>,
    issuer_url: Option<&str>,
) -> Result<ExternalAuthProviderOptions> {
    if provider_kind == ExternalAuthProviderKind::Microsoft && issuer_url.is_some() {
        return Ok(options.unwrap_or_default().normalized());
    }
    normalize_provider_options(provider_kind, options.unwrap_or_default())
}

pub(super) fn serialize_options(
    options: &ExternalAuthProviderOptions,
) -> Result<StoredExternalAuthProviderOptions> {
    serialize_external_auth_provider_options(options).map_err(|error| {
        AsterError::internal_error(format!("serialize external auth provider options: {error}"))
    })
}

/// Backfills the Microsoft tenant of provider rows written before the per-kind options
/// existed: the tenant embedded in the stored `issuer_url` moves into `options.microsoft`
/// and the URL column is cleared — the exact shape the admin form saves today. Rows that
/// already carry options need nothing; a row whose stored options or issuer URL do not
/// parse is left untouched with a warning (an administrator repairs it by saving the
/// provider), and the next boot scans it again. Sign-ins never depended on this: Forge's
/// driver derives the tenant from the stored `issuer_url` itself.
// TODO(1.0): remove the backfill; remove when v0.1.0-beta.4 ships (an instance's first boot
// on this release rewrites its remaining pre-options rows, and every boot after that finds
// none).
pub async fn ensure_microsoft_tenant_options(db: &DatabaseConnection) -> Result<usize> {
    let migrated =
        aster_forge_db::transaction::with_transaction(db, async |txn| -> Result<usize> {
            let rows = external_auth_provider_repo::find_all_by_kind(
                txn,
                ExternalAuthProviderKind::Microsoft,
            )
            .await?;
            let mut migrated: usize = 0;
            for provider in rows {
                let options: ExternalAuthProviderOptions =
                    match parse_external_auth_provider_options(provider.options.as_ref()) {
                        Ok(options) => options.into(),
                        Err(error) => {
                            tracing::warn!(
                                provider_id = provider.id,
                                %error,
                                "a Microsoft provider's stored options are unreadable; the tenant backfill leaves the row untouched"
                            );
                            continue;
                        }
                    };
                if options.microsoft.is_some() {
                    continue;
                }
                let Some(issuer_url) = provider
                    .issuer_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                else {
                    tracing::warn!(
                        provider_id = provider.id,
                        "a Microsoft provider predates the tenant options but stores no issuer URL; the tenant backfill leaves the row untouched"
                    );
                    continue;
                };
                let tenant = match normalize_microsoft_tenant_input(Some(issuer_url.to_owned())) {
                    Ok(tenant) => tenant,
                    Err(error) => {
                        tracing::warn!(
                            provider_id = provider.id,
                            %error,
                            "the stored issuer URL of a Microsoft provider does not name a tenant; the tenant backfill leaves the row untouched"
                        );
                        continue;
                    }
                };
                let mut options = options;
                options.microsoft = Some(MicrosoftExternalAuthProviderOptions::new(tenant));
                let serialized = match serialize_options(&options) {
                    Ok(serialized) => serialized,
                    Err(error) => {
                        tracing::warn!(
                            provider_id = provider.id,
                            %error,
                            "the backfilled options of a Microsoft provider do not serialize; the tenant backfill leaves the row untouched"
                        );
                        continue;
                    }
                };
                let mut active = provider.into_active_model();
                active.options = Set(serialized);
                active.issuer_url = Set(None);
                external_auth_provider_repo::update(txn, active).await?;
                migrated = migrated.saturating_add(1);
            }
            Ok(migrated)
        })
        .await?;
    if migrated > 0 {
        tracing::info!(
            migrated,
            "backfilled Microsoft provider tenant options from stored issuer URLs"
        );
    }
    Ok(migrated)
}

use aster_forge_auth::AuthConnection;
use aster_forge_auth::external::store::ProviderId;
use aster_forge_auth::sessions::{Recency, SessionLock, SessionProof};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ConnectionTrait, IntoActiveModel, TryIntoModel as _,
};

use crate::api::error_code::AsterErrorCode;
use crate::db::repository::external_auth_provider_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::utils::OUTBOUND_HTTP_USER_AGENT;
use aster_forge_api::{CursorPage, NullablePatch, PageLimit, StringIdCursor};
use aster_forge_external_auth::provider::normalize as forge_normalize;
use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ProviderEndpoint, default_registry,
};
use aster_forge_utils::url::RequestOrigin;
use aster_yggdrasil_model::entities::external_auth_provider;
use aster_yggdrasil_model::types::{
    external_auth::ExternalAuthAccountCreation, external_auth::ExternalAuthProtocol,
    external_auth::ExternalAuthProviderKind, external_auth::ExternalAuthProviderOptions,
};

use super::normalize::{SecretChange, callback_url, secret_change};
use super::normalize::{
    normalize_allowed_domains, normalize_icon_url_input, normalize_optional_claim,
    normalize_required, normalize_scopes, normalize_scopes_with_default, normalize_secret_create,
    parse_allowed_domains,
};
use super::provider_config::{
    LINUXDO_AUTHORIZATION_URL, LINUXDO_TOKEN_URL, LINUXDO_USERINFO_URL, driver_config,
    stored_product_options, trusted_tenant,
};
use super::{
    AdminExternalAuthProviderInfo, CreateExternalAuthProviderInput, ExternalAuthProviderKindInfo,
    ExternalAuthProviderTestCheck, ExternalAuthProviderTestParamsInput,
    ExternalAuthProviderTestResult, ExternalAuthPublicProvider, UpdateExternalAuthProviderInput,
};
use super::{EXTERNAL_AUTH_URL_MAX_LEN, REDACTED_SECRET};

mod options;
pub use options::ensure_microsoft_tenant_options;
use options::{
    normalize_provider_issuer_url_input, normalize_provider_options,
    normalize_provider_options_from_create, normalize_provider_options_from_test_params,
    serialize_options,
};

fn descriptor_to_info(descriptor: ExternalAuthProviderDescriptor) -> ExternalAuthProviderKindInfo {
    let kind: ExternalAuthProviderKind = descriptor.kind.into();
    let default_scopes = if kind == ExternalAuthProviderKind::Microsoft {
        "XboxLive.signin offline_access"
    } else {
        descriptor.default_scopes
    };
    ExternalAuthProviderKindInfo {
        kind,
        protocol: descriptor.protocol.into(),
        display_name: descriptor.display_name.to_string(),
        description: descriptor.description.to_string(),
        default_scopes: default_scopes.to_string(),
        issuer_url_required: descriptor.issuer_url_required,
        manual_endpoint_configuration_supported: descriptor.manual_endpoint_configuration_supported,
        authorization_url_required: descriptor.authorization_url_required,
        token_url_required: descriptor.token_url_required,
        userinfo_url_required: descriptor.userinfo_url_required,
        supports_discovery: descriptor.supports_discovery,
        supports_pkce: descriptor.supports_pkce,
        supports_email_verified_claim: descriptor.supports_email_verified_claim,
    }
}

pub(super) fn provider_to_public(
    model: external_auth_provider::Model,
) -> ExternalAuthPublicProvider {
    ExternalAuthPublicProvider {
        key: model.key,
        kind: model.provider_kind,
        display_name: model.display_name,
        icon_url: model.icon_url,
    }
}

fn nullable_patch_to_update<T>(value: NullablePatch<T>) -> Option<Option<T>> {
    match value {
        NullablePatch::Absent => None,
        NullablePatch::Null => Some(None),
        NullablePatch::Value(value) => Some(Some(value)),
    }
}

fn provider_to_admin(
    model: external_auth_provider::Model,
    callback_url: Option<String>,
) -> Result<AdminExternalAuthProviderInfo> {
    let allowed_domains = parse_allowed_domains(model.allowed_domains.as_deref())?;
    // An unreadable row is listed, marked, with empty options: saving its options repairs it.
    let (options, options_unreadable) = match stored_product_options(&model) {
        Ok(stored) => (
            normalize_provider_options(model.provider_kind, stored)?,
            false,
        ),
        Err(_) => (ExternalAuthProviderOptions::default(), true),
    };
    let issuer_url = match model.provider_kind {
        ExternalAuthProviderKind::Oidc | ExternalAuthProviderKind::GenericOAuth2 => {
            model.issuer_url
        }
        // Other kinds keep no stored issuer URL: their driver derives the endpoint, and a
        // Microsoft tenant lives in the options.
        _ => None,
    };
    let authorization_url = admin_manual_endpoint(model.provider_kind, model.authorization_url);
    let token_url = admin_manual_endpoint(model.provider_kind, model.token_url);
    let userinfo_url = admin_manual_endpoint(model.provider_kind, model.userinfo_url);
    Ok(AdminExternalAuthProviderInfo {
        id: model.id,
        key: model.key,
        callback_url,
        provider_kind: model.provider_kind,
        protocol: model.protocol,
        display_name: model.display_name,
        icon_url: model.icon_url,
        options,
        options_unreadable,
        issuer_url,
        authorization_url,
        token_url,
        userinfo_url,
        client_id: model.client_id,
        client_secret: model
            .sealed_client_secret
            .as_ref()
            .map(|_| REDACTED_SECRET.to_string()),
        client_secret_configured: model.sealed_client_secret.is_some(),
        scopes: model.scopes,
        enabled: model.enabled,
        account_creation: model.account_creation,
        subject_claim: model.subject_claim,
        username_claim: model.username_claim,
        display_name_claim: model.display_name_claim,
        email_claim: model.email_claim,
        email_verified_claim: model.email_verified_claim,
        groups_claim: model.groups_claim,
        avatar_url_claim: model.avatar_url_claim,
        allowed_domains,
        authoritative_domains: parse_allowed_domains(model.authoritative_domains.as_deref())?,
        trusted_tenant: model.trusted_tenant,
        created_at: model.created_at,
        updated_at: model.updated_at,
    })
}

fn admin_manual_endpoint(
    provider_kind: ExternalAuthProviderKind,
    value: Option<String>,
) -> Option<String> {
    match provider_kind {
        ExternalAuthProviderKind::Oidc
        | ExternalAuthProviderKind::GenericOAuth2
        | ExternalAuthProviderKind::LinuxDo => value,
        ExternalAuthProviderKind::GitHub
        | ExternalAuthProviderKind::Google
        | ExternalAuthProviderKind::Microsoft
        | ExternalAuthProviderKind::Qq => None,
    }
}

fn linuxdo_kind_info() -> ExternalAuthProviderKindInfo {
    ExternalAuthProviderKindInfo {
        kind: ExternalAuthProviderKind::LinuxDo,
        protocol: ExternalAuthProtocol::OAuth2,
        display_name: "Linux DO".to_string(),
        description: "Sign in with LinuxDo community account".to_string(),
        default_scopes: "user".to_string(),
        issuer_url_required: false,
        manual_endpoint_configuration_supported: false,
        authorization_url_required: false,
        token_url_required: false,
        userinfo_url_required: false,
        supports_discovery: false,
        supports_pkce: true,
        supports_email_verified_claim: false,
    }
}

fn supported_provider_kinds() -> impl Iterator<Item = ExternalAuthProviderKind> {
    default_registry()
        .supported_kinds()
        .map(Into::into)
        .chain(std::iter::once(ExternalAuthProviderKind::LinuxDo))
}

fn provider_allows_login(provider: &external_auth_provider::Model) -> bool {
    stored_product_options(provider).is_ok_and(|options| options.allow_login)
}

fn external_auth_provider_config_from_test_params(
    input: ExternalAuthProviderTestParamsInput,
) -> Result<ExternalAuthProviderConfig> {
    let descriptor = default_registry()
        .descriptor_for(input.provider_kind.into())
        .map_err(AsterError::from)?;
    let options = normalize_provider_options_from_test_params(
        input.provider_kind,
        input.options,
        input.issuer_url.as_deref(),
    )?;
    let is_linuxdo = input.provider_kind == ExternalAuthProviderKind::LinuxDo;
    let authorization_url = if is_linuxdo {
        Some(LINUXDO_AUTHORIZATION_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.authorization_url,
            "authorization_url",
            descriptor.requirement(ProviderEndpoint::Authorization),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let token_url = if is_linuxdo {
        Some(LINUXDO_TOKEN_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.token_url,
            "token_url",
            descriptor.requirement(ProviderEndpoint::Token),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let userinfo_url = if is_linuxdo {
        Some(LINUXDO_USERINFO_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.userinfo_url,
            "userinfo_url",
            descriptor.requirement(ProviderEndpoint::Userinfo),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let default_scopes = if is_linuxdo {
        "user"
    } else {
        descriptor.default_scopes
    };
    Ok(ExternalAuthProviderConfig {
        id: 0,
        key: "draft".to_string(),
        provider_kind: input.provider_kind.into(),
        protocol: descriptor.protocol,
        options: options.into(),
        issuer_url: normalize_provider_issuer_url_input(
            input.provider_kind,
            input.issuer_url,
            descriptor.requirement(ProviderEndpoint::Issuer),
            true,
        )?,
        authorization_url,
        token_url,
        userinfo_url,
        client_id: normalize_required(&input.client_id, "client_id", 512)?,
        client_secret: normalize_secret_create(input.client_secret),
        scopes: normalize_scopes_with_default(
            input.scopes.as_deref(),
            default_scopes,
            descriptor.protocol.into(),
        )?,
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: Some(OUTBOUND_HTTP_USER_AGENT.to_string()),
        outbound_http_client: None,
    })
}

fn map_driver_test_result(
    result: aster_forge_external_auth::provider::ExternalAuthProviderTestResult,
) -> ExternalAuthProviderTestResult {
    ExternalAuthProviderTestResult {
        provider: result.provider,
        issuer: result.issuer,
        authorization_endpoint: result.authorization_endpoint,
        token_endpoint: result.token_endpoint,
        userinfo_endpoint: result.userinfo_endpoint,
        jwks_key_count: result.jwks_key_count,
        checks: result
            .checks
            .into_iter()
            .map(|check| ExternalAuthProviderTestCheck {
                name: check.name,
                success: check.success,
                message: check.message,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;

/// Lists all enabled providers for the public login page. Providers whose
/// kind has no registered driver or that disable login are hidden.
pub async fn list_public_providers(
    state: &impl SharedRuntimeState,
) -> Result<Vec<ExternalAuthPublicProvider>> {
    Ok(external_auth_provider_repo::find_enabled(state.writer_db())
        .await?
        .into_iter()
        .filter(|provider| {
            default_registry().contains(provider.provider_kind.into())
                && provider_allows_login(provider)
        })
        .map(provider_to_public)
        .collect())
}

fn paginate_public_login_providers(
    providers: Vec<external_auth_provider::Model>,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> CursorPage<ExternalAuthPublicProvider, StringIdCursor> {
    let eligible: Vec<_> = providers
        .into_iter()
        .filter(|provider| {
            default_registry().contains(provider.provider_kind.into())
                && provider_allows_login(provider)
        })
        .collect();
    let total = u64::try_from(eligible.len()).unwrap_or(u64::MAX);
    let overfetch = usize::try_from(limit.overfetch()).unwrap_or(usize::MAX);
    let page_items: Vec<_> = eligible
        .into_iter()
        .filter(|provider| match after.as_ref() {
            Some((display_name, id)) => {
                (provider.display_name.as_str(), provider.id) > (display_name.as_str(), *id)
            }
            None => true,
        })
        .take(overfetch)
        .collect();
    let page = CursorPage::from_overfetch(page_items, total, limit, |provider| StringIdCursor {
        value: provider.display_name.clone(),
        id: provider.id,
    });
    CursorPage::new(
        page.items.into_iter().map(provider_to_public).collect(),
        page.total,
        page.limit,
        page.next_cursor,
    )
}

/// Cursor-paginated variant of [`list_public_providers`], ordered by
/// `(display_name, id)`; `limit` is the handler's page size.
pub async fn list_public_providers_paginated(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<ExternalAuthPublicProvider, StringIdCursor>> {
    let providers = external_auth_provider_repo::find_enabled(state.writer_db()).await?;
    Ok(paginate_public_login_providers(providers, limit, after))
}

/// Lists enabled public providers restricted to one kind (e.g. only OIDC).
pub async fn list_public_providers_by_kind(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
) -> Result<Vec<ExternalAuthPublicProvider>> {
    Ok(
        external_auth_provider_repo::find_enabled_by_kind(state.writer_db(), provider_kind)
            .await?
            .into_iter()
            .filter(|provider| {
                default_registry().contains(provider.provider_kind.into())
                    && provider_allows_login(provider)
            })
            .map(provider_to_public)
            .collect(),
    )
}

/// Cursor-paginated variant of [`list_public_providers_by_kind`], ordered by
/// `(display_name, id)`; `limit` is the handler's page size. Kinds without a registered
/// driver are excluded from the query itself, so `total` never counts rows the page hides.
pub async fn list_public_providers_by_kind_paginated(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<ExternalAuthPublicProvider, StringIdCursor>> {
    let providers =
        external_auth_provider_repo::find_enabled_by_kind(state.writer_db(), provider_kind).await?;
    Ok(paginate_public_login_providers(providers, limit, after))
}

/// Lists enabled Microsoft providers eligible for official Minecraft account
/// binding (regardless of whether `allow_login` is enabled).
pub async fn list_minecraft_binding_providers_by_kind_paginated(
    state: &impl SharedRuntimeState,
    provider_kind: ExternalAuthProviderKind,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<ExternalAuthPublicProvider, StringIdCursor>> {
    if provider_kind != ExternalAuthProviderKind::Microsoft {
        return Err(AsterError::validation_error_code(
            crate::api::error_code::AsterErrorCode::ExternalAuthProviderMisconfigured,
            "Minecraft account binding requires a Microsoft external auth provider",
        ));
    }
    let page = external_auth_provider_repo::find_enabled_by_kind_cursor(
        state.writer_db(),
        provider_kind,
        limit,
        after,
        default_registry().supported_kinds().map(Into::into),
    )
    .await?;
    let items = page
        .items
        .into_iter()
        .map(|model| ExternalAuthPublicProvider {
            key: super::MICROSOFT_PROVIDER_PUBLIC_KEY.to_string(),
            kind: model.provider_kind,
            display_name: model.display_name,
            icon_url: model.icon_url,
        })
        .collect();
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Cursor-paginated admin listing of every configured provider, including
/// disabled ones, ordered by `(display_name, id)`; `limit` is the handler's page size. Kinds without a registered driver are excluded.
pub async fn list_admin_providers(
    state: &impl SharedRuntimeState,
    origin: &RequestOrigin,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<AdminExternalAuthProviderInfo, StringIdCursor>> {
    let page = external_auth_provider_repo::find_cursor(
        state.writer_db(),
        limit,
        after,
        supported_provider_kinds(),
    )
    .await?;
    let callback = callback_url(state, origin);
    let items = page
        .items
        .into_iter()
        .map(|model| provider_to_admin(model, callback.clone()))
        .collect::<Result<Vec<_>>>()?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Returns capability metadata for every provider kind registered in the
/// default external auth registry plus LinuxDO; backs the admin "new provider" form.
pub fn list_provider_kinds() -> Vec<ExternalAuthProviderKindInfo> {
    let mut kinds: Vec<_> = default_registry()
        .descriptors()
        .into_iter()
        .map(descriptor_to_info)
        .collect();
    kinds.push(linuxdo_kind_info());
    kinds
}

/// Returns one provider in admin form; reports not found when the provider
/// uses a kind that has no registered driver.
pub async fn get_admin_provider(
    state: &impl SharedRuntimeState,
    origin: &RequestOrigin,
    id: i64,
) -> Result<AdminExternalAuthProviderInfo> {
    let provider = registered_provider(state.writer_db(), id).await?;
    provider_to_admin(provider, callback_url(state, origin))
}

async fn registered_provider(
    db: &impl ConnectionTrait,
    id: i64,
) -> Result<external_auth_provider::Model> {
    let provider = external_auth_provider_repo::find_by_id(db, id).await?;
    if !default_registry().contains(provider.provider_kind.into()) {
        return Err(AsterError::record_not_found(format!(
            "external auth provider #{id}"
        )));
    }
    Ok(provider)
}

/// Creates a provider row from the admin input: generates a unique random
/// key, normalizes endpoints/claims/scopes, applies per-kind defaults for
/// optional flags, and returns the stored provider in admin form.
pub async fn create_provider(
    state: &impl SharedRuntimeState,
    origin: &RequestOrigin,
    input: CreateExternalAuthProviderInput,
) -> Result<AdminExternalAuthProviderInfo> {
    let descriptor = default_registry()
        .descriptor_for(input.provider_kind.into())
        .map_err(AsterError::from)?;
    let key =
        aster_forge_utils::id::new_best_effort_uuid("external auth provider key", |candidate| {
            let db = state.writer_db();
            let provider_kind = input.provider_kind;
            async move {
                let candidate_key = candidate.to_string();
                external_auth_provider_repo::find_by_kind_key(db, provider_kind, &candidate_key)
                    .await
                    .map(|provider| provider.is_some())
            }
        })
        .await?
        .to_string();
    let provider_kind = input.provider_kind;
    let legacy_issuer_url = input.issuer_url.clone();
    let display_name = normalize_required(&input.display_name, "display_name", 128)?;
    let icon_url = normalize_icon_url_input(input.icon_url)?;
    let options = normalize_provider_options_from_create(provider_kind, input.options)?;
    let issuer_url = normalize_provider_issuer_url_input(
        provider_kind,
        legacy_issuer_url,
        descriptor.requirement(ProviderEndpoint::Issuer),
        false,
    )?;
    let is_linuxdo = provider_kind == ExternalAuthProviderKind::LinuxDo;
    let authorization_url = if is_linuxdo {
        Some(LINUXDO_AUTHORIZATION_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.authorization_url,
            "authorization_url",
            descriptor.requirement(ProviderEndpoint::Authorization),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let token_url = if is_linuxdo {
        Some(LINUXDO_TOKEN_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.token_url,
            "token_url",
            descriptor.requirement(ProviderEndpoint::Token),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let userinfo_url = if is_linuxdo {
        Some(LINUXDO_USERINFO_URL.to_string())
    } else {
        forge_normalize::normalize_manual_endpoint_input(
            input.userinfo_url,
            "userinfo_url",
            descriptor.requirement(ProviderEndpoint::Userinfo),
            EXTERNAL_AUTH_URL_MAX_LEN,
        )?
    };
    let client_id = normalize_required(&input.client_id, "client_id", 512)?;
    let default_scopes = match provider_kind {
        ExternalAuthProviderKind::LinuxDo => "user",
        ExternalAuthProviderKind::Microsoft => "XboxLive.signin offline_access",
        _ => descriptor.default_scopes,
    };
    let scopes = normalize_scopes_with_default(
        input.scopes.as_deref(),
        default_scopes,
        descriptor.protocol.into(),
    )?;
    let allowed_domains = normalize_allowed_domains(input.allowed_domains)?;
    // No lock: it stamps a new row no other transaction holds.
    let now = state.clock().now_unlocked(WaitBound::NoLock)?;
    let default_account_creation = if is_linuxdo {
        ExternalAuthAccountCreation::Immediate
    } else {
        ExternalAuthAccountCreation::AfterMailConfirmation
    };
    let model = external_auth_provider::ActiveModel {
        key: Set(key),
        display_name: Set(display_name),
        icon_url: Set(icon_url),
        provider_kind: Set(provider_kind),
        protocol: Set(descriptor.protocol.into()),
        options: Set(serialize_options(&options)?),
        issuer_url: Set(issuer_url),
        authorization_url: Set(authorization_url),
        token_url: Set(token_url),
        userinfo_url: Set(userinfo_url),
        client_id: Set(client_id),
        sealed_client_secret: Set(None),
        scopes: Set(scopes),
        enabled: Set(input.enabled.unwrap_or(true)),
        account_creation: Set(input.account_creation.unwrap_or(default_account_creation)),
        subject_claim: Set(normalize_optional_claim(
            input.subject_claim,
            "subject_claim",
        )?),
        username_claim: Set(normalize_optional_claim(
            input.username_claim,
            "username_claim",
        )?),
        display_name_claim: Set(normalize_optional_claim(
            input.display_name_claim,
            "display_name_claim",
        )?),
        email_claim: Set(normalize_optional_claim(input.email_claim, "email_claim")?),
        email_verified_claim: Set(normalize_optional_claim(
            input.email_verified_claim,
            "email_verified_claim",
        )?),
        groups_claim: Set(normalize_optional_claim(
            input.groups_claim,
            "groups_claim",
        )?),
        avatar_url_claim: Set(normalize_optional_claim(
            input.avatar_url_claim,
            "avatar_url_claim",
        )?),
        allowed_domains: Set(allowed_domains),
        authoritative_domains: Set(normalize_allowed_domains(input.authoritative_domains)?),
        trusted_tenant: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let client_secret = normalize_secret_create(input.client_secret);
    let keys = state.config().secrets.keys();
    let provider = with_transaction(state.writer_db(), async |txn| {
        let provider = external_auth_provider_repo::create(txn, model).await?;
        // The envelope is bound to the provider's id, so it is written once the row has one.
        let mut sealed = provider.clone().into_active_model();
        if let Some(secret) = client_secret {
            sealed.sealed_client_secret = Set(Some(seal(&keys, provider.id, &secret)?));
        }
        if let Some(tenant) = input.trusted_tenant.as_deref() {
            sealed.trusted_tenant =
                Set(Some(trusted_tenant(&provider, tenant)?.as_str().to_owned()));
        }
        if sealed.is_changed() {
            return external_auth_provider_repo::update(txn, sealed).await;
        }
        Ok(provider)
    })
    .await?;
    provider_to_admin(provider, callback_url(state, origin))
}

/// `secret` sealed for the provider `provider_id`.
fn seal(
    keys: &aster_yggdrasil_migration::secrets::SecretKeys,
    provider_id: i64,
    secret: &str,
) -> Result<String> {
    keys.seal(
        &aster_yggdrasil_migration::secrets::SealedSecretSubject::ProviderClientSecret {
            provider_id,
        },
        secret,
    )
    .map_err(|error| {
        AsterError::internal_error(format!(
            "sealing the client secret of external sign-in provider #{provider_id} failed: {error}"
        ))
    })
}

/// Applies a partial update to a provider. Absent fields keep their stored
/// value; `NullablePatch` fields additionally distinguish clearing (`null`)
/// from omission. Secret updates honor the redacted placeholder.
pub async fn update_provider(
    state: &impl SharedRuntimeState,
    origin: &RequestOrigin,
    id: i64,
    input: UpdateExternalAuthProviderInput,
) -> Result<AdminExternalAuthProviderInfo> {
    let existing = registered_provider(state.writer_db(), id).await?;
    let descriptor = default_registry()
        .descriptor_for(existing.provider_kind.into())
        .map_err(AsterError::from)?;
    let is_linuxdo = existing.provider_kind == ExternalAuthProviderKind::LinuxDo;
    let mut active = existing.clone().into_active_model();
    if let Some(display_name) = input.display_name {
        active.display_name = Set(normalize_required(&display_name, "display_name", 128)?);
    }
    if let Some(icon_url) = nullable_patch_to_update(input.icon_url) {
        active.icon_url = Set(normalize_icon_url_input(icon_url)?);
    }
    if let Some(issuer_url) = nullable_patch_to_update(input.issuer_url) {
        active.issuer_url = Set(normalize_provider_issuer_url_input(
            existing.provider_kind,
            issuer_url,
            descriptor.requirement(ProviderEndpoint::Issuer),
            false,
        )?);
    }
    if let Some(options) = input.options {
        let options = normalize_provider_options(existing.provider_kind, options)?;
        active.options = Set(serialize_options(&options)?);
        if existing.provider_kind == ExternalAuthProviderKind::Microsoft {
            active.issuer_url = Set(None);
        }
    }
    if let Some(authorization_url) = nullable_patch_to_update(input.authorization_url) {
        active.authorization_url = if is_linuxdo {
            Set(Some(LINUXDO_AUTHORIZATION_URL.to_string()))
        } else {
            Set(forge_normalize::normalize_manual_endpoint_input(
                authorization_url,
                "authorization_url",
                descriptor.requirement(ProviderEndpoint::Authorization),
                EXTERNAL_AUTH_URL_MAX_LEN,
            )?)
        };
    }
    if let Some(token_url) = nullable_patch_to_update(input.token_url) {
        active.token_url = if is_linuxdo {
            Set(Some(LINUXDO_TOKEN_URL.to_string()))
        } else {
            Set(forge_normalize::normalize_manual_endpoint_input(
                token_url,
                "token_url",
                descriptor.requirement(ProviderEndpoint::Token),
                EXTERNAL_AUTH_URL_MAX_LEN,
            )?)
        };
    }
    if let Some(userinfo_url) = nullable_patch_to_update(input.userinfo_url) {
        active.userinfo_url = if is_linuxdo {
            Set(Some(LINUXDO_USERINFO_URL.to_string()))
        } else {
            Set(forge_normalize::normalize_manual_endpoint_input(
                userinfo_url,
                "userinfo_url",
                descriptor.requirement(ProviderEndpoint::Userinfo),
                EXTERNAL_AUTH_URL_MAX_LEN,
            )?)
        };
    }
    if let Some(client_id) = input.client_id {
        active.client_id = Set(normalize_required(&client_id, "client_id", 512)?);
    }
    match secret_change(input.client_secret) {
        SecretChange::Keep => {}
        SecretChange::Clear => active.sealed_client_secret = Set(None),
        SecretChange::Replace(secret) => {
            let keys = state.config().secrets.keys();
            active.sealed_client_secret = Set(Some(seal(&keys, existing.id, &secret)?));
        }
    }
    if let Some(scopes) = input.scopes {
        active.scopes = Set(normalize_scopes(Some(&scopes), existing.protocol)?);
    }
    if let Some(enabled) = input.enabled {
        active.enabled = Set(enabled);
    }
    if let Some(value) = input.account_creation {
        active.account_creation = Set(value);
    }
    if let Some(value) = nullable_patch_to_update(input.subject_claim) {
        active.subject_claim = Set(normalize_optional_claim(value, "subject_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.username_claim) {
        active.username_claim = Set(normalize_optional_claim(value, "username_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.display_name_claim) {
        active.display_name_claim = Set(normalize_optional_claim(value, "display_name_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.email_claim) {
        active.email_claim = Set(normalize_optional_claim(value, "email_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.email_verified_claim) {
        active.email_verified_claim = Set(normalize_optional_claim(value, "email_verified_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.groups_claim) {
        active.groups_claim = Set(normalize_optional_claim(value, "groups_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.avatar_url_claim) {
        active.avatar_url_claim = Set(normalize_optional_claim(value, "avatar_url_claim")?);
    }
    if let Some(value) = nullable_patch_to_update(input.allowed_domains) {
        active.allowed_domains = Set(normalize_allowed_domains(value)?);
    }
    if let Some(value) = nullable_patch_to_update(input.authoritative_domains) {
        active.authoritative_domains = Set(normalize_allowed_domains(value)?);
    }
    if let Some(value) = nullable_patch_to_update(input.trusted_tenant) {
        active.trusted_tenant = Set(value);
    }
    // The trusted tenant must fit the provider as it is after this change (its kind and
    // configured tenant), whichever of them changed.
    let changed = active.clone().try_into_model().map_err(AsterError::from)?;
    if let Some(tenant) = changed.trusted_tenant.as_deref() {
        active.trusted_tenant = Set(Some(trusted_tenant(&changed, tenant)?.as_str().to_owned()));
    }
    // No lock: one fenced statement; waiting for the row's writers only ages the stamp.
    active.updated_at = Set(state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("an external sign-in provider update"))?);

    let provider = external_auth_provider_repo::update(state.writer_db(), active).await?;
    provider_to_admin(provider, callback_url(state, origin))
}

/// Deletes a provider and its linked identities under the acting administrator's live session.
/// Returns the redacted provider for the post-commit audit, without a callback URL.
///
/// # Errors
/// An ended session, a lost administrator role, a missing or unsupported provider, or a store error.
pub async fn delete_provider(
    state: &impl SharedRuntimeState,
    by: &SessionProof,
    id: i64,
) -> Result<AdminExternalAuthProviderInfo> {
    let kernel = state.accounts();
    let deleted = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<_> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, by, Recency::Any)
                .await?
            else {
                return Err(AsterError::auth_unauthorized_code(
                    AsterErrorCode::AuthSignInAgain,
                    "sign in again to delete a provider",
                ));
            };
            // RequireAdmin ran before the transaction. Role changes take this same account lock.
            let txn = held.held().auth().transaction();
            if !crate::services::user::role_in(&txn, by.account())
                .await?
                .is_admin()
            {
                return Err(AsterError::auth_admin_required("admin role required"));
            }
            let provider = provider_to_admin(registered_provider(&txn, id).await?, None)?;
            // Forge deletes the provider through the hook first, then its identities, even if
            // a concurrent delete won. Let that cleanup commit before reporting a missing row.
            let found = kernel
                .external()
                .delete_provider_in(held, ProviderId::new(id))
                .await?;
            Ok(found.then_some(provider))
        },
    )
    .await?;
    deleted.ok_or_else(|| AsterError::record_not_found(format!("external auth provider #{id}")))
}

/// Runs the provider driver's connectivity test against the stored
/// configuration (discovery, endpoints, JWKS) and records `updated_at` for
/// the provider row to track the last successful admin interaction.
pub async fn test_provider(
    state: &impl SharedRuntimeState,
    id: i64,
) -> Result<ExternalAuthProviderTestResult> {
    let provider = external_auth_provider_repo::find_by_id(state.writer_db(), id).await?;
    let result = default_registry()
        .get_driver(provider.provider_kind.into())
        .map_err(AsterError::from)?
        .test_provider(&driver_config(state.config(), &provider)?)
        .await
        .map_err(AsterError::from)?;
    external_auth_provider_repo::touch_updated_at(
        state.writer_db(),
        id,
        // No lock: one fenced statement; waiting for the row's writers only ages the stamp.
        state
            .clock()
            .now_unlocked(WaitBound::RowLocksOf("an external sign-in provider update"))?,
    )
    .await?;
    Ok(map_driver_test_result(result))
}

/// Runs the same connectivity test as [`test_provider`], but against an
/// unsaved draft configuration supplied by the admin; nothing is persisted.
pub async fn test_provider_params(
    _state: &impl SharedRuntimeState,
    input: ExternalAuthProviderTestParamsInput,
) -> Result<ExternalAuthProviderTestResult> {
    let provider = external_auth_provider_config_from_test_params(input)?;
    let result = default_registry()
        .get_driver(provider.provider_kind)
        .map_err(AsterError::from)?
        .test_provider(&provider)
        .await
        .map_err(AsterError::from)?;
    Ok(map_driver_test_result(result))
}

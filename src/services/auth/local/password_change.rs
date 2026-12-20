//! Changing or initially setting one's own password, through Forge's account flows.

use actix_web::HttpRequest;
use aster_forge_api::PageLimit;
use aster_forge_auth::AccountId;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::browser::SourceChecked;
use aster_forge_auth::flows::{PasswordChange, PasswordChangeRequest};
use aster_forge_auth::sessions::{PasswordChangeProof, Recency, SessionLock};
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::net::ClientAddress;
use sea_orm::ConnectionTrait;
use sea_orm::sea_query::{Alias, Expr, Query};

use super::session::PanelSession;
use super::sign_in::{
    FactorRecheck, PasswordFactor, RequestClient, issue_panel_session, password_factor,
};
use super::signed_in::SignedInUser;
use crate::api::error_code::AsterErrorCode;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::runtime::accounts::token_lifetimes;
use crate::services::ops::audit::{self, AuditRequestInfo};

/// Changes the password of the session's account from `current` to `new` (the verifier's
/// password policy checks it) and answers this session's new browser session.
pub async fn change_password<S>(
    state: &S,
    checked: SourceChecked,
    proof: &PasswordChangeProof,
    current: &str,
    new: &str,
    source: ClientAddress,
    req: &HttpRequest,
) -> Result<PanelSession>
where
    S: SharedRuntimeState,
{
    let info = AuditRequestInfo::from_request(req);
    let lifetimes = token_lifetimes(state.runtime_config())?;
    let request = PasswordChangeRequest {
        proof,
        current,
        new,
        source,
    };
    match state
        .accounts()
        .flows()
        .change_password(state.accounts().sessions(), request, lifetimes, &info)
        .await?
    {
        PasswordChange::Changed(issued) => PanelSession::issue(state, checked, issued, lifetimes),
        PasswordChange::WrongPassword => Err(AsterError::auth_invalid_credentials(
            "current password is incorrect",
        )),
        PasswordChange::Backoff { retry_after } => Err(AsterError::rate_limited(format!(
            "too many attempts; retry in {} seconds",
            retry_after.as_secs().max(1)
        ))),
        PasswordChange::SamePassword => Err(AsterError::validation_error_code(
            AsterErrorCode::AuthPasswordPolicyFailed,
            "the new password must differ from the current one",
        )),
        PasswordChange::PasswordRejected(rejected) => Err(super::password_rejected(&rejected)),
        // The change needs no recent sign-in (AsterForge#861): the current password proves who
        // asks. `SignInAgain` is a session that ended or changed meanwhile.
        PasswordChange::SignInAgain => Err(AsterError::auth_unauthorized_code(
            AsterErrorCode::AuthSignInAgain,
            "sign in again to change your password",
        )),
    }
}

/// Sets a local / Yggdrasil launcher password for an account that is linked to at least one
/// external auth identity, without requiring a current password.
///
/// Revokes all prior panel and launcher sessions and returns a fresh browser session.
///
/// # Errors
///
/// `Forbidden` when the account has no linked external identity, `AuthPasswordPolicyFailed`
/// when `new_password` violates the password policy, `AuthSignInAgain` when the session ended,
/// or rate-limit/database errors.
pub async fn set_local_password<S>(
    state: &S,
    checked: SourceChecked,
    signed_in: &SignedInUser,
    new_password: &str,
    req: &HttpRequest,
) -> Result<PanelSession>
where
    S: SharedRuntimeState,
{
    let user_id = signed_in.user().id();
    let username = signed_in.user().username().to_owned();
    let account_id = AccountId::new(user_id);
    let kernel = state.accounts();
    let linked = kernel
        .external_identities()
        .list_for_account(account_id, PageLimit::new(1, 1), None)
        .await?;
    if linked.items.is_empty() {
        return Err(AsterError::auth_forbidden_code(
            AsterErrorCode::Forbidden,
            "local password setup is only allowed for external auth accounts",
        ));
    }

    kernel
        .credentials()
        .password_policy()
        .check(new_password)
        .map_err(|rejected| super::password_rejected(&rejected))?;
    let password_hash = kernel
        .password_hasher()
        .hash_password(new_password)
        .await
        .map_err(|error| AsterError::internal_error(format!("password hashing: {error}")))?;
    let proof = signed_in.proof()?;

    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<()> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await?
            else {
                return Err(AsterError::auth_unauthorized_code(
                    AsterErrorCode::AuthSignInAgain,
                    "sign in again to set your local password",
                ));
            };
            let mut held = held.into_held();
            let now = held.locked_at();
            let txn = held.auth().transaction();
            let update = Query::update()
                .table(Alias::new("aster_forge_auth_accounts"))
                .value(
                    Alias::new("password_hash"),
                    Expr::val(password_hash.as_str().to_owned()),
                )
                .value(Alias::new("must_change_password"), Expr::val(false))
                .value(Alias::new("updated_at"), Expr::val(now))
                .and_where(sea_orm::ExprTrait::eq(Expr::col(Alias::new("id")), user_id))
                .to_owned();
            let stmt = txn.get_database_backend().build(&update);
            txn.execute_raw(stmt).await.map_err(|error| {
                AsterError::database_operation(format!("set local password: {error}"))
            })?;
            kernel.accounts().bump_session_version(&mut held).await?;
            Ok(())
        },
    )
    .await?;

    let client = RequestClient::of(req)?;
    let factor = match password_factor(state, &username, new_password, &client).await? {
        PasswordFactor::Passed(factor) => factor,
        PasswordFactor::Backoff {
            retry_after_seconds,
        } => {
            return Err(AsterError::rate_limited(format!(
                "too many attempts; retry in {} seconds",
                retry_after_seconds.max(1)
            )));
        }
    };
    let session = issue_panel_session(state, checked, &factor, FactorRecheck::Nothing, &client)
        .await?
        .ok_or_else(|| {
            AsterError::auth_unauthorized_code(
                AsterErrorCode::AuthSignInAgain,
                "sign in again to continue",
            )
        })?;

    let audit_ctx = audit::AuditContext::from_request(req, user_id);
    audit::log(
        state,
        &audit_ctx,
        audit::AuditAction::UserChangePassword,
        audit::AuditEntityType::User,
        Some(user_id),
        Some(&username),
        None,
    )
    .await;

    Ok(session)
}

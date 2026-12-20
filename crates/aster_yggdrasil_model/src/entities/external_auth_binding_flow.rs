//! SeaORM entity definition for `external_auth_binding_flows`.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[sea_orm(table_name = "external_auth_binding_flows")]
/// Ephemeral binding flow record for linking an external Microsoft account / official Minecraft profile.
pub struct Model {
    /// Auto-incrementing primary key.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Owning user account id.
    pub user_id: i64,
    /// External auth provider id.
    pub provider_id: i64,
    /// SHA-256 hash of the flow state / device code lookup token.
    pub state_hash: String,
    /// Optional OIDC nonce or device-code serialized payload.
    pub nonce: Option<String>,
    /// Optional PKCE verifier.
    pub pkce_verifier: Option<String>,
    /// Redirect URI bound to this flow.
    pub redirect_uri: String,
    /// Optional return path after binding completes.
    pub return_path: Option<String>,
    /// When the flow was created.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTimeUtc,
    /// When the flow expires.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTimeUtc,
    /// When the flow was consumed, if completed.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub consumed_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
/// Relations from a binding flow to its provider and owning account.
pub enum Relation {
    /// External auth provider used by this binding flow.
    #[sea_orm(
        belongs_to = "super::external_auth_provider::Entity",
        from = "Column::ProviderId",
        to = "super::external_auth_provider::Column::Id"
    )]
    ExternalAuthProvider,
    /// Owning user account.
    #[sea_orm(
        belongs_to = "super::account_profile::Entity",
        from = "Column::UserId",
        to = "super::account_profile::Column::Id"
    )]
    User,
}

impl Related<super::external_auth_provider::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ExternalAuthProvider.def()
    }
}

impl Related<super::account_profile::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

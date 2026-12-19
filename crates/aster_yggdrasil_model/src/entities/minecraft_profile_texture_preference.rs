//! Minecraft profile local texture preset entity.

use crate::types::yggdrasil::MinecraftTextureType;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    schema(as = MinecraftProfileTexturePreferenceModelEntity)
)]
#[sea_orm(table_name = "minecraft_profile_texture_preferences")]
/// Saved local texture preference for a Minecraft profile slot, preserved when toggling between official Mojang and local textures.
pub struct Model {
    /// Auto-incrementing primary key.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Owning Minecraft profile id.
    pub profile_id: i64,
    /// Texture slot type (`skin` or `cape`).
    pub texture_type: MinecraftTextureType,
    /// Referenced local Minecraft texture id.
    pub texture_id: i64,
    /// When the preference was created.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTimeUtc,
    /// When the preference was last updated.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
/// Relations from a texture preference to its profile and texture.
pub enum Relation {
    /// Owning Minecraft profile.
    #[sea_orm(
        belongs_to = "super::minecraft_profile::Entity",
        from = "Column::ProfileId",
        to = "super::minecraft_profile::Column::Id"
    )]
    MinecraftProfile,
    /// Referenced local texture.
    #[sea_orm(
        belongs_to = "super::minecraft_texture::Entity",
        from = "Column::TextureId",
        to = "super::minecraft_texture::Column::Id"
    )]
    MinecraftTexture,
}

impl Related<super::minecraft_profile::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::MinecraftProfile.def()
    }
}

impl Related<super::minecraft_texture::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::MinecraftTexture.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

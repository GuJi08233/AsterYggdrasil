use super::xbox_minecraft::MinecraftProfileResponse;
use super::*;
use aster_yggdrasil_model::types::external_auth::{
    ExternalAuthAccountCreation, ExternalAuthProtocol, ExternalAuthProviderKind,
    StoredExternalAuthProviderOptions,
};

fn microsoft_provider(options: &str, issuer_url: Option<&str>) -> external_auth_provider::Model {
    let now = crate::runtime::clock::system_clock()
        .now_unlocked(WaitBound::NoLock)
        .expect("system clock");
    external_auth_provider::Model {
        id: 1,
        key: "microsoft".to_string(),
        display_name: "Microsoft".to_string(),
        icon_url: None,
        provider_kind: ExternalAuthProviderKind::Microsoft,
        protocol: ExternalAuthProtocol::Oidc,
        options: StoredExternalAuthProviderOptions(options.to_string()),
        issuer_url: issuer_url.map(str::to_string),
        authorization_url: None,
        token_url: None,
        userinfo_url: None,
        client_id: "client-id".to_string(),
        sealed_client_secret: None,
        scopes: "openid profile email".to_string(),
        enabled: true,
        account_creation: ExternalAuthAccountCreation::AfterMailConfirmation,
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        allowed_domains: None,
        authoritative_domains: None,
        trusted_tenant: None,
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn microsoft_provider_tenant_prefers_options_over_legacy_issuer_url() {
    let provider = microsoft_provider(
        r#"{"microsoft":{"tenant":"consumers"}}"#,
        Some("https://login.microsoftonline.com/common/v2.0"),
    );

    let endpoint = microsoft_oauth_endpoint_from_provider(&provider, "authorize").unwrap();

    assert_eq!(
        endpoint,
        "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize"
    );
}

#[test]
fn microsoft_provider_tenant_falls_back_to_legacy_issuer_url() {
    let provider = microsoft_provider(
        "{}",
        Some("https://login.microsoftonline.com/consumers/v2.0"),
    );

    let endpoint = microsoft_oauth_endpoint_from_provider(&provider, "token").unwrap();

    assert_eq!(
        endpoint,
        "https://login.microsoftonline.com/consumers/oauth2/v2.0/token"
    );
}

#[test]
fn minecraft_profile_response_extracts_active_official_textures() {
    let profile: MinecraftProfileResponse = serde_json::from_str(
        r#"{
            "id": "069a79f444e94726a5befca90e38aaf5",
            "name": "Notch",
            "skins": [
                {
                    "state": "INACTIVE",
                    "url": "https://textures.minecraft.net/texture/inactive",
                    "variant": "CLASSIC"
                },
                {
                    "state": "ACTIVE",
                    "url": "https://textures.minecraft.net/texture/skin",
                    "variant": "SLIM"
                }
            ],
            "capes": [
                {
                    "state": "ACTIVE",
                    "url": "https://textures.minecraft.net/texture/cape",
                    "alias": "vanilla"
                }
            ]
        }"#,
    )
    .unwrap();

    let textures = profile.official_textures();

    let skin = textures.skin.unwrap();
    assert_eq!(skin.url, "https://textures.minecraft.net/texture/skin");
    assert_eq!(skin.texture_model, MinecraftTextureModel::Slim);

    let cape = textures.cape.unwrap();
    assert_eq!(cape.url, "https://textures.minecraft.net/texture/cape");
    assert_eq!(cape.texture_model, MinecraftTextureModel::Default);
}

//! Integration tests covering preserved fork features on top of upstream v0.1.0-beta.3:
//! - local auth registration/login toggles & reserved `linuxdo_<digits>` usernames
//! - `PUT /api/v1/auth/password/local` for external-auth-linked users
//! - profile creation & rename limits, Mojang name reservation checks
//! - wardrobe skin editor `GET /me/wardrobe/textures/{id}` & `PUT /me/wardrobe/textures/{id}/content`
//! - `hasJoined` Mojang session forwarding requiring a bound Microsoft profile
//! - PCL2 `/user/closet` redirect to `/app/account/wardrobe`
#![expect(
    clippy::indexing_slicing,
    reason = "Test-only code: assertions index freshly built rows, JSON bodies and fixture buffers with known shapes."
)]

#[macro_use]
mod common;

use actix_web::{App, HttpResponse, HttpServer, http::header, test, web};
use aster_forge_db::clock::WaitBound;
use aster_yggdrasil::config::auth_runtime::{
    AUTH_ALLOW_LOCAL_LOGIN, AUTH_ALLOW_LOCAL_REGISTRATION,
};
use aster_yggdrasil::config::yggdrasil::{
    YGGDRASIL_MOJANG_NAME_CHECK_ENABLED, YGGDRASIL_MOJANG_PROFILE_API_BASE_URL,
};
use aster_yggdrasil::db::repository::minecraft_profile_repo;
use aster_yggdrasil::entities::{external_auth_provider, yggdrasil_session_forward_server};
use aster_yggdrasil::types::external_auth::{
    ExternalAuthAccountCreation, ExternalAuthProtocol, ExternalAuthProviderKind,
    StoredExternalAuthProviderOptions,
};
use aster_yggdrasil::types::yggdrasil::{
    MinecraftProfileSource, MinecraftTextureModel, YggdrasilSessionForwardEndpointKind,
    YggdrasilSessionForwardProviderKind,
};
use sea_orm::sea_query::{Alias, Query};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait};
use serde_json::Value;

fn png_64x64(rgba: [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let image = image::RgbaImage::from_pixel(64, 64, image::Rgba(rgba));
    let mut cursor = std::io::Cursor::new(&mut bytes);
    image
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("png should encode");
    bytes
}

fn multipart_png(boundary: &str, model: &str, png: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"skin.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(png);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[actix_web::test]
async fn local_auth_toggles_and_reserved_linuxdo_username_are_enforced() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let _admin = setup_admin!(app);

    // Reserved linuxdo_<digits> username rejected on local registration.
    let req = common::request::post()
        .uri("/api/v1/auth/register")
        .set_json(serde_json::json!({
            "username": "linuxdo_12345",
            "email": "reserved@example.com",
            "password": "password1234"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    // Normal user registers before toggles are disabled.
    let _user_token = register_user!(app, "localuser", "localuser@example.com", "password1234");

    // Disable local registration and local login.
    common::store_setting(&state, AUTH_ALLOW_LOCAL_REGISTRATION.key(), "false").await;
    common::store_setting(&state, AUTH_ALLOW_LOCAL_LOGIN.key(), "false").await;

    let req = common::request::get()
        .uri("/api/v1/auth/check")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["allow_local_registration"], false);
    assert_eq!(body["data"]["allow_local_login"], false);

    // Local registration now blocked.
    let req = common::request::post()
        .uri("/api/v1/auth/register")
        .set_json(serde_json::json!({
            "username": "blockedreg",
            "email": "blockedreg@example.com",
            "password": "password1234"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    // Local site login now blocked.
    let req = common::request::post()
        .uri("/api/v1/auth/login")
        .set_json(serde_json::json!({
            "identifier": "localuser",
            "password": "password1234"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    // Yggdrasil launcher authenticate still succeeds when site login is disabled.
    let req = common::request::post()
        .uri("/api/yggdrasil/authserver/authenticate")
        .set_json(serde_json::json!({
            "username": "localuser@example.com",
            "password": "password1234",
            "requestUser": false
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn external_auth_user_can_set_local_password_and_local_only_user_cannot() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let _admin = setup_admin!(app);

    let access = register_user!(app, "extpwduser", "extpwd@example.com", "password1234");

    // Local-only user without any external auth identity cannot call PUT /auth/password/local.
    let req = common::request::put()
        .uri("/api/v1/auth/password/local")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({
            "new_password": "new-launcher-password-1"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    // Link an external identity row for this account.
    let user = common::accounts::account_by_identifier(&state, "extpwduser")
        .await
        .expect("user should exist");
    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .expect("clock");
    let provider = external_auth_provider::ActiveModel {
        key: Set("linuxdo-test".to_string()),
        display_name: Set("Linux DO".to_string()),
        icon_url: Set(None),
        provider_kind: Set(ExternalAuthProviderKind::LinuxDo),
        protocol: Set(ExternalAuthProtocol::OAuth2),
        options: Set(StoredExternalAuthProviderOptions::empty()),
        issuer_url: Set(None),
        authorization_url: Set(Some(
            "https://connect.linux.do/oauth2/authorize".to_string(),
        )),
        token_url: Set(Some("https://connect.linux.do/oauth2/token".to_string())),
        userinfo_url: Set(Some("https://connect.linux.do/api/user".to_string())),
        client_id: Set("linuxdo-client".to_string()),
        sealed_client_secret: Set(None),
        scopes: Set("user".to_string()),
        enabled: Set(true),
        account_creation: Set(ExternalAuthAccountCreation::Immediate),
        subject_claim: Set(None),
        username_claim: Set(None),
        display_name_claim: Set(None),
        email_claim: Set(None),
        email_verified_claim: Set(None),
        groups_claim: Set(None),
        avatar_url_claim: Set(None),
        allowed_domains: Set(None),
        authoritative_domains: Set(None),
        trusted_tenant: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("linuxdo provider should insert");

    let backend = state.writer_db().get_database_backend();
    let insert = Query::insert()
        .into_table(Alias::new("aster_forge_external_auth_identities"))
        .columns([
            Alias::new("account_id"),
            Alias::new("provider_id"),
            Alias::new("identity_namespace"),
            Alias::new("subject"),
            Alias::new("email_snapshot"),
            Alias::new("display_name_snapshot"),
            Alias::new("created_at"),
            Alias::new("updated_at"),
            Alias::new("last_login_at"),
        ])
        .values_panic([
            user.id().into(),
            provider.id.into(),
            "https://connect.linux.do".into(),
            "42".into(),
            Option::<String>::None.into(),
            Some("extpwduser".to_string()).into(),
            now.into(),
            now.into(),
            Some(now).into(),
        ])
        .to_owned();
    state
        .writer_db()
        .execute_raw(backend.build(&insert))
        .await
        .expect("external identity should insert");

    // Now PUT /api/v1/auth/password/local succeeds and rotates the session.
    let req = common::request::put()
        .uri("/api/v1/auth/password/local")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({
            "new_password": "new-launcher-password-1"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(common::extract_cookie(&resp, "ygg-access").is_some());

    // Launcher can authenticate with the newly set local password.
    let req = common::request::post()
        .uri("/api/yggdrasil/authserver/authenticate")
        .set_json(serde_json::json!({
            "username": "extpwd@example.com",
            "password": "new-launcher-password-1",
            "requestUser": false
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn profile_limits_rename_limits_and_mojang_name_check_work() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
    let port = listener.local_addr().expect("addr should exist").port();
    let server = HttpServer::new(|| {
        App::new().route(
            "/users/profiles/minecraft/{name}",
            web::get().to(|path: web::Path<String>| async move {
                match path.as_str() {
                    "TakenOnMojang" => HttpResponse::Ok().json(serde_json::json!({
                        "id": "069a79f444e94726a5befca90e38aaf5",
                        "name": "TakenOnMojang"
                    })),
                    "UpstreamError" => HttpResponse::InternalServerError().finish(),
                    _ => HttpResponse::NoContent().finish(),
                }
            }),
        )
    })
    .workers(1)
    .listen(listener)
    .expect("mock mojang api should listen")
    .run();
    let handle = server.handle();
    tokio::spawn(server);

    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let _admin = setup_admin!(app);
    let access = register_user!(app, "limituser", "limituser@example.com", "password1234");

    // Enable Mojang name check against mock server.
    common::store_setting(&state, YGGDRASIL_MOJANG_NAME_CHECK_ENABLED.key(), "true").await;
    common::store_setting(
        &state,
        YGGDRASIL_MOJANG_PROFILE_API_BASE_URL.key(),
        &format!("http://127.0.0.1:{port}"),
    )
    .await;

    // Reserved by Mojang -> rejected.
    let req = common::request::post()
        .uri("/api/v1/me/minecraft-profiles")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "TakenOnMojang" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "minecraft_profile.name_reserved_by_mojang");

    // Mojang upstream error -> fails closed.
    let req = common::request::post()
        .uri("/api/v1/me/minecraft-profiles")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "UpstreamError" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "minecraft_profile.mojang_lookup_failed");

    // Reserved linuxdo_<digits> profile name rejected.
    let req = common::request::post()
        .uri("/api/v1/me/minecraft-profiles")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "linuxdo_999" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    // Free name succeeds and marks source as "local".
    let req = common::request::post()
        .uri("/api/v1/me/minecraft-profiles")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "FreeLocalOne" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let uuid = body["data"]["id"].as_str().expect("uuid").to_string();
    assert_eq!(body["data"]["source"], "local");

    // 2nd profile rejected by default limit (1).
    let req = common::request::post()
        .uri("/api/v1/me/minecraft-profiles")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "FreeLocalTwo" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "minecraft_profile.limit_exceeded");

    // First rename succeeds.
    let req = common::request::put()
        .uri(&format!("/api/v1/me/minecraft-profiles/{uuid}/name"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "RenamedOnce" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // Second rename blocked by default rename limit (1).
    let req = common::request::put()
        .uri(&format!("/api/v1/me/minecraft-profiles/{uuid}/name"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "name": "RenamedTwice" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "minecraft_profile.rename_limit_exceeded");

    handle.stop(true).await;
}

#[actix_web::test]
async fn wardrobe_skin_editor_get_and_in_place_content_replace_work() {
    let (state, _guard) = common::setup_with_isolated_storage().await;
    let app = create_test_app!(state.clone());
    let access = setup_admin!(app);

    let boundary = "----AsterSkinEditorBoundary";
    let png_v1 = png_64x64([20, 80, 140, 255]);
    let req = common::request::post()
        .uri("/api/v1/me/wardrobe/textures/skin")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .insert_header((
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        ))
        .set_payload(multipart_png(boundary, "", &png_v1))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let created: Value = test::read_body_json(resp).await;
    let texture_id = created["data"]["id"].as_i64().expect("texture id");
    let hash_v1 = created["data"]["hash"].as_str().expect("hash").to_string();
    assert_eq!(created["data"]["texture_type"], "skin");

    // GET single wardrobe texture.
    let req = common::request::get()
        .uri(&format!("/api/v1/me/wardrobe/textures/{texture_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let fetched: Value = test::read_body_json(resp).await;
    assert_eq!(fetched["data"]["id"], texture_id);
    assert_eq!(fetched["data"]["hash"], hash_v1);

    // PUT in-place content replacement with different PNG and slim model.
    let png_v2 = png_64x64([200, 40, 90, 255]);
    let req = common::request::put()
        .uri(&format!(
            "/api/v1/me/wardrobe/textures/{texture_id}/content"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .insert_header((
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        ))
        .set_payload(multipart_png(boundary, "slim", &png_v2))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let replaced: Value = test::read_body_json(resp).await;
    assert_eq!(replaced["data"]["id"], texture_id);
    assert_eq!(replaced["data"]["texture_model"], "slim");
    assert_ne!(replaced["data"]["hash"], hash_v1);
}

#[actix_web::test]
async fn has_joined_rejects_unbound_and_local_mojang_session_profiles() {
    let state = common::setup_with_memory_cache().await;
    let app = create_test_app!(state.clone());
    let _admin = setup_admin!(app);
    let admin = common::accounts::account_by_identifier(&state, "admin")
        .await
        .expect("admin should exist");

    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .expect("clock");
    let local_uuid = "66666666666666666666666666666666";
    minecraft_profile_repo::create_with_source(
        state.writer_db(),
        admin.id(),
        local_uuid,
        "LocalMojang",
        MinecraftProfileSource::Local,
        MinecraftTextureModel::Default,
        "skin,cape",
        now,
    )
    .await
    .expect("local profile should create");

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
    let port = listener.local_addr().expect("addr should exist").port();
    let server = HttpServer::new(move || {
        App::new().route(
            "/session/minecraft/hasJoined",
            web::get().to(
                |query: web::Query<std::collections::HashMap<String, String>>| async move {
                    let username = query.get("username").cloned().unwrap_or_default();
                    let id = if username == "LocalMojang" {
                        "66666666666666666666666666666666"
                    } else {
                        "55555555555555555555555555555555"
                    };
                    HttpResponse::Ok().json(serde_json::json!({
                        "id": id,
                        "name": username
                    }))
                },
            ),
        )
    })
    .workers(1)
    .listen(listener)
    .expect("mock session server should listen")
    .run();
    let handle = server.handle();
    tokio::spawn(server);

    let now = state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .expect("clock");
    yggdrasil_session_forward_server::ActiveModel {
        display_name: Set("mock mojang session".to_string()),
        provider_kind: Set(YggdrasilSessionForwardProviderKind::Remote),
        endpoint_kind: Set(YggdrasilSessionForwardEndpointKind::MojangSession),
        base_url: Set(Some(format!("http://127.0.0.1:{port}"))),
        enabled: Set(true),
        priority: Set(10),
        weight: Set(1),
        timeout_ms: Set(1500),
        texture_forward_enabled: Set(false),
        last_checked_at: Set(None),
        last_success_at: Set(None),
        last_failure_at: Set(None),
        last_failure_message: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("forward server should insert");

    for username in ["UnboundMojang", "LocalMojang"] {
        let req = common::request::get()
            .uri(&format!(
                "/api/yggdrasil/sessionserver/session/minecraft/hasJoined?username={username}&serverId=srv1"
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 204, "expected 204 for {username}");
    }

    handle.stop(true).await;
}

#[actix_web::test]
async fn pcl2_user_closet_redirects_to_app_wardrobe() {
    let state = common::setup().await;
    let app = create_test_app!(state);

    let req = common::request::get()
        .uri("/user/closet?from=pcl2")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/app/account/wardrobe?from=pcl2")
    );
}

use axum::http::StatusCode;
use serde_json::{Value, json};
use sf_core::{
    authz::{BuiltinRole, Permission, Principal},
    ids::{OrgId, TeamId, UserId},
};
use sf_db::ApiKeys;
use sqlx::Row;
use time::OffsetDateTime;

use crate::http::test_support::{RouteEnv, request, send_json, test_env};

const PASSWORD: &str = "correct-horse-battery";

async fn make_user(env: &RouteEnv, email: &str, role: BuiltinRole) -> (UserId, String) {
    let user = env
        .state
        .tenancy
        .create_user(email, email, false)
        .await
        .expect("creates user");
    env.state
        .tenancy
        .bind_role(env.org, None, Principal::User(user.id), role)
        .await
        .expect("binds role");
    let (_, key) = ApiKeys::new(env.db.clone())
        .create(env.org, Principal::User(user.id), "test", None, None)
        .await
        .expect("creates key");
    (user.id, key)
}

async fn scoped_key(env: &RouteEnv, user: UserId, permissions: Vec<Permission>) -> String {
    let (_, key) = ApiKeys::new(env.db.clone())
        .create(
            env.org,
            Principal::User(user),
            "scoped",
            Some(permissions),
            None,
        )
        .await
        .expect("creates scoped key");
    key
}

async fn audit_actions(env: &RouteEnv, org: OrgId) -> Vec<String> {
    sqlx::query_scalar("SELECT action FROM audit_events WHERE org_id = $1 ORDER BY id")
        .bind(org.as_uuid())
        .fetch_all(env.db.pool())
        .await
        .expect("reads audit actions")
}

async fn audit_count(env: &RouteEnv, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
        .bind(action)
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit actions")
}

async fn last_audit(env: &RouteEnv, org: OrgId) -> (String, String, Value) {
    let row = sqlx::query(
        "SELECT action, target, detail
         FROM audit_events
         WHERE org_id = $1
         ORDER BY id DESC
         LIMIT 1",
    )
    .bind(org.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("reads latest audit event");
    (
        row.try_get("action").expect("action"),
        row.try_get("target").expect("target"),
        row.try_get("detail").expect("detail"),
    )
}

async fn create_team(env: &RouteEnv, token: &str, name: &str) -> TeamId {
    let (status, body) = send_json(
        &env.state,
        "POST",
        "/v1/teams",
        Some(token),
        Some(&json!({"name": name})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {body}");
    body["id"]
        .as_str()
        .expect("team id")
        .parse::<TeamId>()
        .expect("team id parses")
}

async fn create_and_accept_invite(
    env: &RouteEnv,
    email: &str,
    role: &str,
    teams: Vec<TeamId>,
    display_name: &str,
) -> Value {
    let (status, invite) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({"email": email, "role": role, "teams": teams})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {invite}");
    let token = invite["token"].as_str().expect("invite token");
    let (status, accepted) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({
            "token": token,
            "display_name": display_name,
            "password": PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {accepted}");
    accepted
}

#[tokio::test]
async fn whoami_returns_signed_in_user_email_and_name() {
    let Some(env) = test_env().await else { return };
    let (status, whoami) =
        send_json(&env.state, "GET", "/v1/whoami", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK, "response was {whoami}");
    assert_eq!(
        whoami["user"],
        json!({"email": "owner@example.com", "name": "Owner"})
    );
}

#[tokio::test]
async fn member_routes_list_update_and_remove_with_audit() {
    let Some(env) = test_env().await else { return };
    let (status, body) =
        send_json(&env.state, "GET", "/v1/members", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK, "response was {body}");
    let members = body["members"].as_array().expect("members array");
    assert_eq!(members.len(), 3);
    let member = members
        .iter()
        .find(|row| row["user"] == env.member_user.to_string())
        .expect("member listed");
    assert_eq!(member["email"], "member@example.com");
    assert_eq!(member["display_name"], "Member");
    assert_eq!(member["org_role"], "member");
    assert_eq!(member["status"], "active");
    assert_eq!(member["teams"], json!([]));
    assert!(member["last_active"].is_null());

    let (status, _) = send_json(
        &env.state,
        "GET",
        "/v1/members",
        Some(&env.viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "GET",
        "/v1/members",
        Some(&env.member_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, updated) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        Some(&json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {updated}");
    assert_eq!(updated["org_role"], "admin");
    let (action, target, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "member.role_changed");
    assert_eq!(target, env.member_user.to_string());
    assert_eq!(detail, json!({"previous": "member", "role": "admin"}));

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.viewer_key),
        Some(&json!({"role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "member.removed");
    assert_eq!(target, env.member_user.to_string());
    assert_eq!(audit_count(&env, "member.removed").await, 1);

    let (status, body) =
        send_json(&env.state, "GET", "/v1/members", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK);
    let members = body["members"].as_array().expect("members array");
    assert!(
        !members
            .iter()
            .any(|row| row["user"] == env.member_user.to_string())
    );

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.other_user),
        Some(&env.owner_key),
        Some(&json!({"role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_json(
        &env.state,
        "GET",
        &format!("/v1/members/{}/access", env.other_user),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn last_owner_cannot_be_demoted_removed_or_lose_team_ownership() {
    let Some(env) = test_env().await else { return };
    let (status, body) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.owner_user),
        Some(&env.owner_key),
        Some(&json!({"role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "response was {body}");

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/members/{}", env.owner_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    let owners_team = create_team(&env, &env.owner_key, "owners").await;
    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{owners_team}/members/{}", env.owner_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": owners_team.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "DELETE",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.owner_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{owners_team}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{owners_team}/members/{}", env.owner_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn owner_guards_reject_admin_changes_and_self_promotion() {
    let Some(env) = test_env().await else { return };
    let (admin, admin_key) = make_user(&env, "admin@example.com", BuiltinRole::Admin).await;

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&admin_key),
        Some(&json!({"role": "owner"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.owner_user),
        Some(&admin_key),
        Some(&json!({"role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/members/{}", env.owner_user),
        Some(&admin_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&admin_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.owner_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&admin_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&admin_key),
        Some(&json!({"email": "new@example.com", "role": "owner"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{admin}"),
        Some(&admin_key),
        Some(&json!({"role": "owner"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let member_scoped = scoped_key(&env, env.member_user, vec![Permission::MembersManage]).await;
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&member_scoped),
        Some(&json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&member_scoped),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        Some(&json!({"role": "owner"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {body}");
    assert_eq!(body["org_role"], "owner");
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        Some(&json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(audit_count(&env, "member.role_changed").await, 3);
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events
         WHERE action = 'member.role_changed' AND detail->>'outcome' = 'denied'",
    )
    .fetch_one(env.db.pool())
    .await
    .expect("counts denied role changes");
    assert_eq!(denied, 1);
}

#[tokio::test]
async fn effective_access_reports_org_project_and_team_sources() {
    let Some(env) = test_env().await else { return };
    let (status, api) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "api", "name": "API"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {api}");
    let api_id = api["id"].as_str().expect("project id").to_owned();

    let (status, access) = send_json(
        &env.state,
        "GET",
        &format!("/v1/members/{}/access", env.member_user),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {access}");
    assert_eq!(
        access,
        json!({
            "user": env.member_user.to_string(),
            "org_role": "member",
            "projects": [
                {
                    "project_id": api_id,
                    "slug": "api",
                    "name": "API",
                    "role": "member",
                    "source": {"kind": "org_role"},
                },
                {
                    "project_id": env.project.to_string(),
                    "slug": "web",
                    "name": "Web",
                    "role": "member",
                    "source": {"kind": "org_role"},
                },
            ],
        })
    );

    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "project", "id": env.project.to_string()},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, access) = send_json(
        &env.state,
        "GET",
        &format!("/v1/members/{}/access", env.member_user),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        access,
        json!({
            "user": env.member_user.to_string(),
            "org_role": "member",
            "projects": [
                {
                    "project_id": api_id,
                    "slug": "api",
                    "name": "API",
                    "role": "member",
                    "source": {"kind": "org_role"},
                },
                {
                    "project_id": env.project.to_string(),
                    "slug": "web",
                    "name": "Web",
                    "role": "admin",
                    "source": {"kind": "project_binding"},
                },
            ],
        })
    );

    let (luis, _) = make_user(&env, "luis@example.com", BuiltinRole::Member).await;
    let platform = create_team(&env, &env.owner_key, "platform").await;
    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{platform}/members/{luis}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": platform.to_string()},
            "scope": {"kind": "project", "id": api_id},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, access) = send_json(
        &env.state,
        "GET",
        &format!("/v1/members/{luis}/access"),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        access,
        json!({
            "user": luis.to_string(),
            "org_role": "member",
            "projects": [
                {
                    "project_id": api_id,
                    "slug": "api",
                    "name": "API",
                    "role": "admin",
                    "source": {
                        "kind": "team",
                        "team_id": platform.to_string(),
                        "team_name": "platform",
                    },
                },
                {
                    "project_id": env.project.to_string(),
                    "slug": "web",
                    "name": "Web",
                    "role": "member",
                    "source": {"kind": "org_role"},
                },
            ],
        })
    );

    let data = create_team(&env, &env.owner_key, "data").await;
    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{data}/members/{luis}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": platform.to_string()},
            "scope": {"kind": "project", "id": api_id},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": data.to_string()},
            "scope": {"kind": "project", "id": api_id},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, access) = send_json(
        &env.state,
        "GET",
        &format!("/v1/members/{luis}/access"),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        access["projects"][0],
        json!({
            "project_id": api_id,
            "slug": "api",
            "name": "API",
            "role": "admin",
            "source": {
                "kind": "team",
                "team_id": data.to_string(),
                "team_name": "data",
            },
        })
    );
}

#[tokio::test]
async fn invites_are_single_use_expire_and_accept_existing_users() {
    let Some(env) = test_env().await else { return };
    let team = create_team(&env, &env.owner_key, "platform").await;
    let (status, invite) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({
            "email": "new@example.com",
            "role": "admin",
            "teams": [team.to_string()],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {invite}");
    let invite_id = invite["id"].as_str().expect("invite id").to_owned();
    assert!(invite_id.starts_with("inv_"));
    let token = invite["token"].as_str().expect("invite token").to_owned();
    assert!(token.starts_with("sfi_"));
    assert!(
        invite["accept_url"]
            .as_str()
            .expect("accept url")
            .contains(&token)
    );
    assert_eq!(invite["role"], "admin");
    assert_eq!(invite["teams"][0]["name"], "platform");
    let expires_at = OffsetDateTime::parse(
        invite["expires_at"].as_str().expect("expires_at"),
        &time::format_description::well_known::Rfc3339,
    )
    .expect("expires_at parses");
    assert!(expires_at > OffsetDateTime::now_utc() + time::Duration::days(6));
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "member.invited");
    assert_eq!(target, invite_id);

    let (status, listed) = send_json(
        &env.state,
        "GET",
        "/v1/invites",
        Some(&env.viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["invites"].as_array().expect("invites").len(), 1);
    assert!(!listed.to_string().contains(&token));
    assert!(listed["invites"][0].get("token").is_none());

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/invites/{invite_id}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "member.invite_revoked");
    assert_eq!(target, invite_id);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({
            "token": token,
            "display_name": "New",
            "password": PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, listed) =
        send_json(&env.state, "GET", "/v1/invites", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed, json!({"invites": []}));

    let accepted =
        create_and_accept_invite(&env, "new@example.com", "admin", vec![team], "New Person").await;
    assert_eq!(accepted["user"]["email"], "new@example.com");
    assert_eq!(accepted["user"]["display_name"], "New Person");
    assert_eq!(accepted["role"], "admin");
    assert_eq!(accepted["teams"][0]["name"], "platform");
    let new_user = accepted["user"]["id"]
        .as_str()
        .expect("user id")
        .parse::<UserId>()
        .expect("user id parses");
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "member.joined");
    assert_eq!(target, new_user.to_string());
    assert_eq!(audit_count(&env, "member.joined").await, 1);

    let (status, members) =
        send_json(&env.state, "GET", "/v1/members", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK);
    let listed = members["members"]
        .as_array()
        .expect("members")
        .iter()
        .find(|row| row["user"] == new_user.to_string())
        .expect("new member listed");
    assert_eq!(listed["org_role"], "admin");
    assert_eq!(listed["teams"][0]["name"], "platform");

    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/auth/login",
        None,
        Some(&json!({"email": "new@example.com", "password": PASSWORD})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, second) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({"email": "new@example.com", "role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let token = second["token"].as_str().expect("token");
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({"token": token, "display_name": "New", "password": "wrong-password"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, login) = send_json(
        &env.state,
        "POST",
        "/v1/auth/login",
        None,
        Some(&json!({"email": "new@example.com", "password": PASSWORD})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let login_token = login["token"].as_str().expect("login token");
    let (status, accepted) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        Some(login_token),
        Some(&json!({"token": token})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {accepted}");
    assert_eq!(accepted["role"], "viewer");
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({"token": token, "display_name": "New", "password": PASSWORD})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, expiring) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({"email": "late@example.com", "role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let expiring_id = expiring["id"].as_str().expect("id");
    sqlx::query("UPDATE invites SET expires_at = now() - interval '1 hour' WHERE id = $1")
        .bind(
            expiring_id
                .parse::<sf_db::InviteId>()
                .expect("invite id parses")
                .as_uuid(),
        )
        .execute(env.db.pool())
        .await
        .expect("expires invite");
    let (status, listed) =
        send_json(&env.state, "GET", "/v1/invites", Some(&env.owner_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed, json!({"invites": []}));
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({
            "token": expiring["token"].as_str().expect("token"),
            "display_name": "Late",
            "password": PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(audit_count(&env, "member.invited").await, 4);
    assert_eq!(audit_count(&env, "member.invite_revoked").await, 1);
    assert_eq!(audit_count(&env, "member.joined").await, 2);

    let (status, other_list) = send_json(
        &env.state,
        "GET",
        "/v1/invites",
        Some(&env.other_org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other_list, json!({"invites": []}));
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/invites/{invite_id}"),
        Some(&env.other_org_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn teams_crud_and_membership_are_org_scoped_and_audited() {
    let Some(env) = test_env().await else { return };
    let team = create_team(&env, &env.owner_key, "platform").await;
    let (action, target, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "team.created");
    assert_eq!(target, team.to_string());
    assert_eq!(detail, json!({"name": "platform"}));

    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/teams",
        Some(&env.owner_key),
        Some(&json!({"name": "platform"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/teams",
        Some(&env.member_key),
        Some(&json!({"name": "other"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) =
        send_json(&env.state, "GET", "/v1/teams", Some(&env.viewer_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["teams"][0]["id"], team.to_string());
    assert_eq!(body["teams"][0]["name"], "platform");
    assert_eq!(body["teams"][0]["members"], json!([]));

    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, target, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "team.member_added");
    assert_eq!(target, team.to_string());
    assert_eq!(detail, json!({"user": env.member_user.to_string()}));
    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(audit_count(&env, "team.member_added").await, 1);

    let (status, renamed) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/teams/{team}"),
        Some(&env.owner_key),
        Some(&json!({"name": "platform-team"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "platform-team");
    assert_eq!(renamed["members"], json!([env.member_user.to_string()]));
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "team.renamed");
    assert_eq!(target, team.to_string());

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, _, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "team.member_removed");
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let (status, other_team) = send_json(
        &env.state,
        "POST",
        "/v1/teams",
        Some(&env.other_org_key),
        Some(&json!({"name": "secret-team"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let other_team_id = other_team["id"].as_str().expect("id").to_owned();
    for (method, path, body) in [
        (
            "PATCH",
            format!("/v1/teams/{other_team_id}"),
            Some(json!({"name": "hacked"})),
        ),
        ("DELETE", format!("/v1/teams/{other_team_id}"), None),
        (
            "PUT",
            format!("/v1/teams/{other_team_id}/members/{}", env.member_user),
            None,
        ),
    ] {
        let (status, _) = send_json(
            &env.state,
            method,
            &path,
            Some(&env.owner_key),
            body.as_ref(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{team}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "team.deleted");
    assert_eq!(target, team.to_string());
}

#[tokio::test]
async fn role_bindings_crud_filter_and_audit() {
    let Some(env) = test_env().await else { return };
    let (status, api) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "api", "name": "API"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let api_id = api["id"].as_str().expect("id").to_owned();
    let team = create_team(&env, &env.owner_key, "platform").await;

    let (status, binding) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {binding}");
    assert!(binding["id"].as_str().expect("id").starts_with("rb_"));
    assert_eq!(
        binding["subject"],
        json!({"kind": "user", "id": env.member_user.to_string()})
    );
    assert_eq!(
        binding["scope"],
        json!({"kind": "org", "id": env.org.to_string()})
    );
    assert_eq!(binding["role"], "admin");
    let (action, target, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "role_binding.set");
    assert_eq!(target, binding["id"].as_str().expect("id"));
    assert_eq!(detail["role"], "admin");

    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": team.to_string()},
            "scope": {"kind": "project", "id": api_id},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(audit_count(&env, "role_binding.set").await, 2);

    let (status, filtered) = send_json(
        &env.state,
        "GET",
        "/v1/role-bindings?project=api",
        Some(&env.viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        filtered["role_bindings"].as_array().expect("array").len(),
        1
    );
    assert_eq!(filtered["role_bindings"][0]["subject"]["kind"], "team");
    assert_eq!(filtered["role_bindings"][0]["role"], "viewer");
    let (status, all) = send_json(
        &env.state,
        "GET",
        "/v1/role-bindings",
        Some(&env.viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["role_bindings"].as_array().expect("array").len(), 4);
    let (status, _) = send_json(
        &env.state,
        "GET",
        "/v1/role-bindings?project=missing",
        Some(&env.viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &env.state,
        "DELETE",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (action, _, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "role_binding.removed");
    assert_eq!(audit_count(&env, "role_binding.removed").await, 1);

    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.other_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "project", "id": env.other_project.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.member_user.to_string()},
            "scope": {"kind": "org", "id": env.other_org.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &env.state,
        "DELETE",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "user", "id": env.owner_user.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn projects_create_rename_archive_and_block_new_work() {
    let Some(env) = test_env().await else { return };
    let (status, project) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "api", "name": "API"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {project}");
    assert_eq!(project["slug"], "api");
    assert_eq!(project["name"], "API");
    let project_id = project["id"]
        .as_str()
        .expect("id")
        .parse::<sf_core::ids::ProjectId>()
        .expect("project id parses");
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "project.created");
    assert_eq!(target, project_id.to_string());

    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "api", "name": "Duplicate"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "Bad Slug", "name": "Bad"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.member_key),
        Some(&json!({"slug": "other", "name": "Other"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, renamed) = send_json(
        &env.state,
        "PATCH",
        "/v1/projects/api",
        Some(&env.owner_key),
        Some(&json!({"name": "API v2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "API v2");
    let (action, _, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "project.renamed");

    let session = env
        .create_session(env.org, project_id, env.owner_user, "Existing chat")
        .await;
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        "/v1/projects/secret",
        Some(&env.owner_key),
        Some(&json!({"name": "Hacked"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, archived) = send_json(
        &env.state,
        "POST",
        "/v1/projects/api/archive",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {archived}");
    assert!(archived["archived_at"].is_string());
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "project.archived");
    assert_eq!(target, project_id.to_string());
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects/api/archive",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(audit_count(&env, "project.archived").await, 1);

    let (status, listed) = send_json(
        &env.state,
        "GET",
        "/v1/projects",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = listed["projects"].as_array().expect("projects");
    assert!(!listed.iter().any(|row| row["slug"] == "api"));
    let (status, session_body) = send_json(
        &env.state,
        "GET",
        &format!("/v1/sessions/{}", session.id),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {session_body}");
    let (status, _) = send_json(
        &env.state,
        "GET",
        "/v1/projects/api/sessions",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects/api/sessions",
        Some(&env.owner_key),
        Some(&json!({"model": "anthropic/claude"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects/api/computers",
        Some(&env.owner_key),
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects/secret/archive",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn service_accounts_crud_keys_and_audit() {
    let Some(env) = test_env().await else { return };
    let (status, account) = send_json(
        &env.state,
        "POST",
        "/v1/service-accounts",
        Some(&env.owner_key),
        Some(&json!({"name": "bot"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {account}");
    let account_id = account["id"].as_str().expect("id").to_owned();
    assert_eq!(account["name"], "bot");
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "service_account.created");
    assert_eq!(target, account_id);

    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/service-accounts",
        Some(&env.owner_key),
        Some(&json!({"name": "bot"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send_json(
        &env.state,
        "GET",
        "/v1/service-accounts",
        Some(&env.member_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, listed) = send_json(
        &env.state,
        "GET",
        "/v1/service-accounts",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        listed["service_accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .any(|account| account["id"] == account_id.as_str())
    );

    let (status, renamed) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.owner_key),
        Some(&json!({"name": "bot-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "bot-2");
    let (action, _, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "service_account.updated");

    let (status, created_key) = send_json(
        &env.state,
        "POST",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&env.owner_key),
        Some(&json!({"name": "ci"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {created_key}");
    let key = created_key["key"].as_str().expect("key").to_owned();
    assert!(key.starts_with("sf_"));
    assert!(created_key["scopes"].is_null());
    let key_id = created_key["id"].as_str().expect("key id").to_owned();
    let (action, target, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "service_account.updated");
    assert_eq!(target, account_id);
    assert_eq!(detail["change"], "api_key.created");

    let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        whoami["principal"],
        json!({"kind": "service_account", "id": account_id})
    );
    assert!(whoami["user"].is_null());

    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "service_account", "id": account_id},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        whoami["permissions"],
        json!([
            "computers.view",
            "environments.view",
            "goals.view_all",
            "members.view",
            "memories.view",
            "policy.view",
            "pools.view",
            "sessions.view_all",
            "sessions.view_own",
            "usage.view_own",
        ])
    );

    let (status, listed_keys) = send_json(
        &env.state,
        "GET",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_keys["api_keys"].as_array().expect("keys").len(), 1);
    assert!(!listed_keys.to_string().contains(&key));
    assert!(listed_keys["api_keys"][0].get("key").is_none());

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/service-accounts/{account_id}/api-keys/{key_id}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, _, detail) = last_audit(&env, env.org).await;
    assert_eq!(action, "service_account.updated");
    assert_eq!(detail["change"], "api_key.revoked");
    let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.other_org_key),
        Some(&json!({"name": "hacked"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.other_org_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (action, target, _) = last_audit(&env, env.org).await;
    assert_eq!(action, "service_account.deleted");
    assert_eq!(target, account_id);
    let (status, listed) = send_json(
        &env.state,
        "GET",
        "/v1/service-accounts",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let accounts = listed["service_accounts"].as_array().expect("accounts");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["name"], "Default");
}

#[tokio::test]
async fn removing_member_revokes_keys_and_tokens_but_keeps_sessions_and_audit() {
    let Some(env) = test_env().await else { return };
    env.state
        .tenancy
        .set_password("member@example.com", PASSWORD)
        .await
        .expect("sets password");
    let (status, login) = send_json(
        &env.state,
        "POST",
        "/v1/auth/login",
        None,
        Some(&json!({"email": "member@example.com", "password": PASSWORD})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let login_token = login["token"].as_str().expect("login token").to_owned();
    let session = env
        .create_session(env.org, env.project, env.member_user, "Member chat")
        .await;
    let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&env.member_key), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&login_token), None).await;
    assert_eq!(status, StatusCode::OK);

    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&env.member_key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&login_token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let revoked_keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM api_keys
         WHERE org_id = $1 AND user_id = $2 AND revoked_at IS NOT NULL",
    )
    .bind(env.org.as_uuid())
    .bind(env.member_user.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("counts revoked keys");
    assert_eq!(revoked_keys, 1);
    let revoked_tokens: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM login_tokens
         WHERE org_id = $1 AND user_id = $2 AND revoked_at IS NOT NULL",
    )
    .bind(env.org.as_uuid())
    .bind(env.member_user.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("counts revoked tokens");
    assert_eq!(revoked_tokens, 1);

    let (status, body) = send_json(
        &env.state,
        "GET",
        &format!("/v1/sessions/{}", session.id),
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response was {body}");
    assert_eq!(body["id"], session.id.to_string());
    let actions = audit_actions(&env, env.org).await;
    assert_eq!(
        actions
            .iter()
            .filter(|action| *action == "member.removed")
            .count(),
        1
    );
    assert!(actions.iter().any(|action| action == "session.created"));
    assert!(actions.iter().any(|action| action == "api_key.created"));
}

#[tokio::test]
async fn every_listed_mutation_writes_one_audit_event_with_its_action() {
    let Some(env) = test_env().await else { return };
    let team = create_team(&env, &env.owner_key, "platform").await;
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/teams/{team}"),
        Some(&env.owner_key),
        Some(&json!({"name": "platform-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = request(
        &env.state,
        "PUT",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{team}/members/{}", env.member_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let (status, invite) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({"email": "joined@example.com", "role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let token = invite["token"].as_str().expect("token");
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/invites/accept",
        None,
        Some(&json!({
            "token": token,
            "display_name": "Joined",
            "password": PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let joined_user = audit_actions(&env, env.org).await;
    assert!(joined_user.contains(&"member.joined".to_owned()));
    let (status, second) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&env.owner_key),
        Some(&json!({"email": "revoked@example.com", "role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let second_id = second["id"].as_str().expect("id");
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/invites/{second_id}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/members/{}", env.member_user),
        Some(&env.owner_key),
        Some(&json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": team.to_string()},
            "scope": {"kind": "project", "id": env.project.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "DELETE",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": team.to_string()},
            "scope": {"kind": "project", "id": env.project.to_string()},
            "role": "viewer",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, account) = send_json(
        &env.state,
        "POST",
        "/v1/service-accounts",
        Some(&env.owner_key),
        Some(&json!({"name": "bot"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let account_id = account["id"].as_str().expect("id");
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.owner_key),
        Some(&json!({"name": "bot-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/service-accounts/{account_id}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects",
        Some(&env.owner_key),
        Some(&json!({"slug": "api", "name": "API"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        "/v1/projects/api",
        Some(&env.owner_key),
        Some(&json!({"name": "API 2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &env.state,
        "POST",
        "/v1/projects/api/archive",
        Some(&env.owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/members/{}", env.viewer_user),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = request(
        &env.state,
        "DELETE",
        &format!("/v1/teams/{team}"),
        Some(&env.owner_key),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let actions = audit_actions(&env, env.org).await;
    for expected in [
        "member.invited",
        "member.invite_revoked",
        "member.joined",
        "member.role_changed",
        "member.removed",
        "team.created",
        "team.renamed",
        "team.deleted",
        "team.member_added",
        "team.member_removed",
        "role_binding.set",
        "role_binding.removed",
        "service_account.created",
        "service_account.updated",
        "service_account.deleted",
        "project.created",
        "project.renamed",
        "project.archived",
    ] {
        assert!(
            actions.iter().any(|action| action == expected),
            "missing audit action {expected}: {actions:?}"
        );
    }
    assert_eq!(
        actions
            .iter()
            .filter(|action| *action == "member.invited")
            .count(),
        2
    );
    assert_eq!(
        actions
            .iter()
            .filter(|action| *action == "service_account.updated")
            .count(),
        1
    );
}

#[tokio::test]
async fn admin_cannot_invite_into_owner_granting_team() {
    let Some(env) = test_env().await else { return };
    let (_, admin_key) = make_user(&env, "admin-invite@example.com", BuiltinRole::Admin).await;
    let team = create_team(&env, &env.owner_key, "owners").await;
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "team", "id": team.to_string()},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&admin_key),
        Some(&json!({
            "email": "escalated@example.com",
            "role": "viewer",
            "teams": [team.to_string()],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");

    let (status, body) = send_json(
        &env.state,
        "POST",
        "/v1/invites",
        Some(&admin_key),
        Some(&json!({"email": "plain@example.com", "role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {body}");
}

#[tokio::test]
async fn admin_cannot_create_key_for_owner_bound_service_account() {
    let Some(env) = test_env().await else { return };
    let (_, admin_key) = make_user(&env, "admin-sa@example.com", BuiltinRole::Admin).await;
    let (status, account) = send_json(
        &env.state,
        "POST",
        "/v1/service-accounts",
        Some(&env.owner_key),
        Some(&json!({"name": "owner-bot"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {account}");
    let account_id = account["id"].as_str().expect("id").to_owned();
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "service_account", "id": account_id},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "owner",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send_json(
        &env.state,
        "POST",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&admin_key),
        Some(&json!({"name": "stolen"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");

    let (status, body) = send_json(
        &env.state,
        "POST",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&env.owner_key),
        Some(&json!({"name": "owner-issued"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {body}");
}

#[tokio::test]
async fn scoped_key_cannot_widen_service_account_key_scopes() {
    let Some(env) = test_env().await else { return };
    let (admin_user, _) = make_user(&env, "admin-scoped@example.com", BuiltinRole::Admin).await;
    let scoped = scoped_key(&env, admin_user, vec![Permission::ApiKeysManageAll]).await;
    let (status, account) = send_json(
        &env.state,
        "POST",
        "/v1/service-accounts",
        Some(&env.owner_key),
        Some(&json!({"name": "admin-bot"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {account}");
    let account_id = account["id"].as_str().expect("id").to_owned();
    let (status, _) = send_json(
        &env.state,
        "PUT",
        "/v1/role-bindings",
        Some(&env.owner_key),
        Some(&json!({
            "subject": {"kind": "service_account", "id": account_id},
            "scope": {"kind": "org", "id": env.org.to_string()},
            "role": "admin",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = send_json(
        &env.state,
        "POST",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&scoped),
        Some(&json!({"name": "inherited"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {created}");
    assert_eq!(created["scopes"], json!(["api_keys.manage_all"]));
    let key = created["key"].as_str().expect("key").to_owned();
    let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "response was {whoami}");
    assert_eq!(whoami["permissions"], json!(["api_keys.manage_all"]));

    let (status, body) = send_json(
        &env.state,
        "POST",
        &format!("/v1/service-accounts/{account_id}/api-keys"),
        Some(&scoped),
        Some(&json!({"name": "wide", "scopes": ["computers.manage"]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");
}

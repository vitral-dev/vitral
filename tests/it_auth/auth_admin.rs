//! `/admin/auth/*`: who gets in, reads, revoke, disable, reveal and the audit log.
//! Each test opens its own schema. Never prints tokens, passwords or full emails.
#![allow(clippy::await_holding_lock)]

use crate::support;

use serde_json::{Value, json};
use support::*;
use vitral::harness::{self, WsClient};

fn users_url(base: &str) -> String {
    format!("{base}/admin/auth/users")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn credential_matrix() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    seed_password_user(&server, "usr_a", "ana@x.test").await;
    let (_, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (_, read_key) = admin_key(&server, "reader", "data:read").await;
    let (_, write_key) = admin_key(&server, "editor", "data:write").await;
    let (revoked_id, revoked_key) = admin_key(&server, "old", "auth:admin").await;
    vitral::adminkeys::revoke(server.pool(), &revoked_id).await.unwrap();
    let vtk = vitral::apikeys::create(server.pool(), "server").await.unwrap();
    let vtk_tenant = vitral::apikeys::create_scoped(server.pool(), "tenant", Some("t1")).await.unwrap();
    let (_, native_access) = seed_session(&server, "usr_a", "refresh-test-matrix-0001").await;

    for token in [ADMIN, auth_key.as_str()] {
        let reply = get(&users_url(&base), token).await;
        assert_eq!(reply.status, 200, "{}", reply.text);
        assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"));
        assert!(reply.header("access-control-allow-origin").is_none());
        assert_eq!(reply.body["users"][0]["userId"], "usr_a");
        assert_eq!(reply.body["users"][0]["email"], "a\u{2022}\u{2022}\u{2022}@x\u{2022}\u{2022}\u{2022}.test");
        assert!(!reply.text.contains("ana@x.test"), "the email comes out masked");
    }
    for token in [read_key.as_str(), write_key.as_str()] {
        let reply = get(&users_url(&base), token).await;
        assert_eq!(reply.status, 403, "{}", reply.text);
        assert_eq!(reply.code(), "insufficient_scope");
        assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"));
    }
    for token in [
        vtk.plaintext.as_str(),
        vtk_tenant.plaintext.as_str(),
        native_access.as_str(),
        revoked_key.as_str(),
        "not-a-credential",
        "",
    ] {
        let reply = get(&users_url(&base), token).await;
        assert_eq!(reply.status, 401, "{}", reply.text);
        assert_eq!(reply.code(), "unauthorized");
        assert_eq!(reply.header("www-authenticate").as_deref(), Some("Bearer"));
    }
    let anonymous = send("GET", &users_url(&base), None, None, &[]).await;
    assert_eq!(anonymous.status, 401);
    for headers in [
        &[("origin", "https://app.test")][..],
        &[("sec-fetch-mode", "cors")][..],
        &[("sec-fetch-site", "same-origin")][..],
    ] {
        for token in [ADMIN, auth_key.as_str()] {
            let reply = send("GET", &users_url(&base), Some(token), None, headers).await;
            assert_eq!(reply.status, 403, "{headers:?} {}", reply.text);
            assert_eq!(reply.code(), "forbidden");
            assert!(reply.header("access-control-allow-origin").is_none());
        }
    }
    let preflight = send("OPTIONS", &users_url(&base), None, None, &[("origin", "https://app.test")]).await;
    assert!(preflight.header("access-control-allow-origin").is_none(), "no CORS");
    // An `auth:admin` key neither writes documents nor reads the rest of `/admin`.
    for url in [format!("{base}/admin/env"), format!("{base}/admin/admin-keys"), format!("{base}/admin/export")] {
        assert_eq!(get(&url, &auth_key).await.status, 401, "{url}");
    }
    server.shutdown().await;

    // Native auth off: 400 on every route, after the credential check.
    let (_scene, off) = start(None).await;
    let base = http_base(&off);
    let (_, off_key) = admin_key(&off, "console", "auth:admin").await;
    for (method, path) in vitral::auth_admin::ROUTES {
        let path = path.replace("{user_id}", "usr_a").replace("{session_id}", "sid1");
        let url = format!("{base}{path}");
        let body = (*method == "POST").then(|| b"{}".to_vec());
        let reply = send(method, &url, Some(&off_key), body, &[]).await;
        assert_eq!(reply.status, 400, "{method} {path}: {}", reply.text);
        assert_eq!(reply.code(), "native_off");
        let unauth = send(method, &url, Some("nothing"), None, &[]).await;
        assert_eq!(unauth.status, 401, "{method} {path}");
    }
    off.shutdown().await;

    // Without `VITRAL_ADMIN_TOKEN` the routes do not exist.
    remove_var("VITRAL_ADMIN_TOKEN");
    let (_scene, closed) = start_native().await;
    let base = http_base(&closed);
    let (_, closed_key) = admin_key(&closed, "console", "auth:admin").await;
    for (method, path) in vitral::auth_admin::ROUTES {
        let path = path.replace("{user_id}", "usr_a").replace("{session_id}", "sid1");
        let reply = send(method, &format!("{base}{path}"), Some(&closed_key), None, &[]).await;
        assert_eq!(reply.status, 404, "{method} {path}");
    }
    closed.shutdown().await;
}

#[tokio::test]
async fn list_pages_stably_and_email_filter_is_exact() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    // Users from each of the four tables.
    for (n, user) in ["u03", "u01", "u05", "U02", "u04", "u06", "u07"].iter().enumerate() {
        match n % 4 {
            0 => {
                sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
                    .bind(format!("p{n}@x.test"))
                    .bind(user)
                    .execute(pool)
                    .await
                    .unwrap();
            }
            1 => {
                sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, 'x')")
                    .bind(user)
                    .execute(pool)
                    .await
                    .unwrap();
            }
            2 => {
                sqlx::query("INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('github', $1, $2)")
                    .bind(format!("{n}00"))
                    .bind(user)
                    .execute(pool)
                    .await
                    .unwrap();
            }
            _ => {
                sqlx::query("INSERT INTO auth_users (user_id) VALUES ($1)").bind(user).execute(pool).await.unwrap();
            }
        }
    }
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ('ana@x.test', 'u05')")
        .execute(pool)
        .await
        .unwrap();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let url = match &cursor {
            None => format!("{}?limit=3", users_url(&base)),
            Some(cursor) => format!("{}?limit=3&cursor={cursor}", users_url(&base)),
        };
        let reply = get(&url, ADMIN).await;
        assert_eq!(reply.status, 200, "{}", reply.text);
        for user in reply.body["users"].as_array().unwrap() {
            seen.push(user["userId"].as_str().unwrap().to_string());
        }
        pages += 1;
        if pages == 1 {
            // A user added before the cursor does not shift the next page.
            sqlx::query("INSERT INTO auth_users (user_id) VALUES ('U00')").execute(pool).await.unwrap();
        }
        match reply.body["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, ["U02", "u01", "u03", "u04", "u05", "u06", "u07"], "C order, no repeats");

    let found = get(&format!("{}?email=ANA@X.TEST", users_url(&base)), ADMIN).await;
    assert_eq!(found.status, 200, "{}", found.text);
    let users = found.body["users"].as_array().unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["userId"], "u05");
    assert_eq!(users[0]["emailCount"], 1);
    for partial in ["ana@x.tes", "na@x.test"] {
        let none = get(&format!("{}?email={partial}", users_url(&base)), ADMIN).await;
        assert_eq!(none.body["users"], json!([]), "{partial}");
    }
    let by_id = get(&format!("{}?userId=u06", users_url(&base)), ADMIN).await;
    assert_eq!(by_id.body["users"][0]["userId"], "u06");
    for bad in ["limit=0", "limit=201", "limit=x", "cursor=nope", "other=1", "email=no-at-sign", "limit=3&limit=4"] {
        let reply = get(&format!("{}?{bad}", users_url(&base)), ADMIN).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text);
    }
    assert_eq!(get(&format!("{}?cursor=nope", users_url(&base)), ADMIN).await.code(), "invalid_cursor");
    let missing = get(&format!("{base}/admin/auth/users/nobody"), ADMIN).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.code(), "not_found");
    let bad_id = get(&format!("{base}/admin/auth/users/with%20space"), ADMIN).await;
    assert_eq!(bad_id.status, 400);
    assert_eq!(bad_id.code(), "invalid_request");
    server.shutdown().await;
}

async fn subscribed(server: &vitral::harness::TestServer, access: &str, id: &str) -> WsClient {
    let client = WsClient::connect_anonymous(&server.url).await.unwrap();
    client.authenticate(Some(access)).await.unwrap();
    let first = client.subscribe(id, "whoami", json!({})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    harness::settle_fanout(&server.engine, &client).await;
    client
}

fn closed(client: &WsClient, id: &str) -> bool {
    let last = client.messages(id).last().cloned().unwrap_or(Value::Null);
    last["type"] == "error" && last["message"] == "NOT_LOGGED_IN"
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn revoke_disable_enable_and_reveal() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_a", "ana@x.test").await;
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id, verified_at) VALUES ('ana.two@x.test', 'usr_a', now() + interval '1 second')")
        .execute(pool)
        .await
        .unwrap();
    let (key_id, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (sid_a, access_a) = seed_session(&server, "usr_a", "refresh-test-a-0001").await;
    let (sid_b, access_b) = seed_session(&server, "usr_a", "refresh-test-b-0001").await;
    let tab_a = subscribed(&server, &access_a, "a").await;
    let tab_b = subscribed(&server, &access_b, "b").await;
    let seen_b = tab_b.messages("b").len();

    // Detail and sessions.
    let detail = get(&format!("{base}/admin/auth/users/usr_a"), &auth_key).await;
    assert_eq!(detail.status, 200, "{}", detail.text);
    assert_eq!(detail.body["passwordKind"], "argon2id");
    assert_eq!(detail.body["activeSessions"], 2);
    assert_eq!(detail.body["emailCount"], 2);
    assert_eq!(detail.body["emails"].as_array().unwrap().len(), 2);
    assert!(!detail.text.contains("ana@x.test") && !detail.text.contains("$argon2id$"));
    let sessions = get(&format!("{base}/admin/auth/users/usr_a/sessions"), &auth_key).await;
    assert_eq!(sessions.status, 200, "{}", sessions.text);
    assert_eq!(sessions.body["sessions"].as_array().unwrap().len(), 2);

    // Revoke one: its subscription closes, the other stays open.
    let revoked = post(&format!("{base}/admin/auth/sessions/{sid_a}/revoke"), &auth_key, "{}").await;
    assert_eq!(revoked.status, 200, "{}", revoked.text);
    assert_eq!(revoked.body["revoked"], true);
    harness::settle_fanout(&server.engine, &tab_a).await;
    harness::settle_fanout(&server.engine, &tab_b).await;
    assert!(closed(&tab_a, "a"), "the revoked session did not get NOT_LOGGED_IN");
    assert_eq!(tab_b.messages("b").len(), seen_b, "the other session changed");
    let still = send("POST", &format!("{base}/api/query"), Some(&access_b), Some(br#"{"path":"whoami"}"#.to_vec()), &[]).await;
    assert_eq!(still.status, 200, "{}", still.text);
    let again = post(&format!("{base}/admin/auth/sessions/{sid_a}/revoke"), &auth_key, "{}").await;
    assert_eq!(again.body["revoked"], false);
    assert_eq!(post(&format!("{base}/admin/auth/sessions/nothing/revoke"), &auth_key, "{}").await.status, 404);
    assert_eq!(post(&format!("{base}/admin/auth/sessions/{sid_b}/revoke"), &auth_key, r#"{"x":1}"#).await.status, 400);
    let with_revoked = get(&format!("{base}/admin/auth/users/usr_a/sessions?includeRevoked=true"), &auth_key).await;
    let states: Vec<&str> = with_revoked.body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["state"].as_str().unwrap())
        .collect();
    assert_eq!(states.len(), 2);
    assert!(states.contains(&"revoked") && states.contains(&"active"));

    // Revoke all.
    let (_, _access_c) = seed_session(&server, "usr_a", "refresh-test-c-0001").await;
    let all = post(&format!("{base}/admin/auth/users/usr_a/sessions/revoke"), &auth_key, "").await;
    assert_eq!(all.status, 200, "{}", all.text);
    assert_eq!(all.body["revoked"], 2);
    harness::settle_fanout(&server.engine, &tab_b).await;
    assert!(closed(&tab_b, "b"));

    // Disable: sign-in fails, and so do the refresh and the subscription.
    let signed = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(signed.status, 200, "{}", signed.text);
    let live_refresh = signed.body["refreshToken"].as_str().unwrap().to_string();
    let live_access = signed.body["accessToken"].as_str().unwrap().to_string();
    let tab_d = subscribed(&server, &live_access, "d").await;
    let disabled = post(&format!("{base}/admin/auth/users/usr_a/disable"), &auth_key, "{}").await;
    assert_eq!(disabled.status, 200, "{}", disabled.text);
    assert_eq!(disabled.body["revokedSessions"], 1);
    let first_at = disabled.body["disabledAt"].as_str().unwrap().to_string();
    harness::settle_fanout(&server.engine, &tab_d).await;
    assert!(closed(&tab_d, "d"), "the live subscription did not close");
    let denied = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(denied.status, 401, "{}", denied.text);
    // Revoking deletes the session's refresh tokens: the refresh no longer exists (`invalid refresh`).
    let refreshed = refresh(&base, &live_refresh).await;
    assert_eq!(refreshed.status, 401);
    assert_eq!(refreshed.body["error"], "invalid refresh");
    let gone = send("POST", &format!("{base}/api/query"), Some(&live_access), Some(br#"{"path":"whoami"}"#.to_vec()), &[]).await;
    assert_eq!(gone.status, 401);
    assert!(gone.text.contains("NOT_LOGGED_IN"), "{}", gone.text);
    let twice = post(&format!("{base}/admin/auth/users/usr_a/disable"), &auth_key, "{}").await;
    assert_eq!(twice.body["disabledAt"].as_str().unwrap(), first_at, "the second disable keeps the timestamp");
    assert_eq!(twice.body["revokedSessions"], 0);
    let summary = get(&format!("{base}/admin/auth/users/usr_a"), &auth_key).await;
    assert_eq!(summary.body["disabledAt"].as_str().unwrap(), first_at);

    // Enable: sign-in works again, the old sessions do not come back.
    let enabled = post(&format!("{base}/admin/auth/users/usr_a/enable"), &auth_key, "{}").await;
    assert_eq!(enabled.status, 200, "{}", enabled.text);
    assert_eq!(enabled.body["disabledAt"], Value::Null);
    let open: i64 = count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_a' AND revoked_at IS NULL").await;
    assert_eq!(open, 0, "enabling does not restore sessions");
    let back = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(back.status, 200, "{}", back.text);
    assert_eq!(post(&format!("{base}/admin/auth/users/nobody/disable"), &auth_key, "{}").await.status, 404);
    assert_eq!(post(&format!("{base}/admin/auth/users/nobody/enable"), &auth_key, "{}").await.status, 404);

    // Reveal: audit first. Both addresses, in verification order.
    let before = count(pool, "SELECT count(*) FROM auth_audit WHERE meta->>'action' = 'reveal_email'").await;
    let revealed = post(&format!("{base}/admin/auth/users/usr_a/reveal-email"), &auth_key, "{}").await;
    assert_eq!(revealed.status, 200, "{}", revealed.text);
    assert_eq!(revealed.body["emails"], json!(["ana@x.test", "ana.two@x.test"]));
    let after = count(pool, "SELECT count(*) FROM auth_audit WHERE meta->>'action' = 'reveal_email'").await;
    assert_eq!(after, before + 1);
    // If the audit row cannot be written, no address comes out.
    sqlx::query(
        "ALTER TABLE auth_audit ADD CONSTRAINT test_no_reveal \
         CHECK (meta->>'action' IS DISTINCT FROM 'reveal_email') NOT VALID",
    )
    .execute(pool)
    .await
    .unwrap();
    let blocked = post(&format!("{base}/admin/auth/users/usr_a/reveal-email"), &auth_key, "{}").await;
    assert_eq!(blocked.status, 500, "{}", blocked.text);
    assert!(!blocked.text.contains("ana@x.test") && !blocked.text.contains("ana.two"));
    sqlx::query("ALTER TABLE auth_audit DROP CONSTRAINT test_no_reveal").execute(pool).await.unwrap();

    // Each action left its `admin_action` with the actor; none with the key name.
    let actions: Vec<(String, Value)> = sqlx::query_as::<_, (String, sqlx::types::Json<Value>)>(
        "SELECT meta->>'action', meta FROM auth_audit WHERE event = 'admin_action' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(action, meta)| (action, meta.0))
    .collect();
    let names: Vec<&str> = actions.iter().map(|(action, _)| action.as_str()).collect();
    assert_eq!(
        names,
        [
            "session_revoke",
            "session_revoke",
            "sessions_revoke_all",
            "user_disable",
            "user_disable",
            "user_enable",
            "reveal_email"
        ]
    );
    for (_, meta) in &actions {
        assert_eq!(meta["actor"], "vak");
        assert_eq!(meta["key_id"], key_id.as_str());
        assert!(meta.get("key_name").is_none());
    }
    assert_eq!(actions[2].1["count"], 2);
    assert_eq!(actions[6].1["count"], 2);
    assert_eq!(actions[6].1["via"], "admin_api");
    let revocations = count(pool, "SELECT count(*) FROM auth_audit WHERE event = 'revocation'").await;
    assert_eq!(revocations, 4);

    // The audit log via the API: filter by user and event, paginated with `before`.
    let page = get(&format!("{base}/admin/auth/audit?userId=usr_a&event=admin_action&limit=3"), &auth_key).await;
    assert_eq!(page.status, 200, "{}", page.text);
    let events = page.body["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["meta"]["action"], "reveal_email");
    let before = page.body["nextBefore"].as_i64().unwrap();
    let rest = get(&format!("{base}/admin/auth/audit?userId=usr_a&event=admin_action&before={before}"), &auth_key).await;
    assert_eq!(rest.body["events"].as_array().unwrap().len(), 4);
    assert_eq!(rest.body["nextBefore"], Value::Null);
    for bad in ["event=other", "limit=501", "before=x", "userId=with%20space"] {
        assert_eq!(get(&format!("{base}/admin/auth/audit?{bad}"), &auth_key).await.status, 400, "{bad}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn admin_token_recorded_as_actor() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    seed_password_user(&server, "usr_t", "tomas@x.test").await;
    let reply = post(&format!("{base}/admin/auth/users/usr_t/disable"), ADMIN, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let meta: sqlx::types::Json<Value> =
        sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'admin_action' ORDER BY id DESC LIMIT 1")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(meta.0, json!({"actor": "admin_token", "action": "user_disable", "count": 0}));
    server.shutdown().await;
}

#[tokio::test]
async fn disable_between_check_and_insert_leaves_no_session() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_r", "rita@x.test").await;
    let new = || vitral::auth_session::NewSession {
        user_id: "usr_r".into(),
        session_id: None,
        refresh_token: Some("refresh-test-race-0001".into()),
        device: Default::default(),
    };

    // Sign-in has already read `disabled_at` (null) and the disable commits before the insert: the
    // flag is set by the time `insert_new_session` runs, and it has no other check before that.
    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ('usr_r', now())")
        .execute(pool)
        .await
        .unwrap();
    let refused = vitral::auth_session::create_session_with(pool, new()).await.unwrap_err();
    assert_eq!(refused, vitral::auth_session::SessionErr::NotLoggedIn);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_r'").await, 0);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_refresh_tokens").await, 0);

    // Enabling brings nothing back from that attempt: there is no row and no valid refresh.
    let enabled = post(&format!("{base}/admin/auth/users/usr_r/enable"), ADMIN, "{}").await;
    assert_eq!(enabled.status, 200, "{}", enabled.text);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_r'").await, 0);
    let replay = refresh(&base, "refresh-test-race-0001").await;
    assert_eq!(replay.status, 401, "{}", replay.text);
    assert_eq!(replay.body["error"], "invalid refresh");

    // The disable that has not committed yet holds the `auth_users` row and, after it, the per-user
    // lock. An insert waiting on that lock sees the flag once it is released and does not insert.
    let mut disable = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth_users SET disabled_at = now() WHERE user_id = 'usr_r'")
        .execute(&mut *disable)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(7243006, $1)")
        .bind(vitral::mutate::tenant_key("usr_r"))
        .execute(&mut *disable)
        .await
        .unwrap();
    let racing = {
        let pool = pool.clone();
        tokio::spawn(async move { vitral::auth_session::create_session_with(&pool, new()).await.map(|_| ()) })
    };
    // Wait until the insert is blocked on the lock (without sleeping a fixed time).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting = count(
            pool,
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND classid = 7243006 AND NOT granted",
        )
        .await;
        if waiting > 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the insert never reached the lock");
        tokio::task::yield_now().await;
    }
    disable.commit().await.unwrap();
    assert_eq!(racing.await.unwrap().unwrap_err(), vitral::auth_session::SessionErr::NotLoggedIn);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_r'").await, 0);

    // Over HTTP, sign-in for a disabled user is still 401.
    let denied = sign_in(&base, "rita@x.test", PASSWORD).await;
    assert_eq!(denied.status, 401, "{}", denied.text);
    server.shutdown().await;
}

#[tokio::test]
async fn disable_and_revoke_all_return_200_if_sequencing_fails() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_n", "nora@x.test").await;
    let (_, access_a) = seed_session(&server, "usr_n", "refresh-test-sequence-a01").await;
    let (_, _access_b) = seed_session(&server, "usr_n", "refresh-test-sequence-b01").await;
    let tab = subscribed(&server, &access_a, "n").await;

    vitral::subscribe::test_fail_next_admin_settle();
    let all = post(&format!("{base}/admin/auth/users/usr_n/sessions/revoke"), ADMIN, "{}").await;
    assert_eq!(all.status, 200, "{}", all.text);
    assert_eq!(all.body["revoked"], 2);
    assert_eq!(all.header("cache-control").as_deref(), Some("no-store"));
    assert_eq!(
        count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_n' AND revoked_at IS NULL").await,
        0,
        "the revocation committed"
    );
    // `sequence_soon` catches up with the commits: the tab still gets NOT_LOGGED_IN.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        harness::settle_fanout(&server.engine, &tab).await;
        if closed(&tab, "n") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the subscription did not close");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let _ = seed_session(&server, "usr_n", "refresh-test-sequence-c01").await;
    vitral::subscribe::test_fail_next_admin_settle();
    let disabled = post(&format!("{base}/admin/auth/users/usr_n/disable"), ADMIN, "{}").await;
    assert_eq!(disabled.status, 200, "{}", disabled.text);
    assert_eq!(disabled.body["revokedSessions"], 1);
    assert!(disabled.body["disabledAt"].is_string());
    let flag = count(pool, "SELECT count(*) FROM auth_users WHERE user_id = 'usr_n' AND disabled_at IS NOT NULL").await;
    assert_eq!(flag, 1, "the disable committed");
    assert_eq!(
        count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = 'usr_n' AND revoked_at IS NULL").await,
        0
    );
    let actions = count(
        pool,
        "SELECT count(*) FROM auth_audit WHERE event = 'admin_action' AND meta->>'action' IN ('sessions_revoke_all', 'user_disable')",
    )
    .await;
    assert_eq!(actions, 2);
    // The hook fires once: the next action sequences normally.
    let again = post(&format!("{base}/admin/auth/users/usr_n/sessions/revoke"), ADMIN, "{}").await;
    assert_eq!(again.status, 200, "{}", again.text);
    server.shutdown().await;
}

fn lookup_rows(meta_action: &str) -> String {
    format!("SELECT count(*) FROM auth_audit WHERE event = 'admin_action' AND meta->>'action' = '{meta_action}'")
}

#[tokio::test]
async fn email_lookup_is_audited_and_stays_out_of_the_url() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_l", "lucia@x.test").await;
    let (key_id, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (_, read_key) = admin_key(&server, "reader", "data:read").await;
    let vtk = vitral::apikeys::create(server.pool(), "server").await.unwrap();
    let url = format!("{base}/admin/auth/users/lookup");

    let found = post(&url, &auth_key, r#"{"email":" LUCIA@x.test "}"#).await;
    assert_eq!(found.status, 200, "{}", found.text);
    assert_eq!(found.header("cache-control").as_deref(), Some("no-store"));
    assert_eq!(found.body["users"][0]["userId"], "usr_l");
    assert_eq!(found.body["users"][0]["email"], "l\u{2022}\u{2022}\u{2022}@x\u{2022}\u{2022}\u{2022}.test");
    assert_eq!(found.body["nextCursor"], Value::Null);
    assert!(!found.text.contains("lucia@x.test"), "the response is masked");
    let rows: Vec<(Option<String>, sqlx::types::Json<Value>)> = sqlx::query_as(
        "SELECT user_id, meta FROM auth_audit WHERE event = 'admin_action' AND meta->>'action' = 'lookup_email'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one row per lookup");
    assert_eq!(rows[0].0.as_deref(), Some("usr_l"));
    let meta = &rows[0].1.0;
    assert!(!meta.to_string().contains('@'), "the meta does not carry the address");
    assert_eq!(
        *meta,
        json!({"actor": "vak", "key_id": key_id, "action": "lookup_email", "found": true, "input": "body", "via": "admin_api"})
    );

    let missing = post(&url, &auth_key, r#"{"email":"nobody@x.test"}"#).await;
    assert_eq!(missing.status, 200, "{}", missing.text);
    assert_eq!(missing.body["users"], json!([]));
    let last: (Option<String>, sqlx::types::Json<Value>) = sqlx::query_as(
        "SELECT user_id, meta FROM auth_audit WHERE event = 'admin_action' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(last.0, None);
    assert_eq!(last.1.0["found"], false);
    assert_eq!(count(pool, &lookup_rows("lookup_email")).await, 2);

    // Bad bodies: 400 and no row.
    for bad in ["", "{}", r#"{"email":"no-at-sign"}"#, r#"{"email":"a@x.test","x":1}"#, r#"{"email":3}"#, "[]"] {
        let reply = post(&url, &auth_key, bad).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text);
        assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"));
    }
    assert_eq!(post(&format!("{url}?email=a@x.test"), &auth_key, r#"{"email":"lucia@x.test"}"#).await.status, 400);
    assert_eq!(count(pool, &lookup_rows("lookup_email")).await, 2);

    // Credentials: a data scope gets 403, a vtk_ key 401. Neither leaves a row.
    let denied = post(&url, &read_key, r#"{"email":"lucia@x.test"}"#).await;
    assert_eq!(denied.status, 403, "{}", denied.text);
    assert_eq!(denied.code(), "insufficient_scope");
    let wrong = post(&url, &vtk.plaintext, r#"{"email":"lucia@x.test"}"#).await;
    assert_eq!(wrong.status, 401, "{}", wrong.text);
    assert_eq!(count(pool, &lookup_rows("lookup_email")).await, 2);

    // The GET with `email=` still works (deprecated) and is audited too, with `input: "query"`.
    let legacy = get(&format!("{base}/admin/auth/users?email=lucia@x.test"), &auth_key).await;
    assert_eq!(legacy.status, 200, "{}", legacy.text);
    assert_eq!(legacy.body["users"][0]["userId"], "usr_l");
    let last: sqlx::types::Json<Value> =
        sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'admin_action' ORDER BY id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(last.0["action"], "lookup_email");
    assert_eq!(last.0["input"], "query");
    assert_eq!(count(pool, &lookup_rows("lookup_email")).await, 3);
    // Without `email`, the list is not audited.
    let _ = get(&format!("{base}/admin/auth/users"), &auth_key).await;
    assert_eq!(count(pool, &lookup_rows("lookup_email")).await, 3);

    // If the audit row is not written, 500 and no user.
    sqlx::query(
        "ALTER TABLE auth_audit ADD CONSTRAINT test_no_lookup \
         CHECK (meta->>'action' IS DISTINCT FROM 'lookup_email') NOT VALID",
    )
    .execute(pool)
    .await
    .unwrap();
    let blocked = post(&url, &auth_key, r#"{"email":"lucia@x.test"}"#).await;
    assert_eq!(blocked.status, 500, "{}", blocked.text);
    assert!(!blocked.text.contains("usr_l"));
    let blocked = get(&format!("{base}/admin/auth/users?email=lucia@x.test"), &auth_key).await;
    assert_eq!(blocked.status, 500, "{}", blocked.text);
    sqlx::query("ALTER TABLE auth_audit DROP CONSTRAINT test_no_lookup").execute(pool).await.unwrap();

    // A user whose id is `lookup` can still be read via `GET /admin/auth/users/lookup`.
    sqlx::query("INSERT INTO auth_users (user_id) VALUES ('lookup')").execute(pool).await.unwrap();
    let named = get(&url, &auth_key).await;
    assert_eq!(named.status, 200, "{}", named.text);
    assert_eq!(named.body["userId"], "lookup");
    server.shutdown().await;
}

/// The ways a string could leak: raw, URL-encoded, hex and the four base64 variants.
fn leaks(text: &str) -> Vec<String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let raw = text.as_bytes();
    vec![
        text.to_string(),
        form_urlencoded::byte_serialize(raw).collect::<String>(),
        raw.iter().map(|byte| format!("{byte:02x}")).collect(),
        STANDARD.encode(raw),
        STANDARD_NO_PAD.encode(raw),
        URL_SAFE.encode(raw),
        URL_SAFE_NO_PAD.encode(raw),
    ]
}

fn assert_hidden(label: &str, reply: &support::Reply, id: &str) {
    let dump = reply.dump();
    for form in leaks(id) {
        assert!(!dump.contains(&form), "{label}: the response carries the userId with @");
    }
    // A cursor is base64-encoded JSON: look inside it too.
    for cursor in [&reply.body["nextCursor"], &reply.body["continueCursor"]] {
        if let Some(text) = cursor.as_str() {
            use base64::Engine as _;
            if let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text) {
                assert!(!String::from_utf8_lossy(&bytes).contains(id), "{label}: the cursor carries the userId with @");
            }
        }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn user_id_with_at_sign_never_leaks_raw() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    // For the import at the end: the switch is read at startup.
    set_var("VITRAL_AUTH_IMPORT", "1");
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    let at = "mario.id@example.com";
    let enc = |text: &str| form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
    // C order: `a_before` < `mario.id@…` < `z_after`. With `limit=1` the '@' lands on a page boundary.
    seed_password_user(&server, "a_before", "before@x.test").await;
    sqlx::query("INSERT INTO auth_users (user_id) VALUES ($1), ('z_after')").bind(at).execute(pool).await.unwrap();
    let (sid, _) = seed_session(&server, at, "refresh-test-at-sign-0001").await;
    let (_, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;

    // The API: the list pages past the user with `@` without showing it.
    let mut seen = Vec::new();
    let mut user_ref: Option<String> = None;
    let mut cursor: Option<String> = None;
    loop {
        let url = match &cursor {
            None => format!("{base}/admin/auth/users?limit=1"),
            Some(cursor) => format!("{base}/admin/auth/users?limit=1&cursor={cursor}"),
        };
        let reply = get(&url, &auth_key).await;
        assert_eq!(reply.status, 200, "{}", reply.text);
        assert_hidden("users", &reply, at);
        let item = &reply.body["users"][0];
        if item["userId"].is_string() {
            assert!(item.get("userRef").is_none(), "a visible id carries no userRef: {item}");
        }
        seen.push(item["userId"].as_str().map(str::to_string).unwrap_or_else(|| {
            assert_eq!(item["userIdMasked"], "m\u{2022}\u{2022}\u{2022}@e\u{2022}\u{2022}\u{2022}.com");
            let handle = item["userRef"].as_str().expect("a hidden id carries userRef");
            assert!(handle.starts_with("~u."), "{handle}");
            user_ref = Some(handle.to_string());
            "<hidden>".into()
        }));
        match reply.body["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(seen, ["a_before", "<hidden>", "z_after"]);
    // The raw id in the path and in `userId=` still works; the response does not echo it.
    for url in [
        format!("{base}/admin/auth/users/{}", enc(at)),
        format!("{base}/admin/auth/users/{}/sessions?includeRevoked=true", enc(at)),
        format!("{base}/admin/auth/users?userId={}", enc(at)),
    ] {
        let reply = get(&url, &auth_key).await;
        assert_eq!(reply.status, 200, "{url}: {}", reply.text);
        assert_hidden(&url, &reply, at);
    }
    let detail = get(&format!("{base}/admin/auth/users/{}", enc(at)), &auth_key).await;
    assert_eq!(detail.body["userId"], Value::Null);
    assert_eq!(detail.body["activeSessions"], 1);
    // The list's `userRef` opens the same user on every route that takes an id.
    let user_ref = user_ref.expect("the list includes the hidden user");
    assert_eq!(detail.body["userRef"], user_ref.as_str(), "the handle is stable");
    let by_ref = get(&format!("{base}/admin/auth/users/{}", enc(&user_ref)), &auth_key).await;
    assert_eq!(by_ref.status, 200, "{}", by_ref.text);
    assert_hidden("detail ref", &by_ref, at);
    assert_eq!(by_ref.body["userRef"], user_ref.as_str());
    assert_eq!(by_ref.body["activeSessions"], 1);
    let sessions_ref = get(&format!("{base}/admin/auth/users/{}/sessions", enc(&user_ref)), &auth_key).await;
    assert_eq!(sessions_ref.status, 200, "{}", sessions_ref.text);
    assert_hidden("sessions ref", &sessions_ref, at);
    let listed = sessions_ref.body["sessions"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{}", sessions_ref.text);
    assert_eq!(listed[0]["id"], sid.as_str());
    let filtered_ref = get(&format!("{base}/admin/auth/users?userId={}", enc(&user_ref)), &auth_key).await;
    assert_eq!(filtered_ref.status, 200, "{}", filtered_ref.text);
    assert_eq!(filtered_ref.body["users"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_ref.body["users"][0]["userRef"], user_ref.as_str());
    // A handle that does not decrypt is just another id: 404.
    let forged_path = "~u.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let forged_ref = get(&format!("{base}/admin/auth/users/{forged_path}"), &auth_key).await;
    assert_eq!(forged_ref.status, 404, "{}", forged_ref.text);
    let forged_disable = post(&format!("{base}/admin/auth/users/{forged_path}/disable"), &auth_key, "{}").await;
    assert_eq!(forged_disable.status, 404, "{}", forged_disable.text);
    let disabled = post(&format!("{base}/admin/auth/users/{}/disable", enc(at)), &auth_key, "{}").await;
    assert_eq!(disabled.status, 200, "{}", disabled.text);
    assert_hidden("disable", &disabled, at);
    assert_eq!(disabled.body["revokedSessions"], 1);
    let disabled_ids = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT user_id FROM auth_users WHERE disabled_at IS NOT NULL ORDER BY user_id COLLATE \"C\"",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    assert_eq!(disabled_ids().await, [at]);
    // A write route, via `userRef`: it enables that user and nobody else.
    sqlx::query("UPDATE auth_users SET disabled_at = now() WHERE user_id = 'z_after'").execute(pool).await.unwrap();
    let enabled = post(&format!("{base}/admin/auth/users/{}/enable", enc(&user_ref)), &auth_key, "{}").await;
    assert_eq!(enabled.status, 200, "{}", enabled.text);
    assert_hidden("enable ref", &enabled, at);
    assert_eq!(disabled_ids().await, ["z_after"], "the handle enabled the hidden user and not its neighbour");
    sqlx::query("UPDATE auth_users SET disabled_at = NULL WHERE user_id = 'z_after'").execute(pool).await.unwrap();
    let revoked_ref = post(&format!("{base}/admin/auth/users/{}/sessions/revoke", enc(&user_ref)), &auth_key, "{}").await;
    assert_eq!(revoked_ref.status, 200, "{}", revoked_ref.text);
    assert_eq!(revoked_ref.body["revoked"], 0, "the disable already revoked the session");
    let audit = get(&format!("{base}/admin/auth/audit?userId={}", enc(at)), &auth_key).await;
    assert_eq!(audit.status, 200, "{}", audit.text);
    assert_hidden("audit", &audit, at);
    let events = audit.body["events"].as_array().unwrap();
    assert!(events.len() >= 2, "{}", audit.text);
    for event in events {
        assert_eq!(event["userId"], Value::Null);
        assert_eq!(event["userIdMasked"], "m\u{2022}\u{2022}\u{2022}@e\u{2022}\u{2022}\u{2022}.com");
        assert_eq!(event["userRef"], user_ref.as_str());
    }
    let audit_ref = get(&format!("{base}/admin/auth/audit?userId={}", enc(&user_ref)), &auth_key).await;
    assert_eq!(audit_ref.status, 200, "{}", audit_ref.text);
    assert_hidden("audit ref", &audit_ref, at);
    assert_eq!(audit_ref.body["events"], audit.body["events"], "the handle filters the same events");

    // The redacted view: masked cell, and an opaque row id that works for opening and filtering.
    let rows_url = format!("{base}/admin/data/tables/_auth.users/rows");
    let page = post(&rows_url, &auth_key, r#"{"limit":50}"#).await;
    assert_eq!(page.status, 200, "{}", page.text);
    assert_hidden("_auth.users", &page, at);
    let rows = page.body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let handle = rows[1]["id"].as_str().unwrap().to_string();
    assert_eq!(handle, user_ref, "the API and the data browser use the same handle");
    assert_eq!(rows[1]["cells"][0]["t"], "masked", "{}", page.text);
    assert_eq!(rows[0]["id"], "a_before");
    let again = post(&rows_url, &auth_key, r#"{"limit":50}"#).await;
    assert_eq!(again.body["rows"][1]["id"], handle.as_str(), "the handle is stable");
    let opened = get(&format!("{base}/admin/data/tables/_auth.users/rows/{}", enc(&handle)), &auth_key).await;
    assert_eq!(opened.status, 200, "{}", opened.text);
    assert_eq!(opened.body["id"], handle.as_str());
    assert_hidden("row", &opened, at);
    let by_raw = get(&format!("{base}/admin/data/tables/_auth.users/rows/{}", enc(at)), &auth_key).await;
    assert_eq!(by_raw.status, 200, "{}", by_raw.text);
    assert_eq!(by_raw.body["id"], handle.as_str());
    assert_hidden("row raw", &by_raw, at);
    let filtered = post(
        &rows_url,
        &auth_key,
        &json!({"limit": 50, "filters": [{"column": "id", "op": "eq", "value": handle}]}).to_string(),
    )
    .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text);
    assert_eq!(filtered.body["rows"].as_array().unwrap().len(), 1);
    let sessions = post(&format!("{base}/admin/data/tables/_auth.sessions/rows"), &auth_key, r#"{"limit":50}"#).await;
    assert_eq!(sessions.status, 200, "{}", sessions.text);
    assert_hidden("_auth.sessions", &sessions, at);
    let session_row = get(&format!("{base}/admin/data/tables/_auth.sessions/rows/{sid}"), &auth_key).await;
    assert_eq!(session_row.status, 200, "{}", session_row.text);
    assert_hidden("session row", &session_row, at);
    let by_user = post(
        &format!("{base}/admin/data/tables/_auth.sessions/rows"),
        &auth_key,
        &json!({"limit": 50, "filters": [{"column": "userId", "op": "eq", "value": handle}]}).to_string(),
    )
    .await;
    assert_eq!(by_user.status, 200, "{}", by_user.text);
    assert_eq!(by_user.body["rows"].as_array().unwrap().len(), 1);
    // A handle that does not decrypt is just another id: no row.
    let forged = get(&format!("{base}/admin/data/tables/_auth.users/rows/~u.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"), &auth_key).await;
    assert_eq!(forged.status, 404, "{}", forged.text);

    // Nor does the import: a conflict on that id does not quote it.
    let body = format!(
        "{{\"format\":\"vitral-auth-import\",\"version\":1}}\n{}\n",
        json!({"userId": at, "verifiedEmails": ["before@x.test"]})
    );
    let report = send("POST", &format!("{base}/admin/auth/import?dryRun=true"), Some(&auth_key), Some(body.into_bytes()), &[]).await;
    assert_eq!(report.status, 200, "{}", report.text);
    assert_eq!(report.body["totals"]["conflict"], 1, "{}", report.text);
    assert_hidden("import", &report, at);
    server.shutdown().await;
}

#[tokio::test]
async fn not_found_and_method_not_allowed_do_not_store() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let (_, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    // 405: a method the route does not have.
    for (method, path) in [
        ("POST", "/admin/auth/users"),
        ("DELETE", "/admin/auth/users/usr_a"),
        ("GET", "/admin/auth/import"),
        ("GET", "/admin/auth/users/usr_a/disable"),
        ("PUT", "/admin/auth/users/lookup"),
        ("GET", "/admin/data/tables/_auth.users/reveal"),
    ] {
        let reply = send(method, &format!("{base}{path}"), Some(&auth_key), None, &[]).await;
        assert_eq!(reply.status, 405, "{method} {path}");
        assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"), "{method} {path}");
    }
    // 404 for an unknown path under `/admin/auth/`, with or without a credential, nested too.
    let unknown = [
        ("GET", "/admin/auth/does-not-exist"),
        ("GET", "/admin/auth/users/usr_a/does-not-exist"),
        ("POST", "/admin/auth/users/usr_a/sessions/revoke/extra"),
        ("DELETE", "/admin/auth/a/b/c/d"),
    ];
    for (method, path) in unknown {
        for key in [Some(auth_key.as_str()), None] {
            let reply = send(method, &format!("{base}{path}"), key, None, &[]).await;
            assert_eq!(reply.status, 404, "{method} {path}");
            assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"), "{method} {path}");
            assert!(reply.text.is_empty(), "{method} {path}: {}", reply.text);
        }
    }
    // Outside `/admin/auth/` the catch-all touches nothing: the router's empty 404 stays. (With axum
    // 0.8 that 404 already carries `no-store`: the `mount` layer also wraps the default fallback
    // that `merge` inherits. The catch-all does not rely on that.)
    for path in ["/admin/does-not-exist", "/admin/authx/users", "/does-not-exist"] {
        let reply = send("GET", &format!("{base}{path}"), Some(&auth_key), None, &[]).await;
        assert_eq!(reply.status, 404, "{path}");
        assert!(reply.text.is_empty(), "{path}: {}", reply.text);
    }
    // The catch-all does not shadow a real route.
    let real = get(&format!("{base}/admin/auth/users"), &auth_key).await;
    assert_eq!(real.status, 200, "{}", real.text);
    server.shutdown().await;

    // An engine that started without the token: nothing is mounted, so everything is 404.
    remove_var("VITRAL_ADMIN_TOKEN");
    let (_scene, closed) = start_native().await;
    let base = http_base(&closed);
    let (_, closed_key) = admin_key(&closed, "auth-console", "auth:admin").await;
    for token in [closed_key.as_str(), ADMIN] {
        for (method, path) in vitral::auth_admin::ROUTES {
            let path = path.replace("{user_id}", "usr_a").replace("{session_id}", "sid1");
            let body = (*method == "POST").then(|| b"{}".to_vec());
            let reply = send(method, &format!("{base}{path}"), Some(token), body, &[]).await;
            assert_eq!(reply.status, 404, "{method} {path}");
            assert!(reply.text.is_empty(), "{method} {path}: {}", reply.text);
        }
        for (method, path) in unknown {
            let reply = send(method, &format!("{base}{path}"), Some(token), None, &[]).await;
            assert_eq!(reply.status, 404, "{method} {path}");
        }
        // The credential check refuses on its own too, with a 404 that is not stored.
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let refused = vitral::auth_admin::resolve_auth_admin(&closed.engine, &headers).await.unwrap_err();
        assert_eq!(refused.status(), 404);
        assert_eq!(refused.headers()["cache-control"], "no-store");
    }
    closed.shutdown().await;
}

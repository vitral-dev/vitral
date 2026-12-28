//! No admin route returns a secret. The test seeds a user with every factor, builds the
//! list of sentinels (in hex and base64 where it applies) and calls every route in
//! `auth_admin::ROUTES`, every route of the redacted view and the import (live, dry-run and
//! invalid lines that carry sentinels). Neither the body nor any header may carry a sentinel.
//! The two reveal responses may carry the addresses and nothing else.
#![allow(clippy::await_holding_lock, clippy::too_many_lines)]

use crate::support;

use std::collections::BTreeSet;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::*;
use webauthn_authenticator_rs::prelude::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{CreationChallengeResponse, Url};

const ORIGIN: &str = "https://app.test";
const USER_EMAIL: &str = "ana.factors@example.com";
const PENDING_EMAIL: &str = "pending@example.com";
const BA_EMAIL: &str = "better@example.com";
const GOOGLE_ID: &str = "108345678901234567890";
const GITHUB_ACCOUNT: u64 = 58323177;
/// A user id containing `@` (an app that uses the email as the id). It never appears raw in any response.
const AT_USER: &str = "id.with.at@example.com";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha_hex(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

#[derive(Default)]
struct Sentinels {
    secrets: BTreeSet<String>,
    emails: BTreeSet<String>,
}

impl Sentinels {
    fn text(&mut self, value: &str) {
        assert!(value.len() >= 8, "sentinel too short");
        self.secrets.insert(value.to_string());
    }

    /// The bytes in hex (lowercase and uppercase) and in the four base64 variants.
    fn bytes(&mut self, raw: &[u8]) {
        assert!(raw.len() >= 6, "sentinel too short");
        let lower = hex(raw);
        self.secrets.insert(lower.to_uppercase());
        self.secrets.insert(lower);
        for engine in [STANDARD.encode(raw), STANDARD_NO_PAD.encode(raw), URL_SAFE.encode(raw), URL_SAFE_NO_PAD.encode(raw)] {
            self.secrets.insert(engine);
        }
    }

    /// A plaintext secret and its SHA-256 hex (how tokens and codes are stored).
    fn hashed(&mut self, plain: &str) {
        self.text(plain);
        self.text(&sha_hex(plain));
    }

    /// A whole PHC string and each of its long segments (salt and hash).
    fn phc(&mut self, phc: &str) {
        self.text(phc);
        for part in phc.split('$').filter(|part| part.len() >= 16 && !part.contains('=')) {
            self.text(part);
        }
    }

    fn check(&self, label: &str, reply: &Reply, emails_allowed: bool) {
        let dump = reply.dump();
        for secret in &self.secrets {
            assert!(!dump.contains(secret.as_str()), "{label}: the response carries a secret");
        }
        if !emails_allowed {
            for email in &self.emails {
                assert!(!dump.contains(email.as_str()), "{label}: the response carries a full email");
            }
        }
    }
}

fn vector() -> (String, String) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_import/better_auth_scrypt.json");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let item = &fixture["vectors"][0];
    (item["password"].as_str().unwrap().into(), item["hash"].as_str().unwrap().into())
}

async fn job_code(pool: &sqlx::PgPool, email: &str) -> String {
    sqlx::query_scalar(
        "SELECT args->>'code' FROM jobs WHERE args->>'email' = $1 AND args->>'template' = 'verify_email' \
         ORDER BY run_at DESC LIMIT 1",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn body(value: Value) -> Option<Vec<u8>> {
    Some(value.to_string().into_bytes())
}

#[tokio::test]
async fn no_route_returns_secrets() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    set_var("VITRAL_AUTH_IMPORT", "1");
    let _github = GithubMock::start(GITHUB_ACCOUNT, "gh-unused@example.com").await;
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    let mut s = Sentinels::default();
    for email in [USER_EMAIL, PENDING_EMAIL, BA_EMAIL] {
        s.emails.insert(email.to_string());
    }

    // 1. Password via sign-up and verify (real argon2id PHC).
    let started = send("POST", &format!("{base}/auth/password/sign-up"), None, body(json!({"email": USER_EMAIL, "password": PASSWORD})), &[]).await;
    assert_eq!(started.status, 200, "{}", started.text);
    let code = job_code(pool, USER_EMAIL).await;
    let verified = send(
        "POST",
        &format!("{base}/auth/password/verify"),
        None,
        body(json!({"id": started.body["id"], "browserSecret": started.body["browserSecret"], "code": code})),
        &[],
    )
    .await;
    assert_eq!(verified.status, 200, "{}", verified.text);
    let access = verified.body["accessToken"].as_str().unwrap().to_string();
    s.text(&access);
    s.hashed(verified.body["refreshToken"].as_str().unwrap());
    let user: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(USER_EMAIL)
        .fetch_one(pool)
        .await
        .unwrap();
    let phc: String = sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = $1").bind(&user).fetch_one(pool).await.unwrap();
    s.phc(&phc);

    // 2. Google and GitHub via SQL.
    sqlx::query("INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('google', $1, $2), ('github', $3, $2)")
        .bind(GOOGLE_ID)
        .bind(&user)
        .bind(GITHUB_ACCOUNT.to_string())
        .execute(pool)
        .await
        .unwrap();

    // 3. Passkey with the software authenticator.
    let reg = send("POST", &format!("{base}/auth/passkey/register/start"), Some(&access), body(json!({})), &[("origin", ORIGIN)]).await;
    assert_eq!(reg.status, 200, "{}", reg.text);
    let creation: CreationChallengeResponse = serde_json::from_value(reg.body.clone()).unwrap();
    let mut token = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let credential = serde_json::to_value(token.do_registration(Url::parse(ORIGIN).unwrap(), creation).unwrap()).unwrap();
    let done = send(
        "POST",
        &format!("{base}/auth/passkey/register/complete"),
        Some(&access),
        body(json!({"id": reg.body["id"], "credential": credential})),
        &[],
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.text);
    let (cred_id, public_key): (Vec<u8>, sqlx::types::Json<Value>) =
        sqlx::query_as("SELECT credential_id, public_key FROM auth_passkeys WHERE user_id = $1")
            .bind(&user)
            .fetch_one(pool)
            .await
            .unwrap();
    s.bytes(&cred_id);
    let mut long_strings = Vec::new();
    collect_long(&public_key.0, &mut long_strings);
    assert!(!long_strings.is_empty(), "the public key has no long segment");
    for text in long_strings {
        s.text(&text);
    }

    // 4. TOTP via enroll and complete. Secret and ten backup codes.
    let enrolled = send("POST", &format!("{base}/auth/totp/enroll"), Some(&access), body(json!({})), &[]).await;
    assert_eq!(enrolled.status, 200, "{}", enrolled.text);
    let secret = enrolled.body["secret"].as_str().unwrap().to_string();
    s.text(&secret);
    s.text(enrolled.body["otpauthUri"].as_str().unwrap());
    let code = vitral::auth_totp::code_for_step_b32(&secret, now_step()).unwrap();
    let completed = send("POST", &format!("{base}/auth/totp/enroll/complete"), Some(&access), body(json!({"code": code})), &[]).await;
    assert_eq!(completed.status, 200, "{}", completed.text);
    let codes = completed.body["backupCodes"].as_array().unwrap();
    assert_eq!(codes.len(), 10);
    for item in codes {
        let code = item.as_str().unwrap();
        s.text(code);
        let hashes: Vec<String> = sqlx::query_scalar("SELECT code_hash FROM auth_backup_codes WHERE user_id = $1")
            .bind(&user)
            .fetch_all(pool)
            .await
            .unwrap();
        for hash in hashes {
            s.text(&hash);
        }
    }
    let (ct, nonce): (Vec<u8>, Vec<u8>) = sqlx::query_as("SELECT secret_ciphertext, secret_nonce FROM auth_totp WHERE user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    s.bytes(&ct);
    s.bytes(&nonce);
    let raw = base32_raw(&secret);
    s.bytes(&raw);

    // 5. Two sessions with known refresh tokens, an open MFA challenge, an email challenge and an OAuth request.
    let (sid_1, access_1) = seed_session(&server, &user, "refresh-sentinel-one-000000000001").await;
    let (_sid_2, access_2) = seed_session(&server, &user, "refresh-sentinel-two-000000000002").await;
    s.hashed("refresh-sentinel-one-000000000001");
    s.hashed("refresh-sentinel-two-000000000002");
    s.text(&access_1);
    s.text(&access_2);
    let mfa = sign_in(&base, USER_EMAIL, PASSWORD).await;
    assert_eq!(mfa.body["mfaRequired"], true, "{}", mfa.text);
    s.hashed(mfa.body["mfaToken"].as_str().unwrap());
    let pending = send("POST", &format!("{base}/auth/password/sign-up"), None, body(json!({"email": PENDING_EMAIL, "password": PASSWORD})), &[]).await;
    assert_eq!(pending.status, 200, "{}", pending.text);
    s.hashed(pending.body["browserSecret"].as_str().unwrap());
    let pending_code = job_code(pool, PENDING_EMAIL).await;
    s.hashed(&pending_code);
    let oauth = send("POST", &format!("{base}/auth/oauth/github/start"), None, body(json!({})), &[]).await;
    assert_eq!(oauth.status, 200, "{}", oauth.text);
    for key in ["state", "codeVerifier", "nonce"] {
        s.hashed(oauth.body[key].as_str().unwrap());
    }
    for sql in [
        "SELECT email_code_hash FROM auth_challenges",
        "SELECT browser_secret_hash FROM auth_challenges",
        "SELECT phc FROM auth_challenges WHERE phc IS NOT NULL",
        "SELECT token_hash FROM auth_refresh_tokens",
        "SELECT token_hash FROM auth_mfa_challenges",
        "SELECT state_hash FROM auth_oauth_requests",
        "SELECT verifier_hash FROM auth_oauth_requests",
        "SELECT nonce_hash FROM auth_oauth_requests",
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert!(!rows.is_empty(), "{sql}");
        for row in rows {
            if row.starts_with('$') {
                s.phc(&row);
            } else {
                s.text(&row);
            }
        }
    }
    // 5b. A user whose id contains `@`: a row in `auth_users`, a session and an audit row.
    sqlx::query("INSERT INTO auth_users (user_id) VALUES ($1)").bind(AT_USER).execute(pool).await.unwrap();
    let (at_sid, at_access) = seed_session(&server, AT_USER, "refresh-sentinel-at-sign-0000000003").await;
    s.hashed("refresh-sentinel-at-sign-0000000003");
    s.text(&at_access);
    vitral::auth_audit::append(pool, vitral::auth_audit::Event::SignInSuccess, Some(AT_USER), Some(at_sid.as_str()), &json!({}))
        .await
        .unwrap();
    s.emails.insert(AT_USER.to_string());
    s.bytes(AT_USER.as_bytes());
    let keys: Vec<Vec<u8>> = sqlx::query_scalar("SELECT private_key_ciphertext FROM auth_signing_keys").fetch_all(pool).await.unwrap();
    assert!(!keys.is_empty());
    for key in keys {
        s.bytes(&key);
    }
    s.text(TEST_MASTER_KEY);
    s.bytes(&vitral::envvars::parse_key(TEST_MASTER_KEY).unwrap());
    s.text(ADMIN);
    let (_, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    s.text(&auth_key);
    s.text(&sha_hex(&auth_key));

    // 6. A Better Auth user via the import.
    let (_, ba_hash) = vector();
    s.text(&ba_hash);
    let (salt, key) = ba_hash.split_once(':').unwrap();
    s.text(salt);
    s.text(key);
    s.bytes(salt.as_bytes());
    let ba_phc = vitral::auth_password::better_auth_to_phc(&ba_hash).unwrap();
    s.phc(&ba_phc);
    let import_body = format!(
        "{{\"format\":\"vitral-auth-import\",\"version\":1}}\n{}\n",
        json!({"userId": "usr_ba", "verifiedEmails": [BA_EMAIL], "password": {"format": "better-auth-scrypt", "hash": ba_hash}})
    );
    // Invalid lines that carry sentinels: a broken hash, one over the cost cap and an unknown field.
    let broken_line = format!("{{\"userId\":\"usr_x4\",\"oops\":\"{key}\"");
    let invalid_body = format!(
        "{{\"format\":\"vitral-auth-import\",\"version\":1}}\n{}\n{}\n{}\n{broken_line}\n",
        json!({"userId": "usr_x1", "verifiedEmails": ["x1@example.com"], "password": {"format": "better-auth-scrypt", "hash": format!("{ba_hash}00")}}),
        json!({"userId": "usr_x2", "verifiedEmails": ["x2@example.com"], "password": {"format": "phc", "hash": phc.replacen("m=19456", "m=999999", 1)}}),
        json!({"userId": "usr_x3", "verifiedEmails": [USER_EMAIL], "secret": secret, "nickname": access}),
    );
    s.text(&phc.replacen("m=19456", "m=999999", 1));
    s.emails.insert("x1@example.com".into());
    s.emails.insert("x2@example.com".into());

    // 7. Every route in `ROUTES`, plus the redacted view and the import.
    let mut covered: BTreeSet<(String, String)> = BTreeSet::new();
    let mut mark = |method: &str, path: &str| {
        covered.insert((method.to_string(), path.to_string()));
    };
    let enc = |text: &str| form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();

    let reply = get(&format!("{base}/admin/auth/users"), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("users", &reply, false);
    let reply = get(&format!("{base}/admin/auth/users?email={}", enc(USER_EMAIL)), &auth_key).await;
    assert_eq!(reply.body["users"][0]["userId"], user.as_str());
    assert_eq!(reply.body["users"][0]["totp"], "active");
    assert_eq!(reply.body["users"][0]["backupCodesLeft"], 10);
    assert_eq!(reply.body["users"][0]["passkeyCount"], 1);
    assert_eq!(reply.body["users"][0]["providers"], json!(["github", "google"]));
    s.check("users?email", &reply, false);
    mark("GET", "/admin/auth/users");

    let reply = post(&format!("{base}/admin/auth/users/lookup"), &auth_key, &json!({"email": USER_EMAIL}).to_string()).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.body["users"][0]["userId"], user.as_str());
    s.check("users/lookup", &reply, false);
    mark("POST", "/admin/auth/users/lookup");

    // The user with `@`: the list shows it masked; the detail and its sessions are requested
    // with the raw id in the path, and the response does not echo it.
    let reply = get(&format!("{base}/admin/auth/users?limit=200"), &auth_key).await;
    let masked: Vec<&Value> = reply.body["users"].as_array().unwrap().iter().filter(|item| item["userId"].is_null()).collect();
    assert_eq!(masked.len(), 1, "{}", reply.text);
    assert_eq!(masked[0]["userIdMasked"], "i\u{2022}\u{2022}\u{2022}@e\u{2022}\u{2022}\u{2022}.com");
    s.check("users with at sign", &reply, false);
    for url in [
        format!("{base}/admin/auth/users/{}", enc(AT_USER)),
        format!("{base}/admin/auth/users/{}/sessions?includeRevoked=true", enc(AT_USER)),
        format!("{base}/admin/auth/audit?userId={}", enc(AT_USER)),
    ] {
        let reply = get(&url, &auth_key).await;
        assert_eq!(reply.status, 200, "{url}: {}", reply.text);
        s.check("at sign", &reply, false);
    }

    let reply = get(&format!("{base}/admin/auth/users/{}", enc(&user)), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.body["passkeys"].as_array().unwrap().len(), 1);
    s.check("user", &reply, false);
    mark("GET", "/admin/auth/users/{user_id}");

    let reply = get(&format!("{base}/admin/auth/users/{}/sessions?includeRevoked=true", enc(&user)), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("sessions", &reply, false);
    mark("GET", "/admin/auth/users/{user_id}/sessions");

    let reply = get(&format!("{base}/admin/auth/audit?limit=500"), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("audit", &reply, false);
    mark("GET", "/admin/auth/audit");

    // The redacted view routes.
    let reply = get(&format!("{base}/admin/data/tables"), &auth_key).await;
    s.check("catalog", &reply, false);
    for table in ["_auth.users", "_auth.sessions"] {
        let reply = post(&format!("{base}/admin/data/tables/{table}/rows"), &auth_key, r#"{"limit":500}"#).await;
        assert_eq!(reply.status, 200, "{table}: {}", reply.text);
        s.check(table, &reply, false);
        let reply = post(&format!("{base}/admin/data/tables/{table}/count"), &auth_key, r#"{"mode":"exact"}"#).await;
        s.check(table, &reply, false);
    }
    let reply = get(&format!("{base}/admin/data/tables/_auth.users/rows/{}", enc(&user)), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("row", &reply, false);
    let reply = get(&format!("{base}/admin/data/tables/_auth.sessions/rows/{sid_1}"), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("session row", &reply, false);
    let reply = get(&format!("{base}/admin/data/tables/_auth.sessions/rows/{at_sid}"), &auth_key).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("session row at sign", &reply, false);
    let reply = post(
        &format!("{base}/admin/data/tables/_auth.users/reveal"),
        &auth_key,
        &json!({"id": user, "column": "email"}).to_string(),
    )
    .await;
    assert_eq!(reply.body, json!({"cell": USER_EMAIL}));
    s.check("data reveal", &reply, true);

    // The import: dry-run, live and invalid lines.
    for query in ["true", "false"] {
        let reply = send("POST", &format!("{base}/admin/auth/import?dryRun={query}"), Some(&auth_key), Some(import_body.clone().into_bytes()), &[]).await;
        assert_eq!(reply.status, 200, "{}", reply.text);
        assert_eq!(reply.body["totals"]["created"], 1);
        s.check("import", &reply, false);
    }
    let reply = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(&auth_key), Some(invalid_body.clone().into_bytes()), &[]).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.body["totals"]["invalid"], 4, "{}", reply.text);
    s.check("import invalid", &reply, false);
    let reply = send("POST", &format!("{base}/admin/auth/import?dryRun=true"), Some(&auth_key), Some(invalid_body.into_bytes()), &[]).await;
    s.check("import invalid dry", &reply, false);
    mark("POST", "/admin/auth/import");

    // The actions go last: they reveal, revoke and disable.
    let reply = post(&format!("{base}/admin/auth/users/{}/reveal-email", enc(&user)), &auth_key, "{}").await;
    assert_eq!(reply.body, json!({"emails": [USER_EMAIL]}));
    s.check("reveal", &reply, true);
    mark("POST", "/admin/auth/users/{user_id}/reveal-email");
    let reply = post(&format!("{base}/admin/auth/sessions/{sid_1}/revoke"), &auth_key, "{}").await;
    assert_eq!(reply.body, json!({"revoked": true}));
    s.check("revoke", &reply, false);
    mark("POST", "/admin/auth/sessions/{session_id}/revoke");
    let reply = post(&format!("{base}/admin/auth/users/{}/sessions/revoke", enc(&user)), &auth_key, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("revoke all", &reply, false);
    mark("POST", "/admin/auth/users/{user_id}/sessions/revoke");
    let reply = post(&format!("{base}/admin/auth/users/{}/disable", enc(&user)), &auth_key, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("disable", &reply, false);
    mark("POST", "/admin/auth/users/{user_id}/disable");
    let reply = post(&format!("{base}/admin/auth/users/{}/enable", enc(&user)), &auth_key, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    s.check("enable", &reply, false);
    mark("POST", "/admin/auth/users/{user_id}/enable");
    let reply = post(&format!("{base}/admin/auth/keys/emergency-rotate"), &auth_key, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    // The new key's stored form is a sentinel too: neither this reply nor the audit below has it.
    let (nonce, sealed): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT private_key_nonce, private_key_ciphertext FROM auth_signing_keys")
            .fetch_one(pool)
            .await
            .unwrap();
    s.bytes(&nonce);
    s.bytes(&sealed);
    s.check("emergency rotate", &reply, false);
    mark("POST", "/admin/auth/keys/emergency-rotate");

    // After the actions, the detail and the audit still carry no secrets.
    for url in [
        format!("{base}/admin/auth/users/{}", enc(&user)),
        format!("{base}/admin/auth/audit?limit=500"),
        format!("{base}/admin/auth/users/{}/sessions?includeRevoked=true", enc(&user)),
    ] {
        let reply = get(&url, &auth_key).await;
        s.check("after", &reply, false);
    }
    // Neither do errors: a bad credential, the wrong scope and a route with an odd id.
    let reply = get(&format!("{base}/admin/auth/users"), &access).await;
    s.check("401", &reply, false);
    let reply = get(&format!("{base}/admin/auth/users/{}", enc(USER_EMAIL)), &auth_key).await;
    assert_eq!(reply.status, 404);

    // The guard bites: a body or a header with a sentinel fails.
    assert!(s.secrets.len() > 60, "too few sentinels: {}", s.secrets.len());
    for planted in [s.secrets.iter().next().unwrap().clone(), secret.clone(), sha_hex(&auth_key)] {
        let in_body = Reply { status: 200, headers: Default::default(), text: format!("{{\"x\":\"{planted}\"}}"), body: Value::Null };
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.check("probe", &in_body, false)));
        assert!(caught.is_err(), "the guard missed a sentinel in the body");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-probe", planted.parse().unwrap());
        let in_header = Reply { status: 200, headers, text: String::new(), body: Value::Null };
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.check("probe", &in_header, false)));
        assert!(caught.is_err(), "the guard missed a sentinel in a header");
    }
    let with_email = Reply { status: 200, headers: Default::default(), text: USER_EMAIL.into(), body: Value::Null };
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.check("probe", &with_email, false))).is_err());
    s.check("probe", &with_email, true);

    // Inventory: every route in `ROUTES` had its case.
    let listed: BTreeSet<(String, String)> = vitral::auth_admin::ROUTES
        .iter()
        .map(|(method, path)| ((*method).to_string(), (*path).to_string()))
        .collect();
    assert_eq!(covered, listed, "a route in ROUTES has no case");
    server.shutdown().await;
}

fn collect_long(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) if text.len() >= 20 => out.push(text.clone()),
        Value::Array(items) if items.len() >= 16 && items.iter().all(Value::is_number) => {
            let joined: Vec<String> = items.iter().take(12).map(Value::to_string).collect();
            out.push(joined.join(","));
        }
        Value::Array(items) => items.iter().for_each(|item| collect_long(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_long(item, out)),
        _ => {}
    }
}

fn base32_raw(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for ch in text.bytes() {
        let idx = ALPHABET.iter().position(|item| *item == ch.to_ascii_uppercase()).unwrap() as u32;
        buf = (buf << 5) | idx;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    out
}

//! `/admin/keys` and `/admin/export`: the console creates the initial key and pulls the final
//! export from the running engine, without the CLI.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use vitral::harness::{self, TestServer, WsClient};

const ADMIN: &str = "admin-test-token-0123456789";

/// This binary's `VITRAL_BACKUP_DIR` folder: the export leaves its temp file there.
fn backup_dir() -> PathBuf {
    std::env::temp_dir().join(format!("vitral-admin-backups-{}", std::process::id()))
}

/// Once, before any engine starts: process variables are shared by the whole binary.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
        std::env::set_var("VITRAL_BACKUP_DIR", backup_dir());
    });
}

fn http_base(server: &TestServer) -> String {
    server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

async fn json_of(res: reqwest::Response) -> Value {
    res.text().await.unwrap().parse::<Value>().unwrap()
}

/// `POST /api/query` with a server key; returns the status code.
async fn api_query(http: &reqwest::Client, base: &str, key: &str) -> u16 {
    http.post(format!("{base}/api/query"))
        .bearer_auth(key)
        .body(
            json!({ "path": "listTasks", "args": { "tenantId": "A" }, "format": "json" })
                .to_string(),
        )
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn admin_keys_create_use_revoke() {
    init();
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server);
    let http = client();

    // No token or a wrong one: 401, with no body that gives anything away.
    let no = http.get(format!("{base}/admin/keys")).send().await.unwrap();
    assert_eq!(no.status(), 401);
    let bad = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth("x".repeat(ADMIN.len()))
        .body(json!({ "name": "intruder" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);
    // Not even a `vtk_` key gets through /admin.
    let harness_key = vitral::apikeys::create(server.pool(), "no-admin")
        .await
        .unwrap();
    let as_key = http
        .get(format!("{base}/admin/keys"))
        .bearer_auth(&harness_key.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(as_key.status(), 401);

    // Create: 201 with the plaintext, shown only once.
    let created = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": "console-initial" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    assert_eq!(created.headers()["cache-control"], "no-store");
    let created = json_of(created).await;
    let key = created["key"].as_str().unwrap().to_string();
    assert!(key.starts_with("vtk_") && key.len() == 4 + 64, "{created}");
    assert_eq!(created["name"], "console-initial");
    assert_eq!(created["prefix"].as_str().unwrap(), &key[..12]);
    let id = created["id"].as_str().unwrap().to_string();

    // A key created this way passes the HTTP API.
    assert_eq!(api_query(&http, &base, &key).await, 200);

    // Duplicate (active) name: 409. Invalid name or non-string tenant: 400.
    let dup = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": "console-initial" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 409);
    assert_eq!(json_of(dup).await["error"], vitral::apikeys::ERR_NAME_TAKEN);
    for body in [
        json!({ "name": "has space" }),
        json!({ "name": 7 }),
        json!({ "name": "ok", "tenant": 3 }),
        json!({ "name": "ok", "tenant": "" }),
    ] {
        let res = http
            .post(format!("{base}/admin/keys"))
            .bearer_auth(ADMIN)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400, "{body}");
    }
    let not_json = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(not_json.status(), 400);

    // With a tenant: it shows up in the list with its scope.
    let scoped = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": "only-t1", "tenant": "t1" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(scoped.status(), 201);
    let scoped_key = json_of(scoped).await["key"].as_str().unwrap().to_string();

    // The list: what `apikeys::list` returns, without hash or plaintext.
    let listed = http
        .get(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed = json_of(listed).await;
    let text = listed.to_string();
    assert!(
        !text.contains(&key) && !text.contains(&scoped_key),
        "the list does not include the plaintext: {text}"
    );
    assert!(!text.contains("hash"), "{text}");
    let keys = listed["keys"].as_array().unwrap();
    let initial = keys.iter().find(|k| k["id"] == id.as_str()).unwrap();
    assert_eq!(initial["name"], "console-initial");
    assert_eq!(initial["tenant"], Value::Null);
    assert_eq!(initial["revokedAt"], Value::Null);
    assert!(
        initial["createdAt"].is_string() && initial["project"].is_string(),
        "{initial}"
    );
    assert!(initial.get("key").is_none(), "{initial}");
    let t1 = keys.iter().find(|k| k["name"] == "only-t1").unwrap();
    assert_eq!(t1["tenant"], "t1");

    // Revoke by name: the next request with that key gets 401.
    let revoked = http
        .delete(format!("{base}/admin/keys/console-initial"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let revoked = json_of(revoked).await;
    assert_eq!(revoked["id"], id.as_str());
    let revoked_at = revoked["revokedAt"].as_str().unwrap().to_string();
    assert_eq!(api_query(&http, &base, &key).await, 401);
    // By name there is no active key anymore: 404. By id, again: same timestamp.
    let again = http
        .delete(format!("{base}/admin/keys/console-initial"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 404);
    let by_id = http
        .delete(format!("{base}/admin/keys/{id}"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(by_id.status(), 200);
    assert_eq!(json_of(by_id).await["revokedAt"], revoked_at.as_str());
    let missing = http
        .delete(format!("{base}/admin/keys/does-not-exist"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // Once revoked, the name can be reused (the `initial_key` step revokes and creates another).
    let renewed = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": "console-initial" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(renewed.status(), 201);
    let renewed_key = json_of(renewed).await["key"].as_str().unwrap().to_string();
    assert_ne!(renewed_key, key);
    assert_eq!(api_query(&http, &base, &renewed_key).await, 200);
    assert_eq!(api_query(&http, &base, &key).await, 401);
    server.shutdown().await;
}

/// Name → contents of each ZIP entry.
fn entries(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        out.insert(entry.name().to_string(), data);
    }
    out
}

/// What `vitral export` writes (the same function, over the same database).
async fn cli_export(server: &TestServer, tenant: Option<&str>) -> BTreeMap<String, Vec<u8>> {
    let path = std::env::temp_dir().join(format!("vitral-admin-cli-{}.zip", ulid::Ulid::new()));
    vitral::transfer::export(&server.engine, &path, tenant)
        .await
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    entries(&bytes)
}

fn leftovers() -> Vec<String> {
    match std::fs::read_dir(backup_dir()) {
        Ok(dir) => dir
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".export-"))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Locks `commits` in another transaction: the export stays waiting on its first read.
async fn hold_commits(server: &TestServer) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = server.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE commits IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Waits until the export's first read (`transfer::export`) is blocked by the `hold_commits`
/// lock: by then the export has already taken its turn.
async fn wait_blocked(server: &TestServer) {
    for _ in 0..200 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock' \
             AND query = 'SELECT max(num) FROM commits'",
        )
        .bind(server.schema())
        .fetch_one(server.pool())
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the export never reached the lock");
}

/// Waits until the engine releases the export (a new GET stops returning 409) and returns that ZIP.
async fn export_when_free(http: &reqwest::Client, base: &str) -> Vec<u8> {
    for _ in 0..200 {
        let res = http
            .get(format!("{base}/admin/export"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap();
        if res.status() == 200 {
            return res.bytes().await.unwrap().to_vec();
        }
        assert_eq!(res.status(), 409);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the export was never released");
}

#[tokio::test]
async fn admin_export_matches_cli_one_at_a_time_and_without_temp_files() {
    init();
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server);
    let http = client();
    let ws = WsClient::connect(&server.url).await.unwrap();
    for (i, (tenant, title)) in [("A", "one"), ("A", "two"), ("B", "three")]
        .iter()
        .enumerate()
    {
        let r = ws
            .mutate(
                &format!("m{i}"),
                "addTask",
                json!({ "tenantId": tenant, "title": title }),
            )
            .await
            .unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }

    let no = http
        .get(format!("{base}/admin/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(no.status(), 401);

    // The ZIP has the same contents as `vitral export` over the same database, both full and per tenant.
    let res = http
        .get(format!("{base}/admin/export"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/zip");
    assert_eq!(res.headers()["cache-control"], "no-store");
    let all = entries(&res.bytes().await.unwrap());
    assert!(
        all.contains_key("tables/tasks.jsonl")
            && all.contains_key("files.jsonl")
            && all.contains_key("meta.json")
    );
    assert_eq!(all, cli_export(&server, None).await);
    let res = http
        .get(format!("{base}/admin/export?tenant=A"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let only_a = entries(&res.bytes().await.unwrap());
    assert_eq!(only_a, cli_export(&server, Some("A")).await);
    assert_eq!(
        String::from_utf8_lossy(&only_a["tables/tasks.jsonl"])
            .lines()
            .count(),
        2
    );
    assert!(leftovers().is_empty(), "{:?}", leftovers());

    // A concurrent export gets 409; the first one finishes fine once the lock is released.
    let lock = hold_commits(&server).await;
    let first = {
        let (http, base) = (http.clone(), base.clone());
        tokio::spawn(async move {
            let res = http
                .get(format!("{base}/admin/export"))
                .bearer_auth(ADMIN)
                .send()
                .await
                .unwrap();
            (res.status().as_u16(), res.bytes().await.unwrap().to_vec())
        })
    };
    wait_blocked(&server).await;
    let second = http
        .get(format!("{base}/admin/export"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 409);
    assert_eq!(json_of(second).await["error"], "an export is already in progress");
    lock.rollback().await.unwrap();
    let (status, bytes) = first.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(entries(&bytes), all);

    // Cut off while the ZIP is being built: the engine finishes, deletes the temp file and releases its turn.
    let lock = hold_commits(&server).await;
    let cut = {
        let (http, base) = (http.clone(), base.clone());
        tokio::spawn(async move {
            let _ = http
                .get(format!("{base}/admin/export"))
                .bearer_auth(ADMIN)
                .send()
                .await;
        })
    };
    wait_blocked(&server).await;
    cut.abort();
    let _ = cut.await;
    lock.rollback().await.unwrap();
    assert_eq!(entries(&export_when_free(&http, &base).await), all);
    assert!(leftovers().is_empty(), "{:?}", leftovers());

    // Cut off mid-download (after the headers): nothing is left behind either.
    let res = http
        .get(format!("{base}/admin/export"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(
        leftovers().is_empty(),
        "the temp file is deleted once sending starts: {:?}",
        leftovers()
    );
    let mut stream = res.bytes_stream();
    let _ = stream.next().await;
    drop(stream);
    assert_eq!(entries(&export_when_free(&http, &base).await), all);
    assert!(leftovers().is_empty(), "{:?}", leftovers());

    let _ = std::fs::remove_dir_all(backup_dir());
    server.shutdown().await;
}

/// `/admin/sql-readers`: the console creates, lists, opens access for, and revokes SQL readers.
#[tokio::test]
async fn admin_sql_readers() {
    init();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlread");
    let server = TestServer::start(&dir, false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let name = format!("a{}", ulid::Ulid::new().to_string().to_ascii_lowercase());

    let res = http.get(format!("{base}/admin/sql-readers")).send().await.unwrap();
    assert_eq!(res.status(), 401);
    let res = http
        .post(format!("{base}/admin/sql-readers"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": name, "tenants": ["t1"], "allowedIps": ["203.0.113.5"], "connections": 2 }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    assert_eq!(res.headers()["cache-control"], "no-store");
    let created = json_of(res).await;
    let role = created["role"].as_str().unwrap().to_string();
    assert!(role.ends_with(&name), "{created}");
    assert_eq!(created["password"].as_str().unwrap().len(), 64);
    assert_eq!(created["allowedIps"], json!(["203.0.113.5/32"]));
    assert_eq!(created["tenants"], json!(["t1"]));

    let again = http
        .post(format!("{base}/admin/sql-readers"))
        .bearer_auth(ADMIN)
        .body(json!({ "name": name }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 409);
    for bad in [json!({ "name": "Bad" }), json!({ "name": "ok", "allowedIps": ["x"] }), json!({ "name": "ok", "tenants": [1] })] {
        let res = http.post(format!("{base}/admin/sql-readers")).bearer_auth(ADMIN).body(bad.to_string()).send().await.unwrap();
        assert_eq!(res.status(), 400, "{bad}");
    }

    let res = http
        .put(format!("{base}/admin/sql-readers/{name}/allowed-ips"))
        .bearer_auth(ADMIN)
        .body(json!({ "allowedIps": ["198.51.100.0/24"] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(json_of(res).await["allowedIps"], json!(["198.51.100.0/24"]));

    let listed = json_of(http.get(format!("{base}/admin/sql-readers")).bearer_auth(ADMIN).send().await.unwrap()).await;
    let readers = listed["readers"].as_array().unwrap();
    assert_eq!(readers.len(), 1, "{listed}");
    assert_eq!(readers[0]["role"], role.as_str());
    assert!(readers[0].get("password").is_none());
    assert_eq!(readers[0]["login"], true);
    assert!(listed["hardening"]["status"].as_str().is_some(), "{listed}");
    assert!(listed["hardening"]["missing"].is_array(), "{listed}");

    let res = http.delete(format!("{base}/admin/sql-readers/{name}")).bearer_auth(ADMIN).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let res = http.delete(format!("{base}/admin/sql-readers/{name}")).bearer_auth(ADMIN).send().await.unwrap();
    assert_eq!(res.status(), 404);

    let read = vitral::sqlread::read_schema(server.schema());
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}

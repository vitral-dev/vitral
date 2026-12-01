//! SQL door: TLS required, readers only, only from their own networks, and Postgres checks the password.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::{Connection as _, PgConnection};
use vitral::harness::{TestServer, WsClient};
use vitral::sqldoor::{Door, DoorConfig};
use vitral::sqlread;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn unique() -> String {
    format!("d{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

async fn through_door(port: u16, user: &str, password: &str, database: &str, ssl: PgSslMode) -> Result<PgConnection, String> {
    through_door_with(port, user, password, database, ssl, None).await
}

async fn through_door_with(
    port: u16,
    user: &str,
    password: &str,
    database: &str,
    ssl: PgSslMode,
    startup: Option<&[(&str, &str)]>,
) -> Result<PgConnection, String> {
    let mut opts = PgConnectOptions::new()
        .host("127.0.0.1")
        .port(port)
        .username(user)
        .password(password)
        .database(database)
        .ssl_mode(ssl);
    if let Some(pairs) = startup {
        opts = opts.options(pairs.iter().copied());
    }
    tokio::time::timeout(Duration::from_secs(10), PgConnection::connect_with(&opts))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|err| err.to_string())
}

/// A door whose catalog is never reached: `Door::new` connects lazily, so no Postgres is needed
/// as long as no connection gets past TLS.
async fn door_without_postgres() -> (u16, tokio::sync::watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let config = DoorConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: "127.0.0.1:1".into(),
        catalog_url: "postgres://nobody@127.0.0.1:1/postgres".into(),
        cert_path: fixture("sqldoor/cert.pem"),
        key_path: fixture("sqldoor/key.pem"),
        max_connections: 16,
        startup_timeout: Duration::from_secs(5),
        cache_ttl: Duration::ZERO,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let door: Arc<Door> = Door::new(config).await.unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(door.serve(listener, rx));
    (port, stop, serving)
}

fn startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec(); // protocol 3.0
    for (key, value) in [("user", user), ("database", database)] {
        body.extend_from_slice(key.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut raw = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    raw.extend_from_slice(&body);
    raw
}

#[tokio::test]
async fn startup_without_tls_gets_error_and_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (port, stop, serving) = door_without_postgres().await;

    // StartupMessage in cleartext, no SSLRequest.
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.write_all(&startup_message("app1_bi", "app1")).await.unwrap();
    let mut reply = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut reply))
        .await
        .expect("the door must close the connection after the error");
    assert!(read.is_ok(), "the door must close with FIN, not RST: {read:?} after {reply:?}");
    // A single ErrorResponse ('E', length, fields) and then EOF: no handshake.
    assert_eq!(reply.first(), Some(&b'E'), "{reply:?}");
    let len = u32::from_be_bytes([reply[1], reply[2], reply[3], reply[4]]) as usize;
    assert_eq!(len + 1, reply.len(), "nothing may follow the error: {reply:?}");
    let text = String::from_utf8_lossy(&reply[5..]);
    assert!(text.contains("SFATAL\0"), "{text}");
    assert!(text.contains("C28000\0"), "{text}");
    assert!(text.contains("TLS"), "{text}");

    // SSLRequest: the door answers 'S' and waits for the TLS handshake.
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]).await.unwrap();
    let mut answer = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer, b"S");
    drop(tcp);

    let _ = stop.send(true);
    let _ = serving.await;
}

#[tokio::test]
async fn door_lets_through_only_readers_from_their_networks() {
    let server = TestServer::start(&fixture("sqlread"), false).await.unwrap();
    let pool = server.pool().clone();
    let registry = server.engine.registry_snapshot();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c
        .mutate("a", "addDeal", json!({"tenantId": "t1", "doc": {"title": "A", "amount": 1, "won": true, "stage": "open", "meta": {"source": "x"}}}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");

    let local = sqlread::create_reader(&pool, &registry, &unique(), None, &["127.0.0.1".into()], 2).await.unwrap();
    let far = sqlread::create_reader(&pool, &registry, &unique(), None, &["10.0.0.0/8".into()], 2).await.unwrap();
    let database = local.database.clone();

    let url = std::env::var("DATABASE_URL").unwrap();
    let pg = PgConnectOptions::from_str(&url).unwrap();
    let config = DoorConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("{}:{}", pg.get_host(), pg.get_port()),
        catalog_url: url.clone(),
        cert_path: fixture("sqldoor/cert.pem"),
        key_path: fixture("sqldoor/key.pem"),
        max_connections: 16,
        startup_timeout: Duration::from_secs(5),
        cache_ttl: Duration::ZERO,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let door: Arc<Door> = Door::new(config).await.unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(door.serve(listener, rx));

    // Reader from its own network, over TLS: reads the views.
    let mut conn = through_door(port, &local.role, &local.password, &database, PgSslMode::Require).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM deals").fetch_one(&mut conn).await.unwrap();
    assert_eq!(n, 1);
    drop(conn);

    // `options` (and any startup SET) is rejected: a reader cannot switch off its limits this way.
    let err = through_door_with(
        port,
        &local.role,
        &local.password,
        &database,
        PgSslMode::Require,
        Some(&[("statement_timeout", "0")]),
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("startup parameter not allowed") && err.contains("options"),
        "{err}"
    );

    // Without TLS: rejected.
    let err = through_door(port, &local.role, &local.password, &database, PgSslMode::Disable).await.unwrap_err();
    assert!(err.contains("TLS"), "{err}");
    // Wrong password: the door lets it through and Postgres rejects it.
    let err = through_door(port, &local.role, "wrong", &database, PgSslMode::Require).await.unwrap_err();
    assert!(err.contains("password authentication failed"), "{err}");
    // Reader from another network, a role that is not a reader, another database: same denial.
    for (user, db) in [(far.role.as_str(), database.as_str()), (pg.get_username(), database.as_str()), (local.role.as_str(), "postgres")] {
        let err = through_door(port, user, "x", db, PgSslMode::Require).await.unwrap_err();
        assert!(err.contains("access denied"), "{user}@{db}: {err}");
    }

    // Opening up the far reader's network lets it through on the next connection.
    sqlread::set_reader_ips(&pool, &far.role, &["127.0.0.0/8".into()]).await.unwrap();
    let mut conn = through_door(port, &far.role, &far.password, &database, PgSslMode::Require).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM deals").fetch_one(&mut conn).await.unwrap();
    assert_eq!(n, 1);
    drop(conn);

    // Revoked: no longer gets through.
    sqlread::revoke_reader(&pool, &local.role).await.unwrap();
    let err = through_door(port, &local.role, &local.password, &database, PgSslMode::Require).await.unwrap_err();
    assert!(err.contains("access denied"), "{err}");

    sqlread::revoke_reader(&pool, &far.role).await.unwrap();
    let _ = stop.send(true);
    let _ = serving.await;
    let read = sqlread::read_schema(server.schema());
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&url).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}

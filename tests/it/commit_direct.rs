//! Direct batch (no route): insert, patch with unset, replace, delete, version, schema,
//! indexes, search, and notifying a subscription. Import is left untouched.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlx::{Postgres, Transaction};
use vitral::anno::Change;
use vitral::db::Session;
use vitral::direct::{self, DirectOp, WriteErr, WriteOut};
use vitral::harness::{TestServer, WsClient};
use vitral::mutate::{DirectErr, DirectFut, DirectWork};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/commit_direct")
}

fn set_of(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

fn note(id: &str, title: &str, body: Option<&str>, status: &str) -> Value {
    let mut doc = json!({
        "id": id,
        "tenantId": "t",
        "title": title,
        "status": status,
    });
    if let Some(body) = body {
        doc["body"] = json!(body);
    }
    doc
}

async fn apply(server: &TestServer, ops: &[DirectOp]) -> Result<WriteOut, WriteErr> {
    direct::apply_writes(&server.engine, "notes", ops).await
}

async fn stored(server: &TestServer, id: &str) -> Option<(Value, i64)> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT data::text, version FROM documents WHERE table_name = 'notes' AND id = $1",
    )
    .bind(id)
    .fetch_optional(server.pool())
    .await
    .unwrap();
    row.map(|(text, version)| (serde_json::from_str(&text).unwrap(), version))
}

async fn commits(server: &TestServer) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM commits")
        .fetch_one(server.pool())
        .await
        .unwrap()
}

async fn index_key(server: &TestServer, id: &str) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT key FROM index_entries WHERE table_name = 'notes' AND index_name = 'by_status' AND doc_id = $1",
    )
    .bind(id)
    .fetch_one(server.pool())
    .await
    .unwrap()
}

async fn search_hits(server: &TestServer, id: &str, word: &str) -> bool {
    sqlx::query_scalar(
        "SELECT coalesce(bool_or(tsv @@ plainto_tsquery('spanish', $2)), false) \
         FROM search_index WHERE table_name = 'notes' AND id = $1 AND field = 'title'",
    )
    .bind(id)
    .bind(word)
    .fetch_one(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn writes_insert_patch_unset_replace_and_delete() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let inserted = apply(
        &server,
        &[DirectOp::Insert {
            document: note("n1", "manzana", Some("hola"), "open"),
        }],
    )
    .await
    .unwrap();
    assert_eq!(inserted.results, vec![vitral::direct::OpResult { id: "n1".into(), version: 1 }]);
    let (data, version) = stored(&server, "n1").await.unwrap();
    assert_eq!(version, 1);
    assert_eq!(data["body"], "hola");
    assert_eq!(data["title"], "manzana");

    let patched = apply(
        &server,
        &[DirectOp::Patch {
            id: "n1".into(),
            expected_version: Some(1),
            set: set_of(json!({"status": "done", "title": "naranja"})),
            unset: vec!["body".into()],
        }],
    )
    .await
    .unwrap();
    assert_eq!(patched.results[0].version, 2);
    let (data, version) = stored(&server, "n1").await.unwrap();
    assert_eq!(version, 2);
    assert_eq!(data["status"], "done");
    assert_eq!(data["title"], "naranja");
    assert!(data.get("body").is_none(), "unset removes the field: {data}");
    assert_eq!(data["id"], "n1");
    assert_eq!(data["tenantId"], "t");

    let replaced = apply(
        &server,
        &[DirectOp::Replace {
            id: "n1".into(),
            expected_version: Some(2),
            document: json!({"title": "limon", "status": "open"}),
        }],
    )
    .await
    .unwrap();
    assert_eq!(replaced.results[0].version, 3);
    let (data, _) = stored(&server, "n1").await.unwrap();
    assert_eq!(data["title"], "limon");
    assert_eq!(data["status"], "open");
    assert!(data.get("body").is_none());
    assert_eq!(data["id"], "n1");
    assert_eq!(data["tenantId"], "t");

    let deleted = apply(
        &server,
        &[DirectOp::Delete {
            id: "n1".into(),
            expected_version: Some(3),
        }],
    )
    .await
    .unwrap();
    assert_eq!(deleted.results[0].version, 3);
    assert!(stored(&server, "n1").await.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn version_mismatch_aborts_batch() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    apply(
        &server,
        &[
            DirectOp::Insert { document: note("a", "one", None, "open") },
            DirectOp::Insert { document: note("b", "two", Some("note"), "open") },
        ],
    )
    .await
    .unwrap();
    let before = commits(&server).await;
    let err = apply(
        &server,
        &[
            DirectOp::Patch {
                id: "a".into(),
                expected_version: Some(1),
                set: set_of(json!({"title": "changed"})),
                unset: vec![],
            },
            DirectOp::Patch {
                id: "b".into(),
                expected_version: Some(99),
                set: set_of(json!({"title": "no"})),
                unset: vec![],
            },
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        WriteErr::VersionConflict { op_index: 1, current_version: 1 },
        "{err:?}"
    );
    let (a, va) = stored(&server, "a").await.unwrap();
    assert_eq!(va, 1);
    assert_eq!(a["title"], "one");
    let (b, vb) = stored(&server, "b").await.unwrap();
    assert_eq!(vb, 1);
    assert_eq!(b["title"], "two");
    assert_eq!(b["body"], "note");
    assert_eq!(commits(&server).await, before);
    server.shutdown().await;
}

#[tokio::test]
async fn replace_does_not_change_id_or_tenant() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    apply(
        &server,
        &[DirectOp::Insert { document: note("n1", "manzana", Some("hola"), "open") }],
    )
    .await
    .unwrap();
    let before = commits(&server).await;

    let id_err = apply(
        &server,
        &[DirectOp::Replace {
            id: "n1".into(),
            expected_version: Some(1),
            document: json!({"id": "other", "tenantId": "t", "title": "x", "status": "open"}),
        }],
    )
    .await
    .unwrap_err();
    assert_eq!(
        id_err,
        WriteErr::ImmutableField { op_index: 0, field: "id" },
        "{id_err:?}"
    );

    let tenant_err = apply(
        &server,
        &[DirectOp::Replace {
            id: "n1".into(),
            expected_version: Some(1),
            document: json!({"id": "n1", "tenantId": "other", "title": "x", "status": "open"}),
        }],
    )
    .await
    .unwrap_err();
    assert_eq!(
        tenant_err,
        WriteErr::ImmutableField { op_index: 0, field: "tenantId" },
        "{tenant_err:?}"
    );

    let unset_err = apply(
        &server,
        &[DirectOp::Patch {
            id: "n1".into(),
            expected_version: Some(1),
            set: Map::new(),
            unset: vec!["tenantId".into()],
        }],
    )
    .await
    .unwrap_err();
    assert_eq!(
        unset_err,
        WriteErr::ImmutableField { op_index: 0, field: "tenantId" },
        "{unset_err:?}"
    );

    let (data, version) = stored(&server, "n1").await.unwrap();
    assert_eq!(version, 1);
    assert_eq!(data["id"], "n1");
    assert_eq!(data["tenantId"], "t");
    assert_eq!(data["title"], "manzana");
    assert_eq!(commits(&server).await, before);
    server.shutdown().await;
}

#[tokio::test]
async fn schema_rejects_batch() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    apply(
        &server,
        &[DirectOp::Insert { document: note("n1", "manzana", Some("hola"), "open") }],
    )
    .await
    .unwrap();
    let before = commits(&server).await;
    let err = apply(
        &server,
        &[
            DirectOp::Insert { document: note("n2", "pera", None, "open") },
            DirectOp::Patch {
                id: "n1".into(),
                expected_version: Some(1),
                set: Map::new(),
                unset: vec!["title".into()],
            },
        ],
    )
    .await
    .unwrap_err();
    match err {
        WriteErr::Schema { op_index, message } => {
            assert_eq!(op_index, 1);
            assert!(message.contains("missing field title"), "{message}");
        }
        other => panic!("expected schema, got {other:?}"),
    }
    assert!(stored(&server, "n2").await.is_none(), "the batch insert was not kept");
    let (data, version) = stored(&server, "n1").await.unwrap();
    assert_eq!(version, 1);
    assert_eq!(data["title"], "manzana");
    assert_eq!(commits(&server).await, before);

    let bad = apply(
        &server,
        &[DirectOp::Patch {
            id: "n1".into(),
            expected_version: Some(1),
            set: set_of(json!({"status": "nope"})),
            unset: vec![],
        }],
    )
    .await
    .unwrap_err();
    match bad {
        WriteErr::Schema { op_index, message } => {
            assert_eq!(op_index, 0);
            assert!(message.contains("notes.status"), "{message}");
        }
        other => panic!("expected schema, got {other:?}"),
    }
    assert_eq!(stored(&server, "n1").await.unwrap().0["status"], "open");
    server.shutdown().await;
}

#[tokio::test]
async fn indexes_and_search_follow_the_document() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    apply(
        &server,
        &[DirectOp::Insert {
            document: note("n1", "manzana", Some("hola"), "open"),
        }],
    )
    .await
    .unwrap();
    let (data, _) = stored(&server, "n1").await.unwrap();
    let open_key = index_key(&server, "n1").await;
    assert_eq!(open_key, vitral::indexes::doc_key(&["status".into()], &data, "n1"));
    assert!(search_hits(&server, "n1", "manzana").await);
    assert!(!search_hits(&server, "n1", "naranja").await);

    apply(
        &server,
        &[DirectOp::Patch {
            id: "n1".into(),
            expected_version: Some(1),
            set: set_of(json!({"status": "done", "title": "naranja"})),
            unset: vec!["body".into()],
        }],
    )
    .await
    .unwrap();
    let (data, _) = stored(&server, "n1").await.unwrap();
    let done_key = index_key(&server, "n1").await;
    assert_ne!(done_key, open_key);
    assert_eq!(done_key, vitral::indexes::doc_key(&["status".into()], &data, "n1"));
    assert_eq!(data["status"], "done");
    assert!(!search_hits(&server, "n1", "manzana").await);
    assert!(search_hits(&server, "n1", "naranja").await);
    let entries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM index_entries WHERE table_name = 'notes' AND doc_id = 'n1'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(entries, 1);

    apply(
        &server,
        &[DirectOp::Replace {
            id: "n1".into(),
            expected_version: Some(2),
            document: json!({"title": "limon", "status": "open"}),
        }],
    )
    .await
    .unwrap();
    let (data, _) = stored(&server, "n1").await.unwrap();
    let replaced_key = index_key(&server, "n1").await;
    assert_eq!(replaced_key, vitral::indexes::doc_key(&["status".into()], &data, "n1"));
    assert_ne!(replaced_key, done_key);
    assert!(search_hits(&server, "n1", "limon").await);
    assert!(!search_hits(&server, "n1", "naranja").await);

    apply(
        &server,
        &[DirectOp::Delete { id: "n1".into(), expected_version: Some(3) }],
    )
    .await
    .unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM index_entries WHERE table_name = 'notes' AND doc_id = 'n1'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    let words: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM search_index WHERE table_name = 'notes' AND id = 'n1'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    assert_eq!(words, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn subscription_sees_commit() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("s", "listNotes", json!({"tenantId": "t"}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result", "{first}");
    assert_eq!(first["result"], json!([]));
    let before = first["commit"].as_i64().unwrap();

    let out = apply(
        &server,
        &[DirectOp::Insert { document: note("n1", "manzana", None, "open") }],
    )
    .await
    .unwrap();
    assert!(out.commit > before, "commit {} did not advance past {before}", out.commit);

    let seen = client
        .wait_result(
            "s",
            |msg| {
                msg["commit"].as_i64() == Some(out.commit)
                    && msg["result"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|doc| doc["id"] == "n1"))
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(seen["result"][0]["title"], "manzana");
    server.shutdown().await;
}

#[tokio::test]
async fn replace_records_before_and_after_as_patch() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    apply(
        &server,
        &[DirectOp::Insert { document: note("n1", "manzana", Some("hola"), "open") }],
    )
    .await
    .unwrap();
    let patched = apply(
        &server,
        &[DirectOp::Patch {
            id: "n1".into(),
            expected_version: Some(1),
            set: set_of(json!({"status": "done"})),
            unset: vec!["body".into()],
        }],
    )
    .await
    .unwrap();
    let changed = commit_changed(&server, patched.commit).await;
    assert_eq!(changed[0]["table"], "notes");
    assert_eq!(changed[0]["id"], "n1");
    assert_eq!(changed[0]["tenantId"], "t");
    assert_eq!(changed[0]["before"]["body"], "hola");
    assert_eq!(changed[0]["before"]["status"], "open");
    assert!(changed[0]["after"].get("body").is_none());
    assert_eq!(changed[0]["after"]["status"], "done");
    assert_eq!(changed[0]["after"]["id"], "n1");

    let replaced = apply(
        &server,
        &[DirectOp::Replace {
            id: "n1".into(),
            expected_version: Some(2),
            document: json!({"title": "limon", "status": "open"}),
        }],
    )
    .await
    .unwrap();
    let changed = commit_changed(&server, replaced.commit).await;
    assert_eq!(changed[0]["before"]["status"], "done");
    assert!(changed[0]["before"].get("body").is_none());
    assert_eq!(changed[0]["after"]["title"], "limon");
    assert_eq!(changed[0]["after"]["status"], "open");
    assert_eq!(changed[0]["after"]["id"], "n1");
    assert_eq!(changed[0]["after"]["tenantId"], "t");
    assert!(changed[0]["after"].get("body").is_none());
    server.shutdown().await;
}

async fn commit_changed(server: &TestServer, num: i64) -> Value {
    sqlx::query_scalar("SELECT changed FROM commits WHERE num = $1")
        .bind(num)
        .fetch_one(server.pool())
        .await
        .unwrap()
}

/// The first attempt sets `force_retry`, as `map_sql` does on 40001/40P01. The batch is
/// rolled back and the second attempt sticks. When asked to always fail, the eighth attempt
/// returns the distinct error and no row is left.
struct Probe {
    hits: u32,
    fail_all: bool,
}

impl DirectWork for Probe {
    type Out = ();
    type Err = String;

    fn apply<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        session: &'a mut Session,
    ) -> DirectFut<'a, Result<(), String>> {
        self.hits += 1;
        let hit = self.hits;
        let fail_all = self.fail_all;
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO documents (table_name, id, tenant_id, data, version) \
                 VALUES ('retry_probe', 'row', 't', '{\"id\":\"row\",\"tenantId\":\"t\"}', 1)",
            )
            .execute(&mut **tx)
            .await
            .map_err(|err| err.to_string())?;
            if fail_all || hit == 1 {
                session.force_retry = true;
                return Err("serialization".into());
            }
            session.changes.push(Change {
                table: "retry_probe".into(),
                id: "row".into(),
                tenant_id: "t".into(),
                before: None,
                after: Some(json!({"id": "row", "tenantId": "t"})),
            });
            Ok(())
        })
    }
}

#[tokio::test]
async fn retries_conflict_and_gives_up_on_eighth() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let mut once = Probe { hits: 0, fail_all: false };
    let out = direct::commit_direct(&server.engine, &mut once).await.unwrap();
    assert!(out.commit_id.is_some());
    assert_eq!(once.hits, 2);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE table_name = 'retry_probe' AND id = 'row'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(n, 1);

    sqlx::query("DELETE FROM documents WHERE table_name = 'retry_probe'")
        .execute(server.pool())
        .await
        .unwrap();
    let before = commits(&server).await;
    let mut always = Probe { hits: 0, fail_all: true };
    let err = direct::commit_direct(&server.engine, &mut always).await.unwrap_err();
    match err {
        DirectErr::ConflictExhausted { apply: Some(message) } => {
            assert_eq!(message, "serialization");
        }
        other => panic!("expected exhaustion, got {other:?}"),
    }
    assert_eq!(always.hits, 8);
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE table_name = 'retry_probe'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    assert_eq!(commits(&server).await, before);
    server.shutdown().await;
}

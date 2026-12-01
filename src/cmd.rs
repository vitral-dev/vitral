use serde_json::{Map, Value};

#[derive(Debug)]
pub enum Cmd {
    Cron {
        name: String,
        schedule: Value,
        func: String,
        args: Value,
    },
    Migration {
        name: String,
        table: String,
        batch: i64,
    },
    DefineTable {
        table: String,
        fields: Value,
        strict: bool,
        /// `defineTable(…, { protected: true })`: the Data Browser does not write to it.
        protected: bool,
    },
    HttpRoute {
        method: String,
        path: String,
        prefix: bool,
    },
    Get {
        table: String,
        id: String,
        tenant: Option<String>,
    },
    List {
        table: String,
        equals: Map<String, Value>,
        order: String,
        take: Option<i64>,
    },
    Insert {
        table: String,
        doc: Value,
    },
    Patch {
        table: String,
        id: String,
        fields: Value,
        tenant: Option<String>,
    },
    Delete {
        table: String,
        id: String,
        tenant: Option<String>,
    },
    Schedule {
        at_ms: i64,
        name: String,
        args: Value,
        idempotency_key: Option<String>,
    },
    Now,
    NewId,
    /// The run read the caller (`ctx.auth`): its result depends on the identity.
    IdentityUsed,
    Register {
        kind: String,
        name: String,
        args: Value,
        returns: Option<Value>,
        /// `access` exactly as the scene wrote it (`access::parse` validates it on registration).
        access: Option<Value>,
        /// Sent by `httpAction`.
        http: bool,
    },
    StorageGet {
        file_id: String,
        tenant: Option<String>,
    },
    StorageUrl {
        file_id: String,
        tenant: Option<String>,
        ttl_secs: Option<i64>,
    },
    StorageReserve {
        tenant_id: String,
        content_type: String,
    },
    StorageDelete {
        file_id: String,
        tenant: Option<String>,
    },
    SearchIndex {
        table: String,
        field: String,
        language: crate::registry::SearchLanguage,
        filter_fields: Vec<String>,
    },
    Index {
        table: String,
        name: String,
        fields: Vec<String>,
    },
    IndexQuery {
        spec: Value,
    },
    VectorIndex {
        table: String,
        field: String,
        dimension: i32,
        filter_fields: Vec<String>,
        /// Optional `type`: `vector` (default) or `halfvec`.
        kind: crate::registry::VectorType,
    },
    Search {
        table: String,
        tenant_id: String,
        field: String,
        text: String,
        limit: Option<i64>,
        /// Optional `filter` over the index's `filterFields` (`search::compile_filter`).
        filter: Option<Map<String, Value>>,
    },
    VectorSearch {
        table: String,
        tenant_id: String,
        field: String,
        vector: Vec<f64>,
        limit: Option<i64>,
        filter: Option<Map<String, Value>>,
    },
    Fetch {
        url: String,
        method: Option<String>,
        headers: Option<Map<String, Value>>,
        body: Option<String>,
        /// `sensitive: true`: the response body and headers are not stored in `effects`.
        sensitive: bool,
    },
    RunMutation {
        name: String,
        args: Value,
    },
    /// The declarations that follow belong to this unit (a deploy with components; see
    /// `deploy::Units::scene_js`). Only the prelude sends it, between unit blocks.
    Unit {
        name: String,
    },
}

pub fn parse_cmd(op: &str, payload: Value) -> Result<Cmd, String> {
    let obj = payload.as_object();
    let req = |key: &str| -> Result<&Value, String> {
        obj.and_then(|map| map.get(key))
            .ok_or_else(|| format!("{op}: missing {key}"))
    };
    let text = |key: &str| -> Result<String, String> {
        req(key)?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{op}: {key} is not a string"))
    };
    // Optional `{ tenantId }`: a document or file of another tenant looks like it does not exist.
    let tenant = || -> Result<Option<String>, String> {
        match obj.and_then(|map| map.get("tenantId")) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(t)) => Ok(Some(t.clone())),
            Some(_) => Err(format!("{op}: tenantId is not a string")),
        }
    };
    match op {
        "get" => Ok(Cmd::Get {
            table: text("table")?,
            id: text("id")?,
            tenant: tenant()?,
        }),
        "list" => {
            let equals = req("equals")?
                .as_object()
                .cloned()
                .ok_or_else(|| "list: equals is not an object".to_string())?;
            for (key, value) in &equals {
                if !matches!(
                    value,
                    Value::String(_) | Value::Number(_) | Value::Bool(_)
                ) {
                    return Err(format!("list: {key} is not a scalar"));
                }
            }
            let order = payload
                .get("order")
                .and_then(Value::as_str)
                .unwrap_or("asc")
                .to_string();
            if order != "asc" && order != "desc" {
                return Err("list: invalid order".into());
            }
            let take = match payload.get("take") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let n = value
                        .as_i64()
                        .ok_or_else(|| "list: take is not an integer".to_string())?;
                    if n < 0 {
                        return Err("list: negative take".into());
                    }
                    Some(n)
                }
            };
            Ok(Cmd::List {
                table: text("table")?,
                equals,
                order,
                take,
            })
        }
        "insert" => Ok(Cmd::Insert {
            table: text("table")?,
            doc: req("doc")?.clone(),
        }),
        "patch" => Ok(Cmd::Patch {
            table: text("table")?,
            id: text("id")?,
            fields: req("fields")?.clone(),
            tenant: tenant()?,
        }),
        "delete" => Ok(Cmd::Delete {
            table: text("table")?,
            id: text("id")?,
            tenant: tenant()?,
        }),
        "schedule" => {
            let at = req("at")?
                .as_f64()
                .ok_or_else(|| "schedule: at is not a number".to_string())?;
            let key = match payload.get("idempotencyKey") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .ok_or_else(|| "schedule: idempotencyKey is not a string".to_string())?
                        .to_string(),
                ),
            };
            let args = payload.get("args").cloned().unwrap_or(Value::Object(Map::new()));
            Ok(Cmd::Schedule {
                at_ms: at as i64,
                name: text("name")?,
                args,
                idempotency_key: key,
            })
        }
        "now" => Ok(Cmd::Now),
        "newId" => Ok(Cmd::NewId),
        "identityUsed" => Ok(Cmd::IdentityUsed),
        "register" => Ok(Cmd::Register {
            kind: text("kind")?,
            name: text("name")?,
            args: req("args")?.clone(),
            returns: payload.get("returns").filter(|r| !r.is_null()).cloned(),
            access: payload.get("access").filter(|a| !a.is_null()).cloned(),
            http: payload.get("http").and_then(Value::as_bool).unwrap_or(false),
        }),
        "storageGet" => Ok(Cmd::StorageGet {
            file_id: text("fileId")?,
            tenant: tenant()?,
        }),
        "storageUrl" => Ok(Cmd::StorageUrl {
            file_id: text("fileId")?,
            tenant: tenant()?,
            ttl_secs: match payload.get("expiresInSecs") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_i64()
                        .ok_or_else(|| "storageUrl: expiresInSecs is not an integer".to_string())?,
                ),
            },
        }),
        "storageReserve" => Ok(Cmd::StorageReserve {
            tenant_id: text("tenantId")?,
            content_type: text("contentType")?,
        }),
        "storageDelete" => Ok(Cmd::StorageDelete {
            file_id: text("fileId")?,
            tenant: tenant()?,
        }),
        "index" => {
            let fields = req("fields")?
                .as_array()
                .ok_or_else(|| "index: fields is not an array".to_string())?
                .iter()
                .map(|f| f.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| "index: each field must be a string".to_string())?;
            Ok(Cmd::Index {
                table: text("table")?,
                name: text("name")?,
                fields,
            })
        }
        "cron" => Ok(Cmd::Cron {
            name: text("name")?,
            schedule: req("schedule")?.clone(),
            func: text("fn")?,
            args: payload.get("args").cloned().unwrap_or(Value::Object(Map::new())),
        }),
        "migration" => Ok(Cmd::Migration {
            name: text("name")?,
            table: text("table")?,
            batch: payload.get("batch").and_then(Value::as_i64).unwrap_or(100),
        }),
        "defineTable" => Ok(Cmd::DefineTable {
            table: text("table")?,
            fields: req("fields")?.clone(),
            strict: payload.get("strict").and_then(Value::as_bool).unwrap_or(true),
            protected: payload.get("protected").and_then(Value::as_bool).unwrap_or(false),
        }),
        "unit" => Ok(Cmd::Unit { name: text("name")? }),
        "httpRoute" => Ok(Cmd::HttpRoute {
            method: text("method")?,
            path: text("path")?,
            prefix: payload.get("prefix").and_then(Value::as_bool).unwrap_or(false),
        }),
        "indexQuery" => Ok(Cmd::IndexQuery {
            spec: payload.clone(),
        }),
        "searchIndex" => Ok(Cmd::SearchIndex {
            table: text("table")?,
            field: text("field")?,
            language: search_language(&payload)?,
            filter_fields: filter_fields(&payload, "searchIndex")?,
        }),
        "vectorIndex" => {
            let dimension = json_i64(req("dimension")?)
                .ok_or_else(|| "vectorIndex: dimension is not an integer".to_string())?;
            let dimension = i32::try_from(dimension)
                .map_err(|_| "vectorIndex: dimension out of range".to_string())?;
            Ok(Cmd::VectorIndex {
                table: text("table")?,
                field: text("field")?,
                dimension,
                filter_fields: filter_fields(&payload, "vectorIndex")?,
                kind: vector_type(&payload)?,
            })
        }
        "search" => Ok(Cmd::Search {
            table: text("table")?,
            tenant_id: text("tenantId")?,
            field: text("field")?,
            text: text("text")?,
            limit: optional_i64(&payload, "limit")?,
            filter: search_filter(&payload, "search")?,
        }),
        "vectorSearch" => {
            let raw = req("vector")?
                .as_array()
                .ok_or_else(|| "vectorSearch: vector is not an array".to_string())?;
            let mut vector = Vec::with_capacity(raw.len());
            for item in raw {
                let number = item
                    .as_f64()
                    .ok_or_else(|| "vectorSearch: vector is not numeric".to_string())?;
                if !number.is_finite() {
                    return Err("vectorSearch: vector is not finite".into());
                }
                vector.push(number);
            }
            Ok(Cmd::VectorSearch {
                table: text("table")?,
                tenant_id: text("tenantId")?,
                field: text("field")?,
                vector,
                limit: optional_i64(&payload, "limit")?,
                filter: search_filter(&payload, "vectorSearch")?,
            })
        }
        "fetch" => {
            let method = match payload.get("method") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .ok_or_else(|| "fetch: method is not a string".to_string())?
                        .to_string(),
                ),
            };
            let body = match payload.get("body") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .ok_or_else(|| "fetch: body is not text".to_string())?
                        .to_string(),
                ),
            };
            let headers = match payload.get("headers") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_object()
                        .cloned()
                        .ok_or_else(|| "fetch: headers is not an object".to_string())?,
                ),
            };
            let sensitive = match payload.get("sensitive") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return Err("fetch: sensitive is not a boolean".into()),
            };
            Ok(Cmd::Fetch {
                url: text("url")?,
                method,
                headers,
                body,
                sensitive,
            })
        }
        "runMutation" => {
            let args = payload
                .get("args")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            Ok(Cmd::RunMutation {
                name: text("name")?,
                args,
            })
        }
        other => Err(format!("op unknown: {other}")),
    }
}

/// Optional `language` for `searchIndex`: missing or null means `spanish`. The list is closed.
fn search_language(payload: &Value) -> Result<crate::registry::SearchLanguage, String> {
    use crate::registry::SearchLanguage;
    match payload.get("language") {
        None | Some(Value::Null) => Ok(SearchLanguage::default()),
        Some(Value::String(name)) => SearchLanguage::parse(name).ok_or_else(|| {
            let names: Vec<&str> = SearchLanguage::ALL.iter().map(|l| l.as_str()).collect();
            format!("searchIndex: language unknown: {name} (use {})", names.join(", "))
        }),
        Some(_) => Err("searchIndex: language is not a string".into()),
    }
}

/// Optional `type` for `vectorIndex`: missing or null means `vector`, the usual one.
fn vector_type(payload: &Value) -> Result<crate::registry::VectorType, String> {
    use crate::registry::VectorType;
    match payload.get("type") {
        None | Some(Value::Null) => Ok(VectorType::default()),
        Some(Value::String(name)) => VectorType::parse(name).ok_or_else(|| {
            let names: Vec<&str> = VectorType::ALL.iter().map(|t| t.as_str()).collect();
            format!("vectorIndex: type unknown: {name} (use {})", names.join(", "))
        }),
        Some(_) => Err("vectorIndex: type is not a string".into()),
    }
}

/// Optional `filterFields` for `searchIndex`/`vectorIndex`: missing or null means none. The registry
/// applies the limit and the other rules.
fn filter_fields(payload: &Value, what: &str) -> Result<Vec<String>, String> {
    match payload.get("filterFields") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|f| f.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("{what}: each filterFields entry must be a string")),
        Some(_) => Err(format!("{what}: filterFields is not an array")),
    }
}

/// Optional `filter` for `search`/`vectorSearch`: missing, null or `{}` means none. Keys and values
/// are validated by `search::compile_filter`, which knows the index's `filterFields`.
fn search_filter(payload: &Value, what: &str) -> Result<Option<Map<String, Value>>, String> {
    match payload.get("filter") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) if map.is_empty() => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map.clone())),
        Some(_) => Err(format!("{what}: filter is not an object")),
    }
}

fn optional_i64(payload: &Value, key: &str) -> Result<Option<i64>, String> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => json_i64(value)
            .map(Some)
            .ok_or_else(|| format!("{key} is not an integer")),
    }
}

fn json_i64(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_u64() {
        return i64::try_from(number).ok();
    }
    let number = value.as_f64()?;
    if number.is_finite()
        && number.fract() == 0.0
        && (i64::MIN as f64..=i64::MAX as f64).contains(&number)
    {
        Some(number as i64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn define_table_reads_protected() {
        let protected = |payload: Value| match parse_cmd("defineTable", payload).unwrap() {
            Cmd::DefineTable { protected, .. } => protected,
            other => panic!("{other:?}"),
        };
        assert!(protected(json!({ "table": "t", "fields": {}, "strict": true, "protected": true })));
        assert!(!protected(json!({ "table": "t", "fields": {}, "strict": true, "protected": false })));
        assert!(!protected(json!({ "table": "t", "fields": {}, "strict": true })));
    }
}

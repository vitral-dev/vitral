use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Query,
    Mutation,
    Action,
}

impl Kind {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "query" => Some(Self::Query),
            "mutation" => Some(Self::Mutation),
            "action" => Some(Self::Action),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
            Self::Action => "action",
        }
    }
}

#[derive(Debug, Clone)]
pub enum V {
    String,
    Number,
    Boolean,
    Array(Box<V>),
    Object(BTreeMap<String, V>),
    Optional(Box<V>),
    /// A document id from that table (stored as a string).
    Id(String),
    Union(Vec<V>),
    Literal(Value),
    Null,
    /// Exact integer (|n| ≤ 2^53 − 1).
    Int64,
    Any,
    /// Object with arbitrary keys and values of one type.
    Record(Box<V>),
}

/// `defineTable(name, fields, { strict, protected })`.
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub fields: BTreeMap<String, V>,
    /// Unless `strict: false`, an undeclared field is rejected.
    pub strict: bool,
    /// `protected: true`: the Data Browser does not write to it; only the scene's functions do.
    pub protected: bool,
}

/// Fields the engine sets on every document.
pub const SYSTEM_FIELDS: [&str; 2] = ["id", "tenantId"];

fn reserved_table(name: &str) -> Result<(), String> {
    if crate::auth_area::is_reserved_document_table(name) {
        Err(crate::auth_area::reserved_message(name))
    } else {
        Ok(())
    }
}

/// Where an action runs. Queries and mutations are always `Strict`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tier {
    /// The deterministic isolates inside the engine.
    #[default]
    Strict,
    /// A `"use web"` file: web-standard APIs in an isolate group of its own. Nothing registers
    /// this tier yet; dispatch answers "not supported yet".
    Web,
    /// A `"use node"` file: a Node.js worker process (`node/`).
    Node,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Web => "web",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Func {
    pub kind: Kind,
    pub args: BTreeMap<String, V>,
    pub returns: Option<V>,
    /// `internalQuery`/`internalMutation`/`internalAction`: only the scheduler and `runMutation` call it.
    pub internal: bool,
    /// Registered by `httpAction`: it is `internal` (not callable through `/api`) but has a door.
    pub http: bool,
    /// Declared `access`; `None` if the scene does not declare it (see `access.rs`).
    pub access: Option<crate::access::Access>,
    /// Where an action runs (`Strict` for every query and mutation).
    pub tier: Tier,
}

/// `"internal:mutation"` → (Mutation, true). `"query"` → (Query, false).
pub fn parse_kind(text: &str) -> Option<(Kind, bool)> {
    match text.strip_prefix("internal:") {
        Some(rest) => Kind::parse(rest).map(|kind| (kind, true)),
        None => Kind::parse(text).map(|kind| (kind, false)),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexPlan {
    /// (table, field, `language`) of each `searchIndex`.
    pub searches: Vec<(String, String, SearchLanguage)>,
    pub vectors: Vec<(String, String, i32)>,
    pub dimension: Option<i32>,
    /// `filterFields` of each `searchIndex` (table, field) that declares them, sorted.
    pub search_filters: BTreeMap<(String, String), Vec<String>>,
    /// `filterFields` of each `vectorIndex` (table, field) that declares them, sorted.
    pub vector_filters: BTreeMap<(String, String), Vec<String>>,
    /// `type` of the `vectors.embedding` column, shared by every `vectorIndex` like the
    /// dimension. Without `type` it is `vector`, the default.
    pub vector_type: VectorType,
}

impl IndexPlan {
    pub fn search_filter_fields(&self, table: &str, field: &str) -> &[String] {
        lookup_filters(&self.search_filters, table, field)
    }

    pub fn vector_filter_fields(&self, table: &str, field: &str) -> &[String] {
        lookup_filters(&self.vector_filters, table, field)
    }
}

fn lookup_filters<'a>(
    map: &'a BTreeMap<(String, String), Vec<String>>,
    table: &str,
    field: &str,
) -> &'a [String] {
    map.get(&(table.to_string(), field.to_string()))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// A search field of a table and its `language`.
pub type SearchField = (String, SearchLanguage);

/// Language of a `searchIndex`: the Postgres configuration used to build the `tsvector` and the
/// query. A closed list; without `language` it is `spanish`, the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchLanguage {
    #[default]
    Spanish,
    English,
    Portuguese,
    Simple,
}

impl SearchLanguage {
    pub const ALL: [SearchLanguage; 4] = [
        SearchLanguage::Spanish,
        SearchLanguage::English,
        SearchLanguage::Portuguese,
        SearchLanguage::Simple,
    ];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|lang| lang.as_str() == text)
    }

    /// Name of the Postgres text search configuration (`regconfig`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spanish => "spanish",
            Self::English => "english",
            Self::Portuguese => "portuguese",
            Self::Simple => "simple",
        }
    }
}

/// Type used to store the indexed vector in `vectors.embedding` (the `type` option of
/// `vectorIndex`). `halfvec` uses 2 bytes per component instead of 4 and needs pgvector 0.7 or
/// later. What `documents.data` stores does not change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VectorType {
    #[default]
    Vector,
    Halfvec,
}

impl VectorType {
    pub const ALL: [VectorType; 2] = [VectorType::Vector, VectorType::Halfvec];

    /// Largest finite value of a `halfvec` (float16).
    pub const HALFVEC_MAX: f64 = 65504.0;

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// Name of the pgvector type (without schema), the same as `pg_type.typname`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vector => "vector",
            Self::Halfvec => "halfvec",
        }
    }

    /// HNSW operator class (cosine distance) for this type.
    pub fn cosine_ops(self) -> &'static str {
        match self {
            Self::Vector => "vector_cosine_ops",
            Self::Halfvec => "halfvec_cosine_ops",
        }
    }

    /// Whether `value` fits the type. `vector` (float4) accepts any finite value coming from JSON;
    /// `halfvec` only up to ±65504.
    pub fn fits(self, value: f64) -> bool {
        match self {
            Self::Vector => true,
            Self::Halfvec => value.abs() <= Self::HALFVEC_MAX,
        }
    }
}

/// Maximum number of `filterFields` per `searchIndex` or `vectorIndex`.
pub const MAX_FILTER_FIELDS: usize = 8;

/// Validates and normalizes `filterFields`: top-level fields (no `.`), non-empty, no repeats, at
/// most `MAX_FILTER_FIELDS`, and different from the indexed field. They are returned sorted: the
/// same set in a different order is the same declaration and does not trigger a refill.
pub fn normalize_filter_fields(
    what: &str,
    table: &str,
    field: &str,
    fields: Vec<String>,
) -> Result<Vec<String>, String> {
    if fields.len() > MAX_FILTER_FIELDS {
        return Err(format!(
            "{what} {table}.{field}: filterFields allows at most {MAX_FILTER_FIELDS} fields"
        ));
    }
    let mut out = fields;
    for name in &out {
        if name.is_empty() {
            return Err(format!("{what} {table}.{field}: filterFields has an empty field"));
        }
        if name.contains('.') {
            return Err(format!(
                "{what} {table}.{field}: filterFields only accepts top-level fields: {name}"
            ));
        }
        if name == field {
            return Err(format!(
                "{what} {table}.{field}: filterFields cannot include the indexed field"
            ));
        }
    }
    out.sort();
    let before = out.len();
    out.dedup();
    if out.len() != before {
        return Err(format!("{what} {table}.{field}: filterFields repeats a field"));
    }
    Ok(out)
}

/// The unit that declared each name (components; see `components.rs`). The prelude sends a `unit`
/// marker before each unit's block (`Registry::set_unit`); without one every declaration belongs
/// to `app`, so `SCENES_DIR` and a bundle with the app unit alone own everything as `app`.
/// Keys are the registry's own: a function or table name, `(table, name)` of an index,
/// `(table, field)` of a search or vector index, `(method, path)` of a route, and the name of a
/// cron or migration.
#[derive(Debug, Default, Clone)]
pub struct Owners {
    unit: Option<String>,
    pub funcs: BTreeMap<String, String>,
    pub tables: BTreeMap<String, String>,
    pub indexes: BTreeMap<(String, String), String>,
    pub searches: BTreeMap<(String, String), String>,
    pub vectors: BTreeMap<(String, String), String>,
    pub routes: BTreeMap<(String, String), String>,
    pub crons: BTreeMap<String, String>,
    pub migrations: BTreeMap<String, String>,
    /// The same name declared by two units. Within one unit a repeated declaration keeps the
    /// existing rules; across units the later one is dropped here and
    /// `components::check_registry` fails the load with these messages.
    pub clashes: Vec<String>,
}

impl Owners {
    /// The unit whose block is being evaluated.
    pub fn unit(&self) -> &str {
        self.unit.as_deref().unwrap_or(crate::deploy::APP_UNIT)
    }
}

/// Records `unit` as the owner of `key`. `false` (and a clash) if another unit already owns it.
fn claim<K: Ord + Clone>(
    map: &mut BTreeMap<K, String>,
    clashes: &mut Vec<String>,
    key: &K,
    unit: &str,
    what: impl FnOnce() -> String,
) -> bool {
    match map.get(key) {
        Some(owner) if owner != unit => {
            clashes.push(format!(
                "{} is declared by unit \"{owner}\" and by unit \"{unit}\" (two units cannot declare the same name)",
                what()
            ));
            false
        }
        Some(_) => true,
        None => {
            map.insert(key.clone(), unit.to_string());
            true
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Registry {
    /// Which unit declared what (see `Owners`).
    owners: Owners,
    funcs: BTreeMap<String, Func>,
    searches: BTreeMap<(String, String), SearchLanguage>,
    vectors: BTreeMap<(String, String), i32>,
    search_filters: BTreeMap<(String, String), Vec<String>>,
    vector_filters: BTreeMap<(String, String), Vec<String>>,
    /// `type` of the declared `vectorIndex` entries (they all share one: there is a single column).
    vector_type: Option<VectorType>,
    indexes: BTreeMap<(String, String), Vec<String>>,
    /// `httpAction`: (method, path) → whether the path is a prefix.
    routes: BTreeMap<(String, String), bool>,
    tables: BTreeMap<String, TableSchema>,
    crons: BTreeMap<String, crate::crons::CronDecl>,
    /// `migration(name, { table, batch })`.
    migrations: BTreeMap<String, (String, i64)>,
}

/// What a request to `/http/*` matched.
#[derive(Debug, PartialEq, Eq)]
pub enum RouteMatch {
    /// Name of the registered handler.
    Found(String),
    /// The path exists with a different method.
    WrongMethod,
    NotFound,
}

pub fn route_name(method: &str, path: &str, prefix: bool) -> String {
    format!("http:{method} {path}{}", if prefix { "*" } else { "" })
}

impl Registry {
    pub fn insert(&mut self, name: String, func: Func) {
        self.funcs.insert(name, func);
    }

    /// Declarations from here on belong to `unit` (the prelude's marker between unit blocks).
    pub fn set_unit(&mut self, unit: String) {
        self.owners.unit = Some(unit);
    }

    pub fn owners(&self) -> &Owners {
        &self.owners
    }

    /// The unit that registered `name` (`app` if it is not registered).
    pub fn func_unit(&self, name: &str) -> &str {
        self.owners.funcs.get(name).map_or(crate::deploy::APP_UNIT, String::as_str)
    }

    /// Claims the function `name` for the current unit (see `Owners`). `false` if another unit
    /// already registered it: the caller drops this declaration and the load fails later.
    pub fn claim_func(&mut self, name: &str) -> bool {
        let unit = self.owners.unit().to_string();
        let key = name.to_string();
        claim(&mut self.owners.funcs, &mut self.owners.clashes, &key, &unit, || {
            format!("function \"{name}\"")
        })
    }

    pub fn get(&self, name: &str) -> Option<&Func> {
        self.funcs.get(name)
    }

    /// Moves a registered function to another tier (a Node action is registered like any action
    /// and then marked).
    pub fn set_tier(&mut self, name: &str, tier: Tier) {
        if let Some(func) = self.funcs.get_mut(name) {
            func.tier = tier;
        }
    }

    pub fn funcs(&self) -> impl Iterator<Item = (&String, &Func)> {
        self.funcs.iter()
    }

    pub fn tables(&self) -> impl Iterator<Item = (&String, &TableSchema)> {
        self.tables.iter()
    }

    pub fn table(&self, name: &str) -> Option<&TableSchema> {
        self.tables.get(name)
    }

    pub fn define_table(&mut self, name: String, schema: TableSchema) -> Result<(), String> {
        if name.is_empty() {
            return Err("defineTable: missing name".into());
        }
        reserved_table(&name)?;
        for field in SYSTEM_FIELDS {
            if schema.fields.contains_key(field) {
                return Err(format!("defineTable {name}: {field} is set by the engine"));
            }
        }
        let unit = self.owners.unit().to_string();
        if !claim(&mut self.owners.tables, &mut self.owners.clashes, &name, &unit, || {
            format!("table \"{name}\"")
        }) {
            return Ok(());
        }
        // The scene is evaluated on every call: the same table is declared again.
        // `protected` is not lost: another declaration with the same name without the option does
        // not reopen the table.
        let mut schema = schema;
        if let Some(old) = self.tables.get(&name) {
            schema.protected |= old.protected;
        }
        self.tables.insert(name, schema);
        Ok(())
    }

    pub fn declare_cron(&mut self, decl: crate::crons::CronDecl) -> Result<(), String> {
        if decl.name.is_empty() || decl.name.contains(':') {
            return Err("cron: name is empty or contains ':'".into());
        }
        let unit = self.owners.unit().to_string();
        if !claim(&mut self.owners.crons, &mut self.owners.clashes, &decl.name, &unit, || {
            format!("cron \"{}\"", decl.name)
        }) {
            return Ok(());
        }
        if let Some(old) = self.crons.get(&decl.name)
            && (old.schedule_json != decl.schedule_json || old.func != decl.func || old.args != decl.args)
        {
            return Err(format!("cron {} declared twice", decl.name));
        }
        self.crons.insert(decl.name.clone(), decl);
        Ok(())
    }

    pub fn crons(&self) -> Vec<crate::crons::CronDecl> {
        self.crons.values().cloned().collect()
    }

    pub fn declare_migration(&mut self, name: String, table: String, batch: i64) -> Result<(), String> {
        reserved_table(&table)?;
        if !(1..=1000).contains(&batch) {
            return Err("migration: batch must be between 1 and 1000".into());
        }
        let unit = self.owners.unit().to_string();
        if !claim(&mut self.owners.migrations, &mut self.owners.clashes, &name, &unit, || {
            format!("migration \"{name}\"")
        }) {
            return Ok(());
        }
        // Same name with a different table or batch: the saved cursor would point at something else.
        if let Some(prev) = self.migrations.get(&name)
            && *prev != (table.clone(), batch)
        {
            return Err(format!("migration {name}: already declared with a different table or batch"));
        }
        self.migrations.insert(name, (table, batch));
        Ok(())
    }

    pub fn migration(&self, name: &str) -> Option<(String, i64)> {
        self.migrations.get(name).cloned()
    }

    pub fn migrations(&self) -> Vec<(String, String, i64)> {
        self.migrations.iter().map(|(n, (t, b))| (n.clone(), t.clone(), *b)).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.funcs.is_empty()
    }

    pub fn declare_index(
        &mut self,
        table: String,
        name: String,
        fields: Vec<String>,
    ) -> Result<(), String> {
        reserved_table(&table)?;
        let unit = self.owners.unit().to_string();
        let key = (table.clone(), name.clone());
        if !claim(&mut self.owners.indexes, &mut self.owners.clashes, &key, &unit, || {
            format!("index \"{name}\" on table \"{table}\"")
        }) {
            return Ok(());
        }
        if let Some(existing) = self.indexes.get(&(table.clone(), name.clone())) {
            if *existing != fields {
                return Err(format!("index {table}.{name} was declared twice with different fields"));
            }
            return Ok(());
        }
        self.indexes.insert((table, name), fields);
        Ok(())
    }

    pub fn declare_route(&mut self, method: String, path: String, prefix: bool) -> Result<(), String> {
        const METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
        if !METHODS.contains(&method.as_str()) {
            return Err(format!("httpAction: unsupported method: {method}"));
        }
        if !path.starts_with('/')
            || path.contains("..")
            || path.chars().any(|c| matches!(c, '?' | '#' | '*') || c.is_whitespace() || c.is_control())
        {
            return Err(format!("httpAction: invalid path: {path}"));
        }
        if prefix && !path.ends_with('/') {
            return Err("httpAction: pathPrefix must end with /".into());
        }
        let unit = self.owners.unit().to_string();
        let key = (method.clone(), path.clone());
        if !claim(&mut self.owners.routes, &mut self.owners.clashes, &key, &unit, || {
            format!("route {method} /http{path}")
        }) {
            return Ok(());
        }
        match self.routes.get(&(method.clone(), path.clone())) {
            Some(existing) if *existing != prefix => {
                Err(format!("httpAction: {method} {path} was declared twice"))
            }
            _ => {
                self.routes.insert((method, path), prefix);
                Ok(())
            }
        }
    }

    /// Exact path first; otherwise the longest prefix.
    pub fn match_route(&self, method: &str, path: &str) -> RouteMatch {
        let mut best: Option<(&str, bool)> = None;
        let mut other_method = false;
        for ((m, p), prefix) in &self.routes {
            let hit = if *prefix { path.starts_with(p.as_str()) } else { path == p };
            if !hit {
                continue;
            }
            if m != method {
                other_method = true;
                continue;
            }
            let better = match best {
                None => true,
                Some((bp, bprefix)) => (bprefix && !*prefix) || (bprefix == *prefix && p.len() > bp.len()),
            };
            if better {
                best = Some((p.as_str(), *prefix));
            }
        }
        match best {
            Some((p, prefix)) => RouteMatch::Found(route_name(method, p, prefix)),
            None if other_method => RouteMatch::WrongMethod,
            None => RouteMatch::NotFound,
        }
    }

    pub fn index_fields(&self, table: &str, name: &str) -> Option<Vec<String>> {
        self.indexes.get(&(table.to_string(), name.to_string())).cloned()
    }

    pub fn indexes_for(&self, table: &str) -> Vec<(String, Vec<String>)> {
        self.indexes
            .iter()
            .filter(|((t, _), _)| t == table)
            .map(|((_, n), f)| (n.clone(), f.clone()))
            .collect()
    }

    pub fn all_indexes(&self) -> Vec<(String, String, Vec<String>)> {
        self.indexes
            .iter()
            .map(|((t, n), f)| (t.clone(), n.clone(), f.clone()))
            .collect()
    }

    pub fn declare_search(
        &mut self,
        table: String,
        field: String,
        language: SearchLanguage,
        filter_fields: Vec<String>,
    ) -> Result<(), String> {
        reserved_table(&table)?;
        if table.is_empty() || field.is_empty() {
            return Err("incomplete search index".into());
        }
        let filters = normalize_filter_fields("searchIndex", &table, &field, filter_fields)?;
        let key = (table, field);
        let unit = self.owners.unit().to_string();
        if !claim(&mut self.owners.searches, &mut self.owners.clashes, &key, &unit, || {
            format!("searchIndex on {}.{}", key.0, key.1)
        }) {
            return Ok(());
        }
        if let Some(existing) = self.searches.get(&key) {
            if *existing != language {
                return Err(format!(
                    "searchIndex {}.{}: was declared twice with a different language",
                    key.0, key.1
                ));
            }
            if lookup_filters(&self.search_filters, &key.0, &key.1) != filters.as_slice() {
                return Err(format!(
                    "searchIndex {}.{}: was declared twice with different filterFields",
                    key.0, key.1
                ));
            }
            return Ok(());
        }
        if !filters.is_empty() {
            self.search_filters.insert(key.clone(), filters);
        }
        self.searches.insert(key, language);
        Ok(())
    }

    pub fn declare_vector(
        &mut self,
        table: String,
        field: String,
        dimension: i32,
        filter_fields: Vec<String>,
        kind: VectorType,
    ) -> Result<(), String> {
        reserved_table(&table)?;
        if table.is_empty() || field.is_empty() {
            return Err("incomplete vector index".into());
        }
        if !(1..=2000).contains(&dimension) {
            return Err("vector dimension out of range".into());
        }
        let filters = normalize_filter_fields("vectorIndex", &table, &field, filter_fields)?;
        let unit = self.owners.unit().to_string();
        let key = (table.clone(), field.clone());
        if !claim(&mut self.owners.vectors, &mut self.owners.clashes, &key, &unit, || {
            format!("vectorIndex on {table}.{field}")
        }) {
            return Ok(());
        }
        if let Some(existing) = self.vector_dimension(&table, &field) {
            if existing != dimension {
                return Err("the vector dimension does not match".into());
            }
            if lookup_filters(&self.vector_filters, &table, &field) != filters.as_slice() {
                return Err(format!(
                    "vectorIndex {table}.{field}: was declared twice with different filterFields"
                ));
            }
            if self.vector_type != Some(kind) {
                return Err(format!(
                    "vectorIndex {table}.{field}: was declared twice with a different type"
                ));
            }
            return Ok(());
        }
        if let Some(existing) = self.vectors.values().copied().next()
            && existing != dimension {
                return Err("the vector declarations do not share a dimension".into());
            }
        // A single `vectors.embedding` column: the type, like the dimension, is shared by all.
        if let Some(existing) = self.vector_type
            && existing != kind {
                return Err(format!(
                    "the vector declarations do not share a type ({} and {})",
                    existing.as_str(),
                    kind.as_str()
                ));
            }
        if !filters.is_empty() {
            self.vector_filters.insert((table.clone(), field.clone()), filters);
        }
        self.vector_type = Some(kind);
        self.vectors.insert((table, field), dimension);
        Ok(())
    }

    /// `filterFields` declared for `searchIndex(table, field)` (empty if none).
    pub fn search_filter_fields(&self, table: &str, field: &str) -> Vec<String> {
        lookup_filters(&self.search_filters, table, field).to_vec()
    }

    /// `filterFields` declared for `vectorIndex(table, field)` (empty if none).
    pub fn vector_filter_fields(&self, table: &str, field: &str) -> Vec<String> {
        lookup_filters(&self.vector_filters, table, field).to_vec()
    }

    pub fn has_search(&self, table: &str, field: &str) -> bool {
        self.search_language(table, field).is_some()
    }

    pub fn search_language(&self, table: &str, field: &str) -> Option<SearchLanguage> {
        self.searches.get(&(table.to_owned(), field.to_owned())).copied()
    }

    /// `type` of the declared vectors (`vector` if there are none).
    pub fn vector_type(&self) -> VectorType {
        self.vector_type.unwrap_or_default()
    }

    pub fn vector_dimension(&self, table: &str, field: &str) -> Option<i32> {
        self.vectors.iter().find_map(|((name, column), dimension)| {
            (name == table && column == field).then_some(*dimension)
        })
    }

    /// A table's search fields (with their `language`) and vector fields (with their dimension).
    pub fn fields_for(&self, table: &str) -> (Vec<SearchField>, Vec<(String, i32)>) {
        let searches = self
            .searches
            .iter()
            .filter(|((name, _), _)| name == table)
            .map(|((_, column), language)| (column.clone(), *language))
            .collect();
        let vectors = self
            .vectors
            .iter()
            .filter(|((name, _), _)| name == table)
            .map(|((_, column), dimension)| (column.clone(), *dimension))
            .collect();
        (searches, vectors)
    }

    pub fn plan(&self) -> IndexPlan {
        let dimension = self.vectors.values().copied().next();
        IndexPlan {
            searches: self
                .searches
                .iter()
                .map(|((table, field), language)| (table.clone(), field.clone(), *language))
                .collect(),
            vectors: self
                .vectors
                .iter()
                .map(|((table, field), dimension)| (table.clone(), field.clone(), *dimension))
                .collect(),
            dimension,
            search_filters: self.search_filters.clone(),
            vector_filters: self.vector_filters.clone(),
            vector_type: self.vector_type(),
        }
    }
}

pub fn parse_validator(value: &Value) -> Result<V, String> {
    let kind = value
        .get("t")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid validator".to_string())?;
    match kind {
        "string" => Ok(V::String),
        "number" => Ok(V::Number),
        "boolean" => Ok(V::Boolean),
        "array" => {
            let inner = value
                .get("inner")
                .ok_or_else(|| "array without inner".to_string())?;
            Ok(V::Array(Box::new(parse_validator(inner)?)))
        }
        "object" => {
            let fields = value
                .get("fields")
                .and_then(Value::as_object)
                .ok_or_else(|| "object without fields".to_string())?;
            let mut map = BTreeMap::new();
            for (key, field) in fields {
                map.insert(key.clone(), parse_validator(field)?);
            }
            Ok(V::Object(map))
        }
        "optional" => {
            let inner = value
                .get("inner")
                .ok_or_else(|| "optional without inner".to_string())?;
            Ok(V::Optional(Box::new(parse_validator(inner)?)))
        }
        "id" => Ok(V::Id(
            value
                .get("table")
                .and_then(Value::as_str)
                .ok_or_else(|| "id without table".to_string())?
                .to_string(),
        )),
        "union" => {
            let members = value
                .get("members")
                .and_then(Value::as_array)
                .ok_or_else(|| "union without members".to_string())?;
            if members.is_empty() {
                return Err("empty union".into());
            }
            Ok(V::Union(members.iter().map(parse_validator).collect::<Result<_, _>>()?))
        }
        "literal" => {
            let lit = value.get("value").cloned().unwrap_or(Value::Null);
            if !(lit.is_string() || lit.is_number() || lit.is_boolean()) {
                return Err("literal: string, number or boolean".into());
            }
            Ok(V::Literal(lit))
        }
        "null" => Ok(V::Null),
        "int64" => Ok(V::Int64),
        "any" => Ok(V::Any),
        "record" => {
            let inner = value
                .get("inner")
                .ok_or_else(|| "record without inner".to_string())?;
            Ok(V::Record(Box::new(parse_validator(inner)?)))
        }
        other => Err(format!("unknown validator: {other}")),
    }
}

pub fn parse_args_schema(value: &Value) -> Result<BTreeMap<String, V>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "args is not an object".to_string())?;
    let mut map = BTreeMap::new();
    for (key, field) in obj {
        map.insert(key.clone(), parse_validator(field)?);
    }
    Ok(map)
}

pub fn validate_args(schema: &BTreeMap<String, V>, args: &Value) -> Result<(), String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "the arguments are not an object".to_string())?;
    for key in obj.keys() {
        if !schema.contains_key(key) {
            return Err(format!("unexpected argument: {key}"));
        }
    }
    for (key, validator) in schema {
        match obj.get(key) {
            None | Some(Value::Null) => {
                if !matches!(validator, V::Optional(_)) {
                    return Err(format!("argument {key} is required"));
                }
            }
            Some(value) => {
                validate_value(validator, value).map_err(|err| format!("{key}: {err}"))?
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_value(validator: &V, value: &Value) -> Result<(), String> {
    match validator {
        V::Optional(inner) => {
            if value.is_null() {
                Ok(())
            } else {
                validate_value(inner, value)
            }
        }
        V::String => {
            if value.is_string() {
                Ok(())
            } else {
                Err("expected string".into())
            }
        }
        V::Number => {
            if value.is_number() {
                Ok(())
            } else {
                Err("expected number".into())
            }
        }
        V::Boolean => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err("expected boolean".into())
            }
        }
        V::Array(inner) => {
            let Some(items) = value.as_array() else {
                return Err("expected array".into());
            };
            for item in items {
                validate_value(inner, item)?;
            }
            Ok(())
        }
        V::Object(fields) => validate_args(fields, value),
        V::Id(table) => {
            if value.as_str().is_some_and(|s| !s.is_empty()) {
                Ok(())
            } else {
                Err(format!("expected id of {table}"))
            }
        }
        V::Union(members) => {
            if members.iter().any(|m| validate_value(m, value).is_ok()) {
                Ok(())
            } else {
                Err("does not match any member of the union".into())
            }
        }
        V::Literal(lit) => {
            if crate::anno::json_eq(lit, value) {
                Ok(())
            } else {
                Err(format!("expected {lit}"))
            }
        }
        V::Null => {
            if value.is_null() {
                Ok(())
            } else {
                Err("expected null".into())
            }
        }
        V::Int64 => {
            const MAX: u64 = 9_007_199_254_740_991;
            let ok = if let Some(n) = value.as_i64() {
                n.unsigned_abs() <= MAX
            } else if let Some(n) = value.as_u64() {
                n <= MAX
            } else {
                value
                    .as_f64()
                    .is_some_and(|n| n.fract() == 0.0 && n.abs() <= MAX as f64)
            };
            if ok {
                Ok(())
            } else {
                Err("expected int64".into())
            }
        }
        V::Any => Ok(()),
        V::Record(inner) => {
            let Some(obj) = value.as_object() else {
                return Err("expected object".into());
            };
            for (key, item) in obj {
                validate_value(inner, item).map_err(|err| format!("{key}: {err}"))?;
            }
            Ok(())
        }
    }
}

/// Validates a full document (after insert or patch) against its table.
pub fn validate_doc(table: &str, schema: &TableSchema, doc: &Value) -> Result<(), String> {
    let obj = doc
        .as_object()
        .ok_or_else(|| "the document is not an object".to_string())?;
    if schema.strict {
        for key in obj.keys() {
            if !SYSTEM_FIELDS.contains(&key.as_str()) && !schema.fields.contains_key(key) {
                return Err(format!("{table}: undeclared field: {key}"));
            }
        }
    }
    for (key, validator) in &schema.fields {
        match obj.get(key) {
            None => {
                if !matches!(validator, V::Optional(_)) {
                    return Err(format!("{table}: missing field {key}"));
                }
            }
            Some(value) => {
                validate_value(validator, value).map_err(|err| format!("{table}.{key}: {err}"))?
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_migration() {
        let mut r = Registry::default();
        r.declare_migration("m".into(), "a".into(), 10).unwrap();
        r.declare_migration("m".into(), "a".into(), 10).unwrap();
        assert!(r.declare_migration("m".into(), "b".into(), 10).is_err());
    }

    #[test]
    fn protected_survives_redeclaration() {
        let schema = |protected| TableSchema { fields: BTreeMap::new(), strict: true, protected };
        let mut r = Registry::default();
        r.define_table("t".into(), schema(false)).unwrap();
        assert!(!r.table("t").unwrap().protected);
        r.define_table("t".into(), schema(true)).unwrap();
        assert!(r.table("t").unwrap().protected);
        r.define_table("t".into(), TableSchema { fields: BTreeMap::new(), strict: false, protected: false }).unwrap();
        let t = r.table("t").unwrap();
        assert!(t.protected);
        assert!(!t.strict);
        r.define_table("u".into(), schema(false)).unwrap();
        assert!(!r.table("u").unwrap().protected);
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn filter_fields_are_validated_and_sorted() {
        let mut r = Registry::default();
        r.declare_vector("n".into(), "e".into(), 3, names(&["b", "a"]), VectorType::Vector).unwrap();
        // Same declaration in a different order: allowed (the scene is evaluated on every call).
        r.declare_vector("n".into(), "e".into(), 3, names(&["a", "b"]), VectorType::Vector).unwrap();
        assert_eq!(r.vector_filter_fields("n", "e"), names(&["a", "b"]));
        assert_eq!(r.plan().vector_filter_fields("n", "e"), names(&["a", "b"]).as_slice());
        assert!(r.declare_vector("n".into(), "e".into(), 3, names(&["a"]), VectorType::Vector).is_err());
        assert!(r.declare_vector("n".into(), "e".into(), 3, vec![], VectorType::Vector).is_err());

        let nine: Vec<String> = (0..9).map(|i| format!("f{i}")).collect();
        let eight: Vec<String> = (0..8).map(|i| format!("f{i}")).collect();
        let err = r.declare_vector("m".into(), "e".into(), 3, nine.clone(), VectorType::Vector).unwrap_err();
        assert!(err.contains("at most 8"), "{err}");
        assert!(r.declare_search("t".into(), "x".into(), SearchLanguage::default(), nine).is_err());
        r.declare_search("t".into(), "x".into(), SearchLanguage::default(), eight).unwrap();
        for bad in [&["a.b"][..], &[""], &["y"], &["a", "a"]] {
            assert!(r.declare_search("t".into(), "y".into(), SearchLanguage::default(), names(bad)).is_err(), "{bad:?}");
        }
        // Without filterFields: same as before.
        r.declare_search("t".into(), "z".into(), SearchLanguage::default(), vec![]).unwrap();
        assert!(r.search_filter_fields("t", "z").is_empty());
        assert!(!r.plan().search_filters.contains_key(&("t".into(), "z".into())));
        assert!(r.declare_search("t".into(), "z".into(), SearchLanguage::default(), names(&["a"])).is_err());
    }

    #[test]
    fn vector_index_type_is_shared_by_all() {
        let mut r = Registry::default();
        // No declarations (and no `type`): `vector`, the default.
        assert_eq!(r.vector_type(), VectorType::Vector);
        assert_eq!(r.plan().vector_type, VectorType::Vector);
        r.declare_vector("a".into(), "e".into(), 3, vec![], VectorType::Halfvec).unwrap();
        // Repeating the same declaration is allowed; with a different type it is not.
        r.declare_vector("a".into(), "e".into(), 3, vec![], VectorType::Halfvec).unwrap();
        let err = r.declare_vector("a".into(), "e".into(), 3, vec![], VectorType::Vector).unwrap_err();
        assert!(err.contains("a different type"), "{err}");
        // Another field with a different type: there is a single column.
        let err = r.declare_vector("b".into(), "e".into(), 3, vec![], VectorType::Vector).unwrap_err();
        assert!(err.contains("do not share a type"), "{err}");
        r.declare_vector("b".into(), "e".into(), 3, vec![], VectorType::Halfvec).unwrap();
        assert_eq!(r.plan().vector_type, VectorType::Halfvec);

        assert_eq!(VectorType::parse("halfvec"), Some(VectorType::Halfvec));
        assert_eq!(VectorType::parse("vector"), Some(VectorType::Vector));
        assert_eq!(VectorType::parse("bit"), None);
        assert!(VectorType::Halfvec.fits(65504.0) && !VectorType::Halfvec.fits(-65505.0));
        assert!(VectorType::Vector.fits(1e30));
    }
}

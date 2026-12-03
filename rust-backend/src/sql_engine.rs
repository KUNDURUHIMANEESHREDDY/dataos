use std::{collections::{HashMap, HashSet}, time::{Duration, Instant}};

use csv::StringRecord;
use rusqlite::{Connection, hooks::{AuthAction, AuthContext, Authorization}, types::ValueRef};
use serde_json::{Value, json};

use crate::db::Db;

const MAX_QUERY_BYTES: usize = 64 * 1024;
const MAX_QUERY_SECONDS: u64 = 5;
const MAX_RESULT_ROWS: usize = 10_000;

const FORBIDDEN_KEYWORDS: &[&str] = &[
    "insert", "update", "delete", "drop", "alter", "attach", "detach", "pragma",
    "vacuum", "replace", "create", "truncate",
];

fn is_read_only(query: &str) -> bool {
    let lowered = query.to_lowercase();
    let normalized = lowered.replace(['\n', '\r', '\t'], " ");
    let starts_ok = normalized.split_whitespace().next().map(|word| {
        matches!(word.trim_start_matches('('), "select" | "with")
    }).unwrap_or(false);
    if !starts_ok {
        return false;
    }
    FORBIDDEN_KEYWORDS.iter().all(|keyword| !contains_word(&normalized, keyword))
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    haystack.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == needle)
}

fn sanitize_table_name(input: &str) -> String {
    let sanitized: String = input
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    if sanitized.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(true) {
        format!("tbl_{}", sanitized)
    } else {
        sanitized
    }
}

fn base_name(filename: &str) -> String {
    let normalized = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    normalized.split_once('.').map(|(head, _)| head.to_string()).unwrap_or_else(|| normalized.to_string())
}

fn table_names(object: &Value) -> Vec<String> {
    let mut names = HashSet::new();
    if let Some(table) = object.pointer("/properties/table_name").and_then(Value::as_str) {
        if !table.trim().is_empty() {
            names.insert(sanitize_table_name(table));
        }
    }
    let filename = object.pointer("/properties/filename").and_then(Value::as_str).unwrap_or("");
    if !filename.trim().is_empty() {
        names.insert(sanitize_table_name(filename));
        let base = base_name(filename);
        if !base.is_empty() {
            names.insert(sanitize_table_name(&base));
        }
    }
    if let Some(id) = object.get("id").and_then(Value::as_str) {
        names.insert(format!("tbl_{}", &id[..id.len().min(8)]));
    }
    names.into_iter().collect()
}

fn rows_from_object(object: &Value) -> (Vec<String>, Vec<Vec<Value>>) {
    if let Some(raw_csv) = object.pointer("/properties/raw_csv").and_then(Value::as_str) {
        return rows_from_csv(raw_csv);
    }
    let rows_value = object.pointer("/properties/sample_rows").and_then(Value::as_array)
        .cloned()
        .or_else(|| object.get("content").and_then(Value::as_array).cloned());
    let rows_value = rows_value.unwrap_or_default();
    rows_from_json_rows(&rows_value)
}

fn rows_from_csv(raw: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let mut reader = csv::ReaderBuilder::new().flexible(true).has_headers(true).from_reader(raw.as_bytes());
    let headers: Vec<String> = reader.headers().map(StringRecord::iter).map(|iter| iter.map(ToString::to_string).collect()).unwrap_or_default();
    let mut rows = Vec::new();
    for record in reader.records().flatten() {
        rows.push(record.iter().map(|cell| Value::String(cell.to_string())).collect());
    }
    (headers, rows)
}

fn rows_from_json_rows(rows: &[Value]) -> (Vec<String>, Vec<Vec<Value>>) {
    let mut columns = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if let Some(object) = row.as_object() {
            for key in object.keys() {
                if seen.insert(key.clone()) {
                    columns.push(key.clone());
                }
            }
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(object) = row.as_object() {
            out.push(columns.iter().map(|column| object.get(column).cloned().unwrap_or(Value::Null)).collect());
        }
    }
    (columns, out)
}

fn is_real_column(rows: &[Vec<Value>], index: usize) -> bool {
    rows.iter().all(|row| match row.get(index).unwrap_or(&Value::Null) {
        Value::Null => true,
        Value::Number(number) => number.is_f64() || number.is_i64() || number.is_u64(),
        Value::String(text) => text.trim().parse::<f64>().is_ok(),
        _ => false,
    })
}

fn cell_value(value: &Value, real: bool) -> rusqlite::types::Value {
    if real {
        match value {
            Value::Number(number) => number.as_f64().map(rusqlite::types::Value::Real).unwrap_or(rusqlite::types::Value::Null),
            Value::String(text) => text.trim().parse::<f64>().map(rusqlite::types::Value::Real).unwrap_or(rusqlite::types::Value::Null),
            Value::Bool(boolean) => rusqlite::types::Value::Real(if *boolean { 1.0 } else { 0.0 }),
            _ => rusqlite::types::Value::Null,
        }
    } else {
        match value {
            Value::Null => rusqlite::types::Value::Null,
            Value::String(text) => rusqlite::types::Value::Text(text.clone()),
            other => rusqlite::types::Value::Text(other.to_string()),
        }
    }
}

fn create_table(conn: &Connection, name: &str, columns: &[String], rows: &[Vec<Value>]) -> Result<(), String> {
    let real_columns: Vec<bool> = columns.iter().enumerate().map(|(idx, _)| is_real_column(rows, idx)).collect();
    let mut ddl = format!("CREATE TABLE \"{}\" (", name.replace('"', "\"\""));
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            ddl.push_str(", ");
        }
        let safe_column = column.replace('"', "\"\"");
        ddl.push_str(&format!("\"{}\" {}", safe_column, if real_columns[index] { "REAL" } else { "TEXT" }));
    }
    ddl.push(')');
    conn.execute(&ddl, []).map_err(|e| e.to_string())?;
    if columns.is_empty() {
        return Ok(());
    }
    let placeholders = columns.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let insert = format!(
        "INSERT INTO \"{}\" ({}) VALUES ({})",
        name.replace('"', "\"\""),
        columns.iter().map(|c| format!("\"{}\"", c.replace('"', "\"\""))).collect::<Vec<_>>().join(", "),
        placeholders
    );
    for row in rows {
        let mut stmt = conn.prepare(&insert).map_err(|e| e.to_string())?;
        let params: Vec<rusqlite::types::Value> = columns.iter().enumerate().map(|(index, _)| cell_value(row.get(index).unwrap_or(&Value::Null), real_columns[index])).collect();
        stmt.execute(rusqlite::params_from_iter(params)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn value_ref_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::from(number),
        ValueRef::Real(number) => json!(number),
        ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).to_string()),
        ValueRef::Blob(bytes) => Value::String(format!("<{} bytes>", bytes.len())),
    }
}

pub fn execute_sql(query: &str, db: &Db) -> Value {
    execute_sql_scoped(query, db, None)
}

/// Execute a read-only query against only the datasets owned by one principal.
/// This is used by user-scoped workflows; global SQL remains an admin-only route.
pub fn execute_sql_for_owner(query: &str, db: &Db, owner_id: &str) -> Value {
    execute_sql_scoped(query, db, Some(owner_id))
}

fn execute_sql_scoped(query: &str, db: &Db, owner_id: Option<&str>) -> Value {
    if query.as_bytes().len() > MAX_QUERY_BYTES {
        let error = format!("SQL query exceeds the {MAX_QUERY_BYTES}-byte limit");
        return json!({
            "success": false,
            "query": query,
            "columns": [],
            "row_count": 0,
            "rows": [],
            "execution_time_ms": 0.0,
            "registered_tables": [], "ambiguous_table_names": [],
            "provenance": {"engine": "rust-sqlite", "query_text": query, "error": error},
            "error": error
        });
    }

    if !is_read_only(query) {
        return json!({
            "success": false,
            "query": query,
            "columns": [],
            "row_count": 0,
            "rows": [],
            "execution_time_ms": 0.0,
            "registered_tables": [], "ambiguous_table_names": [],
            "provenance": {"engine": "rust-sqlite", "query_text": query, "error": "Only read-only SELECT/WITH queries are permitted"},
            "error": "Only read-only SELECT/WITH queries are permitted"
        });
    }

    match execute_sql_inner(query, db, owner_id, None, None) {
        Ok(value) => value,
        Err(error) => json!({
            "success": false,
            "query": query,
            "columns": [],
            "row_count": 0,
            "rows": [],
            "execution_time_ms": 0.0,
            "registered_tables": [], "ambiguous_table_names": [],
            "provenance": {"engine": "rust-sqlite", "query_text": query, "error": error},
            "error": error
        }),
    }
}

/// Execute a bounded structured plan over the authenticated user's readable datasets.
/// An explicit admin decision is required for global scope; no anonymous fallback.
pub fn execute_read_plan(plan: &Value, db: &Db, principal_id: &str, is_admin: bool) -> Result<Value, String> {
    if principal_id.trim().is_empty() {
        return Err("Authenticated principal required".into());
    }
    if plan.to_string().len() > MAX_QUERY_BYTES {
        return Err("Read plan exceeds byte limit".into());
    }
    execute_sql_inner("", db, if is_admin { None } else { Some(principal_id) }, Some(plan), None)
}

pub fn execute_dataset_read_plan(plan: &Value, db: &Db, principal_id: &str, is_admin: bool, source_ids: &[String]) -> Result<Value, String> {
    if principal_id.trim().is_empty() || plan.to_string().len() > MAX_QUERY_BYTES {
        return Err("Invalid read plan or principal".into());
    }
    if source_ids.is_empty() || source_ids.len() > 5 || source_ids.iter().collect::<HashSet<_>>().len() != source_ids.len() {
        return Err("Invalid dataset scope".into());
    }
    for id in source_ids {
        if !db.can_read_object(id, principal_id, is_admin)? {
            return Err("Dataset not found".into());
        }
    }
    execute_sql_inner("", db, if is_admin { None } else { Some(principal_id) }, Some(plan), Some(source_ids))
}

fn execute_sql_inner(query: &str, db: &Db, owner_id: Option<&str>, plan: Option<&Value>, source_scope: Option<&[String]>) -> Result<Value, String> {
    let start = std::time::Instant::now();
    let datasets = if let Some(ids) = source_scope {
        let mut objects = Vec::with_capacity(ids.len());
        for id in ids {
            let object = db.get_object(id)?.ok_or("Dataset not found")?;
            if object.get("type").and_then(Value::as_str) != Some("dataset") {
                return Err("Dataset not found".into());
            }
            objects.push(object);
        }
        objects
    } else if let Some(owner_id) = owner_id {
        db.list_objects_readable(owner_id, Some("dataset"), None, 100, 0)?
    } else {
        db.list_objects(Some("dataset"), None, 100, 0)?
    };
    let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
    let mut registered_tables = Vec::new();
    let mut registered_schema = HashMap::new();
    let mut source_object_ids = Vec::new();

    // Build the alias ownership map before registering any table. SQLite treats
    // identifiers case-insensitively, so aliases shared by multiple datasets must
    // be omitted for every owner instead of letting iteration order choose a winner.
    let mut prepared_datasets = Vec::new();
    let mut alias_owners: HashMap<String, HashSet<usize>> = HashMap::new();
    for (index, object) in datasets.iter().enumerate() {
        let (columns, rows) = rows_from_object(object);
        if columns.is_empty() || rows.is_empty() {
            continue;
        }
        let mut names = table_names(object);
        names.sort_by_key(|name| name.to_ascii_lowercase());
        names.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        for table in &names {
            alias_owners
                .entry(table.to_ascii_lowercase())
                .or_default()
                .insert(index);
        }
        prepared_datasets.push((index, object, columns, rows, names));
    }

    let mut ambiguous_table_names = Vec::new();
    for (_index, object, columns, rows, names) in prepared_datasets {
        let mut tables_for_object = Vec::new();
        for table in names {
            let normalized = table.to_ascii_lowercase();
            if alias_owners
                .get(&normalized)
                .map(|owners| owners.len() > 1)
                .unwrap_or(false)
            {
                ambiguous_table_names.push(table);
                continue;
            }
            if create_table(&conn, &table, &columns, &rows).is_ok() {
                registered_schema.insert(table.clone(), columns.clone());
                tables_for_object.push(table);
            }
        }
        if !tables_for_object.is_empty() {
            registered_tables.extend(tables_for_object);
            if let Some(id) = object.get("id").and_then(Value::as_str) {
                source_object_ids.push(id.to_string());
            }
        }
    }
    ambiguous_table_names.sort_by_key(|name| name.to_ascii_lowercase());
    ambiguous_table_names.dedup_by(|left, right| left.eq_ignore_ascii_case(right));

    // Dataset registration above is trusted setup. From this point onward, caller SQL
    // is constrained by SQLite itself rather than relying on keyword matching alone.
    conn.execute_batch("PRAGMA query_only = ON").map_err(|e| e.to_string())?;
    conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Function { function_name } => {
            if function_name.eq_ignore_ascii_case("load_extension")
                || function_name.eq_ignore_ascii_case("readfile")
                || function_name.eq_ignore_ascii_case("writefile")
                || function_name.eq_ignore_ascii_case("fts3_tokenizer")
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        // Deny writes, schema changes, PRAGMAs, transactions, ATTACH/DETACH,
        // virtual-table operations, and unknown future SQLite authorizer actions.
        _ => Authorization::Deny,
    }));

    let deadline = Instant::now() + Duration::from_secs(MAX_QUERY_SECONDS);
    conn.progress_handler(1_000, Some(move || Instant::now() >= deadline));

    let (compiled_sql, bound_params) = match plan {
        Some(plan) => compile_read_plan(plan, &registered_schema)?,
        None => (query.to_string(), Vec::new()),
    };
    let mut stmt = conn.prepare(&compiled_sql).map_err(|e| e.to_string())?;
    if !stmt.readonly() {
        return Err("Only read-only SQL statements are permitted".to_string());
    }
    let column_count = stmt.column_count();
    let columns: Vec<String> = (0..column_count).map(|index| stmt.column_name(index).unwrap_or("column").to_string()).collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(bound_params)).map_err(|e| e.to_string())?;
    let mut records = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if records.len() >= MAX_RESULT_ROWS {
            return Err(format!("SQL query result exceeds the {MAX_RESULT_ROWS}-row limit"));
        }
        let mut record = serde_json::Map::new();
        for index in 0..column_count {
            record.insert(columns[index].clone(), value_ref_to_json(row.get_ref(index).map_err(|e| e.to_string())?));
        }
        records.push(Value::Object(record));
    }

    Ok(json!({
        "success": true,
        "query": query,
        "columns": columns,
        "row_count": records.len(),
        "rows": records,
        "execution_time_ms": (start.elapsed().as_secs_f64() * 1000.0).round(),
        "registered_tables": registered_tables,
        "ambiguous_table_names": ambiguous_table_names,
        "provenance": {
            "engine": "rust-sqlite",
            "query_text": query,
            "input_sources": source_object_ids,
            "registered_tables": registered_tables,
            "row_count": records.len(),
            "executed_by": "rust-backend",
        },
        "error": Value::Null
    }))
}


fn plan_object<'a>(value: &'a Value, allowed: &[&str], required: &[&str]) -> Result<&'a serde_json::Map<String, Value>, String> {
    let object = value.as_object().ok_or("Invalid read-plan object")?;
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|key| !object.contains_key(*key)) {
        return Err("Invalid read-plan object".into());
    }
    Ok(object)
}

fn plan_list(value: Option<&Value>, max: usize, required: bool) -> Result<&[Value], String> {
    let items = match value {
        None if !required => &[][..],
        Some(value) => value.as_array().ok_or("Invalid read-plan list")?.as_slice(),
        None => return Err("Missing read-plan list".into()),
    };
    if items.len() > max || (required && items.is_empty()) {
        return Err("Invalid read-plan list".into());
    }
    Ok(items)
}

fn plan_identifier(name: &str) -> Result<String, String> {
    if name.is_empty() || name.contains('\0') {
        return Err("Invalid schema identifier".into());
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

fn plan_scalar(value: &Value) -> Result<rusqlite::types::Value, String> {
    use rusqlite::types::Value as SqlValue;
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(value) => Ok(SqlValue::Integer(i64::from(*value))),
        Value::Number(value) if value.is_i64() => Ok(SqlValue::Integer(value.as_i64().unwrap())),
        Value::Number(value) if value.is_f64() => value.as_f64().filter(|v| v.is_finite())
            .map(SqlValue::Real).ok_or("Unsupported numeric filter value".into()),
        Value::String(value) if value.len() <= 16_384 => Ok(SqlValue::Text(value.clone())),
        _ => Err("Unsupported or oversized filter value".into()),
    }
}

fn plan_ref(value: &Value, base: &str, active: &HashSet<String>, schema: &HashMap<String, Vec<String>>) -> Result<(String, String), String> {
    let (owner, name) = if let Some(name) = value.as_str() {
        (base, name)
    } else {
        let obj = plan_object(value, &["table", "column"], &["table", "column"])?;
        (obj["table"].as_str().ok_or("Invalid column table")?, obj["column"].as_str().ok_or("Invalid column name")?)
    };
    if !active.contains(owner) || !schema.get(owner).is_some_and(|cols| cols.iter().any(|col| col == name)) {
        return Err("Unknown or unauthorized column".into());
    }
    Ok((owner.to_owned(), name.to_owned()))
}

fn qualified_plan_ref(reference: &(String, String)) -> Result<String, String> {
    Ok(format!("{}.{}", plan_identifier(&reference.0)?, plan_identifier(&reference.1)?))
}

fn compile_read_plan(plan: &Value, schema: &HashMap<String, Vec<String>>) -> Result<(String, Vec<rusqlite::types::Value>), String> {
    let plan = plan_object(plan, &["table", "columns", "filters", "order_by", "limit", "joins", "aggregates", "group_by"], &["table", "columns"])?;
    let table = plan["table"].as_str().ok_or("Unknown or unauthorized dataset")?;
    if !schema.contains_key(table) { return Err("Unknown or unauthorized dataset".into()); }
    let mut active = HashSet::from([table.to_owned()]);
    let mut joins = Vec::new();
    for item in plan_list(plan.get("joins"), 4, false)? {
        let item = plan_object(item, &["table", "kind", "left", "right"], &["table", "kind", "left", "right"])?;
        let target = item["table"].as_str().ok_or("Invalid join table")?;
        if !schema.contains_key(target) || active.contains(target) { return Err("Invalid or unauthorized join".into()); }
        let kind = match item["kind"].as_str() {
            Some("inner") => "INNER JOIN",
            Some("left") => "LEFT JOIN",
            _ => return Err("Invalid join kind".into()),
        };
        let left = plan_ref(&item["left"], table, &active, schema)?;
        active.insert(target.to_owned());
        let right = plan_ref(&item["right"], table, &active, schema)?;
        if right.0 != target { return Err("Join must connect a new table to an existing table".into()); }
        joins.push(format!("{kind} {} ON {} = {}", plan_identifier(target)?, qualified_plan_ref(&left)?, qualified_plan_ref(&right)?));
    }
    let selected = plan_list(plan.get("columns"), 128, false)?.iter()
        .map(|v| plan_ref(v, table, &active, schema)).collect::<Result<Vec<_>, _>>()?;
    let aggregates = plan_list(plan.get("aggregates"), 32, false)?;
    let groups = plan_list(plan.get("group_by"), 32, false)?.iter()
        .map(|v| plan_ref(v, table, &active, schema)).collect::<Result<Vec<_>, _>>()?;
    let group_set: HashSet<_> = groups.iter().collect();
    if selected.is_empty() && aggregates.is_empty() { return Err("At least one projection required".into()); }
    if group_set.len() != groups.len() { return Err("Duplicate grouping column".into()); }
    if (!aggregates.is_empty() || !groups.is_empty()) && selected.iter().collect::<HashSet<_>>() != group_set {
        return Err("Nonaggregate projections must exactly match grouping columns".into());
    }
    let mut names = HashSet::new();
    let mut projections = Vec::new();
    for reference in &selected {
        if !names.insert(reference.1.to_lowercase()) { return Err("Duplicate selected column".into()); }
        projections.push(qualified_plan_ref(reference)?);
    }
    let mut aggregate_aliases = HashSet::new();
    for item in aggregates {
        let item = plan_object(item, &["fn", "column", "as"], &["fn", "as"])?;
        let function = match item["fn"].as_str() {
            Some("count") => "COUNT", Some("sum") => "SUM", Some("avg") => "AVG",
            Some("min") => "MIN", Some("max") => "MAX",
            _ => return Err("Unsupported aggregate".into()),
        };
        let alias = item["as"].as_str().filter(|s| !s.is_empty() && s.len() <= 128).ok_or("Invalid aggregate alias")?;
        if !names.insert(alias.to_lowercase()) { return Err("Duplicate selected column".into()); }
        aggregate_aliases.insert(alias);
        let expression = match item.get("column") {
            Some(value) => qualified_plan_ref(&plan_ref(value, table, &active, schema)?)?,
            None if function == "COUNT" => "*".to_owned(),
            None => return Err("Aggregate requires a column".into()),
        };
        projections.push(format!("{function}({expression}) AS {}", plan_identifier(alias)?));
    }
    let mut sql = format!("SELECT {} FROM {}", projections.join(", "), plan_identifier(table)?);
    for join in joins { sql.push(' '); sql.push_str(&join); }
    let mut parameters = Vec::new();
    let mut predicates = Vec::new();
    for item in plan_list(plan.get("filters"), 32, false)? {
        let item = plan_object(item, &["column", "op", "value"], &["column", "op", "value"])?;
        let column = qualified_plan_ref(&plan_ref(&item["column"], table, &active, schema)?)?;
        let op = match item["op"].as_str() {
            Some("eq") => "=", Some("ne") => "<>", Some("lt") => "<",
            Some("le") => "<=", Some("gt") => ">", Some("ge") => ">=",
            _ => return Err("Unsupported filter operator".into()),
        };
        let value = plan_scalar(&item["value"])?;
        if value == rusqlite::types::Value::Null {
            let null_op = match op { "=" => "IS NULL", "<>" => "IS NOT NULL", _ => return Err("Invalid null comparison".into()) };
            predicates.push(format!("{column} {null_op}"));
        } else {
            predicates.push(format!("{column} {op} ?"));
            parameters.push(value);
        }
    }
    if !predicates.is_empty() { sql.push_str(" WHERE "); sql.push_str(&predicates.join(" AND ")); }
    if !groups.is_empty() {
        sql.push_str(" GROUP BY ");
        sql.push_str(&groups.iter().map(qualified_plan_ref).collect::<Result<Vec<_>, _>>()?.join(", "));
    }
    let mut ordering = Vec::new();
    for item in plan_list(plan.get("order_by"), 16, false)? {
        let item = plan_object(item, &["column", "direction"], &["column", "direction"])?;
        let key = &item["column"];
        let expression = if let Some(alias) = key.as_str().filter(|s| aggregate_aliases.contains(s)) {
            plan_identifier(alias)?
        } else {
            let reference = plan_ref(key, table, &active, schema)?;
            if (!aggregates.is_empty() || !groups.is_empty()) && !groups.contains(&reference) {
                return Err("Cannot sort aggregate results by ungrouped column".into());
            }
            qualified_plan_ref(&reference)?
        };
        let direction = match item["direction"].as_str() {
            Some("asc") => "ASC", Some("desc") => "DESC", _ => return Err("Unsupported sort direction".into()),
        };
        ordering.push(format!("{expression} {direction}"));
    }
    if !ordering.is_empty() { sql.push_str(" ORDER BY "); sql.push_str(&ordering.join(", ")); }
    let limit = match plan.get("limit") {
        None => MAX_RESULT_ROWS as i64,
        Some(value) => value.as_i64().filter(|n| (1..=MAX_RESULT_ROWS as i64).contains(n)).ok_or("Invalid read-plan limit")?,
    };
    sql.push_str(" LIMIT ?");
    parameters.push(rusqlite::types::Value::Integer(limit));
    Ok((sql, parameters))
}

#[cfg(test)]
mod restricted_read_plan_tests {
    use super::*;

    #[test]
    fn executes_bound_plan_against_real_sqlite() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE orders (name TEXT, amount INTEGER); INSERT INTO orders VALUES ('a',5),('b',9);").unwrap();
        let schema = HashMap::from([("orders".into(), vec!["name".into(), "amount".into()])]);
        let (sql, params) = compile_read_plan(&json!({"table":"orders","columns":["name"],"filters":[{"column":"amount","op":"ge","value":5}],"order_by":[{"column":"amount","direction":"desc"}],"limit":1}), &schema).unwrap();
        let result: String = conn.query_row(&sql, rusqlite::params_from_iter(params), |row| row.get(0)).unwrap();
        assert_eq!(result, "b");
    }

    #[test]
    fn rejects_unknown_tables_columns_and_unsupported_nodes() {
        let schema = HashMap::from([("orders".into(), vec!["name".into()])]);
        for plan in [
            json!({"table":"private","columns":["name"]}),
            json!({"table":"orders","columns":["unknown"]}),
            json!({"table":"orders","columns":["name","name"]}),
            json!({"table":"orders","columns":[]}),
            json!({"table":"orders","columns":["name"],"limit":true}),
            json!({"table":"orders","columns":["name"],"limit":10001}),
            json!({"table":"orders","columns":["name"],"extra":"unexpected"}),
            json!({"table":"orders","columns":["name"],"filters":[{"column":"name","op":"unknown","value":"x"}]}),
            json!({"table":"orders","columns":["name"],"filters":[{"column":"name","op":"eq","value":{"x":1}}]}),
            json!({"table":"orders","columns":["name"],"order_by":[{"column":"name","direction":"unknown"}]}),
            json!({"table":"orders","columns":["name"],"filters":[{"column":"name","op":"lt","value":null}]}),
        ] {
            assert!(compile_read_plan(&plan, &schema).is_err(), "{plan}");
        }
    }

    #[test]
    fn quotes_schema_identifiers_and_binds_text() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE \"report\"\"2026\" (name TEXT)", []).unwrap();
        conn.execute("INSERT INTO \"report\"\"2026\" VALUES (?)", ["O'Reilly"]).unwrap();
        let schema = HashMap::from([("report\"2026".into(), vec!["name".into()])]);
        let (sql, params) = compile_read_plan(&json!({"table":"report\"2026","columns":["name"],"filters":[{"column":"name","op":"eq","value":"O'Reilly"}]}), &schema).unwrap();
        assert!(!sql.contains("O'Reilly"));
        let result: String = conn.query_row(&sql, rusqlite::params_from_iter(params), |row| row.get(0)).unwrap();
        assert_eq!(result, "O'Reilly");
    }
    #[test]
    fn joins_grouped_aggregates_over_authorized_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE customers(id INTEGER, region TEXT); CREATE TABLE orders(customer_id INTEGER, amount INTEGER); INSERT INTO customers VALUES (1,'north'),(2,'south'); INSERT INTO orders VALUES (1,8),(1,12),(2,3);").unwrap();
        let schema = HashMap::from([("customers".into(), vec!["id".into(),"region".into()]),("orders".into(),vec!["customer_id".into(),"amount".into()])]);
        let plan = json!({"table":"customers","columns":["region"],"joins":[{"table":"orders","kind":"inner","left":"id","right":{"table":"orders","column":"customer_id"}}],"aggregates":[{"fn":"sum","column":{"table":"orders","column":"amount"},"as":"total"},{"fn":"count","as":"n"}],"group_by":["region"],"order_by":[{"column":"total","direction":"desc"}]});
        let (sql, params) = compile_read_plan(&plan, &schema).unwrap();
        let mut stmt = conn.prepare(&sql).unwrap();
        let rows: Vec<(String,i64,i64)> = stmt.query_map(rusqlite::params_from_iter(params), |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(rows, vec![("north".into(),20,2),("south".into(),3,1)]);
        let restricted = HashMap::from([("customers".into(),vec!["id".into(),"region".into()])]);
        assert!(compile_read_plan(&plan, &restricted).is_err());
    }

    #[test]
    fn aggregate_only_and_invalid_grouping() {
        let schema = HashMap::from([("orders".into(),vec!["amount".into(),"region".into()])]);
        let plan = json!({"table":"orders","columns":[],"aggregates":[{"fn":"count","as":"n"}]});
        let (sql, params) = compile_read_plan(&plan,&schema).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE orders(amount INTEGER, region TEXT); INSERT INTO orders VALUES (1,'a'),(2,'b');").unwrap();
        assert_eq!(conn.query_row(&sql,rusqlite::params_from_iter(params),|r|r.get::<_,i64>(0)).unwrap(),2);
        let mut invalid = plan.clone(); invalid["columns"] = json!(["region"]);
        assert!(compile_read_plan(&invalid,&schema).is_err());
        invalid = plan; invalid["aggregates"] = json!([{"fn":"sum","as":"n"}]);
        assert!(compile_read_plan(&invalid,&schema).is_err());
    }

}

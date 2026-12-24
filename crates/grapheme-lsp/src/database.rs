//! Database / table / column knowledge for LSP hover, tokens, and completions.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub(crate) struct DatabaseIndex {
    pub databases: HashSet<String>,
    pub tables: HashMap<String, TableIndex>,
}

#[derive(Debug, Clone)]
pub(crate) struct TableIndex {
    pub database: String,
    pub name: String,
    pub row_type: String,
    pub key_field: String,
    pub columns: Vec<(String, String)>,
}

pub(crate) fn index_databases(text: &str) -> DatabaseIndex {
    let structs = extract_struct_fields(text);
    let mut databases = HashSet::new();
    let mut tables = HashMap::new();
    let mut current_db: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        let no_priv = trimmed.strip_prefix("private ").unwrap_or(trimmed);
        if let Some(rest) = no_priv.strip_prefix("database ") {
            let name = rest
                .split([' ', '{'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !name.is_empty() {
                databases.insert(name.clone());
                current_db = Some(name);
            }
            if trimmed.contains('}') {
                current_db = None;
            }
            continue;
        }
        if current_db.is_some() && trimmed.starts_with('}') {
            current_db = None;
            continue;
        }
        let Some(db_name) = current_db.as_ref() else {
            continue;
        };
        if let Some((table, row_type, key)) = parse_table_line(trimmed) {
            let columns = structs.get(&row_type).cloned().unwrap_or_default();
            tables.insert(
                table.clone(),
                TableIndex {
                    database: db_name.clone(),
                    name: table,
                    row_type,
                    key_field: key,
                    columns,
                },
            );
        }
    }

    DatabaseIndex { databases, tables }
}

pub(crate) fn tables_for_database(index: &DatabaseIndex, database: &str) -> Vec<TableIndex> {
    let mut out: Vec<_> = index
        .tables
        .values()
        .filter(|table| table.database == database)
        .cloned()
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub(crate) fn columns_for_alias_or_table(
    index: &DatabaseIndex,
    name: &str,
) -> Vec<(String, String)> {
    if let Some(table) = index.tables.get(name) {
        return table.columns.clone();
    }
    Vec::new()
}

fn parse_table_line(line: &str) -> Option<(String, String, String)> {
    // patients: Table<Patient> key id
    let (lhs, rhs) = line.split_once(':')?;
    let table = lhs.trim();
    if table.is_empty() || table == "relation" {
        return None;
    }
    let rhs = rhs.trim().trim_end_matches(',');
    let rest = rhs.strip_prefix("Table<")?;
    let (row_type, after) = rest.split_once('>')?;
    let key = after
        .split_whitespace()
        .skip_while(|tok| *tok != "key")
        .nth(1)?
        .trim_end_matches(',');
    Some((
        table.to_string(),
        row_type.trim().to_string(),
        key.to_string(),
    ))
}

fn extract_struct_fields(text: &str) -> HashMap<String, Vec<(String, String)>> {
    let mut out = HashMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let no_priv = trimmed.strip_prefix("private ").unwrap_or(trimmed);
        if let Some(rest) = no_priv.strip_prefix("struct ") {
            let name = rest.split([' ', '{']).next().unwrap_or("").to_string();
            current = Some(name.clone());
            out.entry(name).or_insert_with(Vec::new);
            if let Some(open) = trimmed.find('{')
                && let Some(close) = trimmed[open + 1..].find('}')
            {
                let body = &trimmed[open + 1..open + 1 + close];
                if let Some(name) = current.take() {
                    out.insert(name, parse_field_list(body));
                }
            }
            continue;
        }
        if current.is_some() && trimmed.starts_with('}') {
            current = None;
            continue;
        }
        if let Some(name) = current.as_ref()
            && let Some((field, ty)) = trimmed.split_once(':')
        {
            let field = field.trim();
            let ty = ty.trim().trim_end_matches(',');
            if !field.is_empty() && !ty.is_empty() {
                out.entry(name.clone())
                    .or_default()
                    .push((field.to_string(), ty.to_string()));
            }
        }
    }
    out
}

fn parse_field_list(body: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    for part in body.split([',', ';']) {
        if let Some((lhs, rhs)) = part.split_once(':') {
            let field = lhs.trim();
            let ty = rhs.trim();
            if !field.is_empty() && !ty.is_empty() {
                fields.push((field.to_string(), ty.to_string()));
            }
        }
    }
    fields
}

pub(crate) fn database_target_at(text: &str, line_num: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = line_num.min(lines.len().saturating_sub(1));
    loop {
        let trimmed = lines.get(i).copied().unwrap_or("").trim();
        let no_priv = trimmed.strip_prefix("private ").unwrap_or(trimmed);
        for kw in ["query ", "mutation "] {
            if let Some(rest) = no_priv.strip_prefix(kw) {
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if let Some(on_pos) = tokens.iter().position(|&tok| tok == "on")
                    && let Some(target) = tokens.get(on_pos + 1)
                {
                    return Some(target.trim_end_matches('{').to_string());
                }
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    None
}

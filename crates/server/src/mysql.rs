//! MySQL connection and query handling

use std::collections::HashMap;

use mysql::prelude::*;
use mysql::{Conn, Opts, Row, Value as MySqlValue};

use jibs_protocol::{
    ColumnDef, ColumnFlags, ExecutionPlan, ForeignKeyDef, IndexColumn, IndexDef, IndexKind,
    Relation, TableInfo, TableOptions, TriggerDef, ViewDef,
};

use crate::error::{Result, ServerError};

/// Compile a list of regex pattern strings into Regex objects
fn compile_patterns(patterns: &[String]) -> Result<Vec<regex::Regex>> {
    patterns
        .iter()
        .map(|p| {
            regex::Regex::new(p)
                .map_err(|e| ServerError::Config(format!("Invalid regex pattern '{}': {}", p, e)))
        })
        .collect()
}

/// MySQL connection wrapper
pub struct MySqlConnection {
    conn: Conn,
    /// Cached table schemas
    schemas: HashMap<String, Vec<ColumnDef>>,
    /// Cached primary keys
    primary_keys: HashMap<String, Vec<String>>,
    /// Cached secondary indexes
    indexes: HashMap<String, Vec<IndexDef>>,
    /// Cached table-level options
    table_options: HashMap<String, TableOptions>,
    /// Cached `SHOW CREATE TABLE` output (`None` for a view or when unreadable)
    create_ddl: HashMap<String, Option<String>>,
}

impl MySqlConnection {
    /// Connect to MySQL using a connection URL
    pub fn connect(url: &str) -> Result<Self> {
        let opts = Opts::from_url(url)
            .map_err(|e| ServerError::Config(format!("Invalid MySQL URL: {}", e)))?;

        let conn = Conn::new(opts)?;

        Ok(Self {
            conn,
            schemas: HashMap::new(),
            primary_keys: HashMap::new(),
            indexes: HashMap::new(),
            table_options: HashMap::new(),
            create_ddl: HashMap::new(),
        })
    }

    /// Get all table names in the database: base tables only. Views are not
    /// tables to copy; [`Self::capture_views`] reads them.
    pub fn get_all_table_names(&mut self) -> Result<Vec<String>> {
        let rows: Vec<(String, String)> =
            self.conn.query("SHOW FULL TABLES WHERE Table_type = 'BASE TABLE'")?;
        Ok(rows.into_iter().map(|(name, _type)| name).collect())
    }

    /// The names of the views in the database.
    pub fn get_view_names(&mut self) -> Result<Vec<String>> {
        let rows: Vec<(String, String)> = self.conn.query("SHOW FULL TABLES WHERE Table_type = 'VIEW'")?;
        Ok(rows.into_iter().map(|(name, _type)| name).collect())
    }

    /// Discover tables and their metadata.
    /// Regex patterns in the plan are expanded into the exact table name sets.
    pub fn discover_tables(&mut self, plan: &mut ExecutionPlan) -> Result<Vec<TableInfo>> {
        let mut tables = Vec::new();

        // Get all tables from the database
        let table_names = self.get_all_table_names()?;

        // Expand regex patterns into the exact table name sets
        let ignored_regexes = compile_patterns(&plan.ignored_patterns)?;
        let excluded_regexes = compile_patterns(&plan.excluded_patterns)?;
        let full_regexes = compile_patterns(&plan.full_patterns)?;
        // `ignore_table` patterns apply to views too: an ignored view is left
        // alone on the target.
        for view_name in self.get_view_names()? {
            if ignored_regexes.iter().any(|re| re.is_match(&view_name)) {
                plan.ignored_tables.insert(view_name);
            }
        }
        for table_name in &table_names {
            if ignored_regexes.iter().any(|re| re.is_match(table_name)) {
                plan.ignored_tables.insert(table_name.clone());
            }
            if excluded_regexes.iter().any(|re| re.is_match(table_name)) {
                plan.excluded_tables.insert(table_name.clone());
            }
            if full_regexes.iter().any(|re| re.is_match(table_name)) {
                plan.full_tables.insert(table_name.clone());
            }
        }

        let mut next_id: u16 = 0;
        for table_name in &table_names {
            // Skip ignored tables
            if plan.ignored_tables.contains(table_name) {
                continue;
            }

            // Get estimated row count
            let estimated_rows = self.get_estimated_row_count(table_name)?;

            // Get primary key columns
            let primary_key = self.get_primary_key(table_name)?;

            // Cache the schema
            let schema = self.get_column_defs(table_name)?;
            self.schemas.insert(table_name.clone(), schema);
            self.primary_keys
                .insert(table_name.clone(), primary_key.clone());

            tables.push(TableInfo {
                name: table_name.clone(),
                table_id: next_id,
                estimated_rows,
                primary_key,
            });
            next_id += 1;
        }

        Ok(tables)
    }

    /// Get estimated row count for a table
    fn get_estimated_row_count(&mut self, table: &str) -> Result<u64> {
        // Use SHOW TABLE STATUS for a quick estimate
        // Note: SHOW commands don't support prepared statements, so we escape manually
        let escaped_table = escape_identifier(table);
        let query = format!("SHOW TABLE STATUS LIKE '{}'", escaped_table);
        let result: Option<Row> = self.conn.query_first(&query)?;

        if let Some(row) = result {
            // The 'Rows' column contains the estimate (may be NULL for some engines)
            // Use get_opt to handle NULL values without panicking
            match row.get_opt::<u64, _>("Rows") {
                Some(Ok(n)) => Ok(n),
                _ => Ok(0),
            }
        } else {
            Ok(0)
        }
    }

    /// Get primary key columns for a table
    fn get_primary_key(&mut self, table: &str) -> Result<Vec<String>> {
        if let Some(pk) = self.primary_keys.get(table) {
            return Ok(pk.clone());
        }

        // Note: SHOW commands don't support prepared statements
        let escaped_table = escape_identifier(table);
        let query = format!("SHOW KEYS FROM `{}` WHERE Key_name = 'PRIMARY'", escaped_table);
        let rows: Vec<Row> = self.conn.query(&query)?;

        let mut pk_columns: Vec<(u32, String)> = Vec::new();
        for row in rows {
            let seq: u32 = row.get_opt("Seq_in_index").and_then(|r| r.ok()).unwrap_or(0);
            let column: String = row.get_opt("Column_name").and_then(|r| r.ok()).unwrap_or_default();
            pk_columns.push((seq, column));
        }

        // Sort by sequence
        pk_columns.sort_by_key(|(seq, _)| *seq);
        let pk: Vec<String> = pk_columns.into_iter().map(|(_, col)| col).collect();

        self.primary_keys.insert(table.to_string(), pk.clone());
        Ok(pk)
    }

    /// Get column definitions for a table
    pub fn get_column_defs(&mut self, table: &str) -> Result<Vec<ColumnDef>> {
        if let Some(schema) = self.schemas.get(table) {
            return Ok(schema.clone());
        }

        let pk = self.get_primary_key(table)?;
        let definitions = self
            .get_create_ddl(table)?
            .map(|ddl| column_definitions_from_ddl(&ddl))
            .unwrap_or_default();

        let rows: Vec<Row> = self.conn.exec(
            r#"
            SELECT
                COLUMN_NAME,
                DATA_TYPE,
                CHARACTER_MAXIMUM_LENGTH,
                IS_NULLABLE,
                CHARACTER_SET_NAME,
                COLLATION_NAME,
                COLUMN_TYPE,
                EXTRA
            FROM INFORMATION_SCHEMA.COLUMNS
            WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
            ORDER BY ORDINAL_POSITION
            "#,
            (table,),
        )?;

        let mut columns = Vec::new();
        for row in rows {
            let name: String = row.get_opt("COLUMN_NAME").and_then(|r| r.ok()).unwrap_or_default();
            let type_name: String = row.get_opt("DATA_TYPE").and_then(|r| r.ok()).unwrap_or_default();
            let max_length: Option<u64> = row.get_opt("CHARACTER_MAXIMUM_LENGTH").and_then(|r| r.ok());
            let nullable: String = row.get_opt("IS_NULLABLE").and_then(|r| r.ok()).unwrap_or_default();
            let charset: Option<String> = row.get_opt("CHARACTER_SET_NAME").and_then(|r| r.ok());
            let collation: Option<String> = row.get_opt("COLLATION_NAME").and_then(|r| r.ok());
            let column_type: String = row.get_opt("COLUMN_TYPE").and_then(|r| r.ok()).unwrap_or_default();
            let extra: String = row.get_opt("EXTRA").and_then(|r| r.ok()).unwrap_or_default();

            let primary_key_position = pk.iter().position(|c| c == &name).map(|p| p as u32);
            let is_primary_key = primary_key_position.is_some();
            // A generated column is recreated as a plain one (its values are
            // loaded like any other), so its definition, with the generation
            // expression, isn't carried. MySQL marks an expression default
            // DEFAULT_GENERATED, which is not a generated column.
            let extra_upper = extra.to_uppercase();
            let generated = ["VIRTUAL GENERATED", "STORED GENERATED", "PERSISTENT GENERATED"]
                .iter()
                .any(|kind| extra_upper.contains(kind));
            let definition = if generated {
                None
            } else {
                definitions.get(&name).cloned()
            };

            let flags = ColumnFlags {
                unsigned: column_type.contains("unsigned"),
                zerofill: column_type.contains("zerofill"),
                binary: column_type.contains("binary"),
                auto_increment: extra.contains("auto_increment"),
            };

            columns.push(ColumnDef {
                name,
                type_name: type_name.to_uppercase(),
                full_type: column_type.clone(),
                max_length,
                nullable: nullable == "YES",
                is_primary_key,
                charset,
                collation,
                flags,
                definition,
                primary_key_position,
            });
        }

        self.schemas.insert(table.to_string(), columns.clone());
        Ok(columns)
    }

    /// Get secondary indexes for a table — every index except PRIMARY (which is
    /// emitted from the column definitions). Without this the loader recreates
    /// tables with only their primary key, dropping unique and secondary indexes.
    pub fn get_indexes(&mut self, table: &str) -> Result<Vec<IndexDef>> {
        if let Some(idx) = self.indexes.get(table) {
            return Ok(idx.clone());
        }

        // SHOW INDEX doesn't support prepared statements; escape the identifier.
        let escaped_table = escape_identifier(table);
        let query = format!("SHOW INDEX FROM `{}`", escaped_table);
        let rows: Vec<Row> = self.conn.query(&query)?;

        // Group key parts by index name, preserving first-seen order.
        let mut order: Vec<String> = Vec::new();
        let mut defs: HashMap<String, IndexDef> = HashMap::new();
        let mut parts: HashMap<String, Vec<(u32, IndexColumn)>> = HashMap::new();

        for row in rows {
            let key_name: String = row
                .get_opt("Key_name")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            // PRIMARY is reconstructed from ColumnDef::is_primary_key.
            if key_name == "PRIMARY" {
                continue;
            }

            let non_unique: i64 = row.get_opt("Non_unique").and_then(|r| r.ok()).unwrap_or(1);
            let seq: u32 = row.get_opt("Seq_in_index").and_then(|r| r.ok()).unwrap_or(0);
            let column: Option<String> = row.get_opt("Column_name").and_then(|r| r.ok());
            let sub_part: Option<u32> = row.get_opt("Sub_part").and_then(|r| r.ok());
            let collation: Option<String> = row.get_opt("Collation").and_then(|r| r.ok());
            let index_type: String = row
                .get_opt("Index_type")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            // `Expression` exists only on servers with functional indexes
            // (MySQL 8.0.13+/MariaDB 10.2+); absent → None.
            let expression: Option<String> = row.get_opt("Expression").and_then(|r| r.ok());

            let kind = match index_type.to_uppercase().as_str() {
                "FULLTEXT" => IndexKind::Fulltext,
                "SPATIAL" | "RTREE" => IndexKind::Spatial,
                "HASH" => IndexKind::Hash,
                _ => IndexKind::BTree,
            };

            if !defs.contains_key(&key_name) {
                order.push(key_name.clone());
                defs.insert(
                    key_name.clone(),
                    IndexDef {
                        name: key_name.clone(),
                        columns: Vec::new(),
                        unique: non_unique == 0,
                        kind,
                    },
                );
            }

            let part = IndexColumn {
                name: column.unwrap_or_default(),
                prefix_len: sub_part,
                descending: collation.as_deref() == Some("D"),
                expression,
            };
            parts.entry(key_name).or_default().push((seq, part));
        }

        let mut result = Vec::with_capacity(order.len());
        for name in order {
            let mut ps = parts.remove(&name).unwrap_or_default();
            ps.sort_by_key(|(seq, _)| *seq);
            let mut def = defs.remove(&name).expect("def present for ordered name");
            def.columns = ps.into_iter().map(|(_, c)| c).collect();
            result.push(def);
        }

        self.indexes.insert(table.to_string(), result.clone());
        Ok(result)
    }

    /// Get table-level options (engine, default charset/collation, row format,
    /// AUTO_INCREMENT counter).
    /// Without these the recreated table inherits the server/database defaults —
    /// most visibly a different collation.
    pub fn get_table_options(&mut self, table: &str) -> Result<TableOptions> {
        if let Some(opts) = self.table_options.get(table) {
            return Ok(opts.clone());
        }

        let row: Option<Row> = self.conn.exec_first(
            r#"
            SELECT ENGINE, TABLE_COLLATION, ROW_FORMAT, TABLE_TYPE, TABLE_COMMENT
            FROM INFORMATION_SCHEMA.TABLES
            WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
            "#,
            (table,),
        )?;

        let mut opts = TableOptions::default();
        if let Some(row) = row {
            opts.engine = row.get_opt("ENGINE").and_then(|r| r.ok());
            let collation: Option<String> = row.get_opt("TABLE_COLLATION").and_then(|r| r.ok());
            // A collation name is `<charset>_<...>`, so the charset is its prefix.
            opts.charset = collation
                .as_deref()
                .and_then(|c| c.split('_').next())
                .map(str::to_string);
            opts.collation = collation;
            opts.row_format = row.get_opt("ROW_FORMAT").and_then(|r| r.ok());
            // A view's comment is the word VIEW, not something to copy.
            let table_type: Option<String> = row.get_opt("TABLE_TYPE").and_then(|r| r.ok());
            if table_type.as_deref() == Some("BASE TABLE") {
                opts.comment = row
                    .get_opt::<String, _>("TABLE_COMMENT")
                    .and_then(|r| r.ok())
                    .filter(|comment| !comment.is_empty());
            }

            // The counter comes from SHOW CREATE TABLE, not INFORMATION_SCHEMA:
            // MySQL 8 caches the latter for up to a day, and even uncached it
            // reports one less than the real counter until the table is first
            // opened after a server restart.
            opts.auto_increment = self
                .get_create_ddl(table)?
                .and_then(|ddl| auto_increment_from_ddl(&ddl));
        }

        self.table_options.insert(table.to_string(), opts.clone());
        Ok(opts)
    }

    /// The table's `SHOW CREATE TABLE` statement, or `None` for a view.
    ///
    /// Read by position, not as a two-column row: for a view the statement
    /// answers four columns (the view, its definition, and two connection
    /// settings), and Magento has one in every install (`inventory_stock_1`).
    fn get_create_ddl(&mut self, table: &str) -> Result<Option<String>> {
        if let Some(ddl) = self.create_ddl.get(table) {
            return Ok(ddl.clone());
        }
        let create: Option<Row> = self
            .conn
            .query_first(format!("SHOW CREATE TABLE `{}`", escape_identifier(table)))?;
        let ddl = create
            .filter(|row| row.len() == 2)
            .and_then(|row| row.get_opt::<String, _>(1).and_then(|ddl| ddl.ok()));
        self.create_ddl.insert(table.to_string(), ddl.clone());
        Ok(ddl)
    }

    /// Discover foreign key constraints from MySQL's INFORMATION_SCHEMA.
    /// Returns single-column FK relations (composite FKs are skipped).
    pub fn discover_foreign_keys(&mut self) -> Result<Vec<Relation>> {
        let rows: Vec<Row> = self.conn.query(
            r#"
            SELECT
                TABLE_NAME, COLUMN_NAME,
                REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME,
                CONSTRAINT_NAME
            FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
            WHERE TABLE_SCHEMA = DATABASE()
              AND REFERENCED_TABLE_NAME IS NOT NULL
            "#,
        )?;

        // Group by constraint name to detect composite FKs
        let mut by_constraint: HashMap<String, Vec<(String, String, String, String)>> =
            HashMap::new();
        for row in &rows {
            let constraint: String = row
                .get_opt("CONSTRAINT_NAME")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            let from_table: String = row
                .get_opt("TABLE_NAME")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            let from_column: String = row
                .get_opt("COLUMN_NAME")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            let to_table: String = row
                .get_opt("REFERENCED_TABLE_NAME")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            let to_column: String = row
                .get_opt("REFERENCED_COLUMN_NAME")
                .and_then(|r| r.ok())
                .unwrap_or_default();
            by_constraint
                .entry(constraint)
                .or_default()
                .push((from_table, from_column, to_table, to_column));
        }

        // Only keep single-column constraints
        let mut relations = Vec::new();
        for (_constraint, columns) in by_constraint {
            if columns.len() == 1 {
                let (from_table, from_column, to_table, to_column) = columns.into_iter().next().unwrap();
                relations.push(Relation {
                    from_table,
                    from_column,
                    to_table,
                    to_column,
                });
            }
        }

        Ok(relations)
    }

    /// Capture full foreign key definitions from the source database so a load
    /// or import into a fresh target can reconstruct them (jibs otherwise only
    /// preserves the target's own pre-existing FKs across a reload).
    ///
    /// Unlike [`Self::discover_foreign_keys`] (which drives aggregate traversal
    /// and keeps only single-column relations), this keeps composite FKs and
    /// carries the `ON UPDATE` / `ON DELETE` actions. The referenced schema is
    /// intentionally dropped: the constraint is recreated in the target schema.
    pub fn capture_foreign_keys(&mut self) -> Result<Vec<ForeignKeyDef>> {
        type FkRow = (String, String, String, String, String, String, String);
        let rows: Vec<FkRow> = self.conn.query(
            "SELECT kcu.TABLE_NAME, kcu.CONSTRAINT_NAME, kcu.COLUMN_NAME, \
                    kcu.REFERENCED_TABLE_NAME, kcu.REFERENCED_COLUMN_NAME, \
                    rc.UPDATE_RULE, rc.DELETE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE kcu \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS rc \
               ON rc.CONSTRAINT_SCHEMA = kcu.CONSTRAINT_SCHEMA \
              AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
              AND rc.TABLE_NAME = kcu.TABLE_NAME \
             WHERE kcu.TABLE_SCHEMA = DATABASE() AND kcu.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY kcu.TABLE_NAME, kcu.CONSTRAINT_NAME, kcu.ORDINAL_POSITION",
        )?;

        // Rows are ordered so all parts of one constraint are contiguous and in
        // key order; fold consecutive parts into a single def.
        let mut defs: Vec<ForeignKeyDef> = Vec::new();
        for (table, constraint, column, ref_table, ref_column, update_rule, delete_rule) in rows {
            match defs.last_mut() {
                Some(last) if last.table == table && last.constraint == constraint => {
                    last.columns.push(column);
                    last.ref_columns.push(ref_column);
                }
                _ => defs.push(ForeignKeyDef {
                    table,
                    constraint,
                    columns: vec![column],
                    ref_table,
                    ref_columns: vec![ref_column],
                    update_rule,
                    delete_rule,
                }),
            }
        }
        Ok(defs)
    }

    /// Capture the source schema's triggers in creation order: per table, timing
    /// and event, `ACTION_ORDER` is the order they fire in, and recreating them
    /// in that order reproduces it.
    pub fn capture_triggers(&mut self) -> Result<Vec<TriggerDef>> {
        type TriggerRow = (String, String, String, String, String, String);
        let rows: Vec<TriggerRow> = self.conn.query(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, \
                    ACTION_STATEMENT, SQL_MODE \
             FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = DATABASE() \
             ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
        )?;
        Ok(rows
            .into_iter()
            .map(|(name, table, timing, event, statement, sql_mode)| TriggerDef {
                name,
                table,
                timing,
                event,
                statement,
                sql_mode,
            })
            .collect())
    }

    /// Capture the source schema's views, for the target to create after the
    /// tables are loaded. A view that can't be read (no SHOW VIEW privilege,
    /// or a view over a table that no longer exists) is warned about and
    /// skipped.
    pub fn capture_views(&mut self) -> Result<Vec<ViewDef>> {
        let mut views = Vec::new();
        for name in self.get_view_names()? {
            // SHOW CREATE VIEW: View, Create View, character_set_client,
            // collation_connection.
            let row: Option<Row> = match self
                .conn
                .query_first(format!("SHOW CREATE VIEW `{}`", escape_identifier(&name)))
            {
                Ok(row) => row,
                Err(e) => {
                    eprintln!("Warning: could not read view `{}`: {}", name, e);
                    continue;
                }
            };
            let Some(row) = row.filter(|row| row.len() >= 4) else {
                eprintln!("Warning: could not read view `{}`", name);
                continue;
            };
            let column = |i: usize| -> String {
                row.get_opt::<String, _>(i).and_then(|v| v.ok()).unwrap_or_default()
            };
            views.push(ViewDef {
                name: name.clone(),
                statement: crate::views::without_definer(&column(1)),
                character_set_client: column(2),
                collation_connection: column(3),
            });
        }
        Ok(views)
    }

    /// Get cached primary key for a table
    pub fn get_cached_primary_key(&self, table: &str) -> Option<&Vec<String>> {
        self.primary_keys.get(table)
    }

    /// Count rows in a table matching an optional WHERE clause (dry run)
    pub fn count_rows(&mut self, table: &str, where_clause: Option<&str>) -> Result<u64> {
        let mut query = format!("SELECT COUNT(*) FROM `{}`", escape_identifier(table));
        if let Some(clause) = where_clause {
            query.push_str(" WHERE ");
            query.push_str(clause);
        }
        let count: Option<u64> = self.conn.query_first(&query)?;
        Ok(count.unwrap_or(0))
    }

    /// Execute a query and return a streaming iterator over rows.
    /// This avoids loading all rows into memory at once.
    pub fn query_iter(
        &mut self,
        query: &str,
    ) -> Result<mysql::QueryResult<'_, '_, '_, mysql::Text>> {
        Ok(self.conn.query_iter(query)?)
    }

    /// Execute a parameterized query and return a streaming iterator over rows.
    /// This avoids loading all rows into memory at once.
    pub fn exec_iter<P: Into<mysql::Params>>(
        &mut self,
        query: &str,
        params: P,
    ) -> Result<mysql::QueryResult<'_, '_, '_, mysql::Binary>> {
        Ok(self.conn.exec_iter(query, params)?)
    }
}

/// The `AUTO_INCREMENT=<n>` table option from `SHOW CREATE TABLE` output, or
/// `None` when the table has none (no AUTO_INCREMENT column, or a counter
/// still at 1). Only the options after the column list are searched (SHOW
/// CREATE TABLE closes it with a `)` at the start of a line; newlines inside
/// comments and defaults are escaped), so the `AUTO_INCREMENT` column
/// attribute and a trailing PARTITION clause don't interfere.
fn auto_increment_from_ddl(ddl: &str) -> Option<u64> {
    let options = &ddl[ddl.find("\n)")? + 2..];
    let rest = &options[options.find(" AUTO_INCREMENT=")? + " AUTO_INCREMENT=".len()..];
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// Each column's definition in `SHOW CREATE TABLE` output, by column name:
/// the whole line, without its trailing comma.
///
/// Column definitions are the lines of the column list that start with a
/// backquoted name; keys and constraints start with a keyword. Newlines inside
/// comments and defaults are escaped, so a definition is always one line, and
/// a doubled backquote is a backquote in the name.
fn column_definitions_from_ddl(ddl: &str) -> HashMap<String, String> {
    let mut definitions = HashMap::new();
    for line in ddl.lines().skip(1) {
        if line.starts_with(')') {
            break;
        }
        let definition = line.trim_start();
        let Some(rest) = definition.strip_prefix('`') else {
            continue;
        };
        let mut name = String::new();
        let mut chars = rest.chars().peekable();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '`' {
                if chars.peek() == Some(&'`') {
                    chars.next();
                    name.push('`');
                } else {
                    closed = true;
                    break;
                }
            } else {
                name.push(c);
            }
        }
        if closed {
            let definition = definition.strip_suffix(',').unwrap_or(definition);
            definitions.insert(name, definition.to_string());
        }
    }
    definitions
}

/// Escape a MySQL identifier (table name, column name) for use in queries
/// This escapes backticks by doubling them
fn escape_identifier(s: &str) -> String {
    s.replace('`', "``")
}

/// Write a MySQL Value directly to a buffer in TSV format (zero-allocation hot path)
pub fn write_tsv_value(buf: &mut Vec<u8>, value: &MySqlValue) {
    match value {
        MySqlValue::NULL => buf.extend_from_slice(b"\\N"),
        // TSV escaping is byte-oriented, so arbitrary (non-UTF-8) bytes pass
        // through unchanged. Columns with binary types are hex-encoded by
        // TsvWriter before reaching this function.
        MySqlValue::Bytes(b) => escape_tsv_bytes(buf, b),
        MySqlValue::Int(i) => {
            let mut itoa_buf = itoa::Buffer::new();
            buf.extend_from_slice(itoa_buf.format(*i).as_bytes());
        }
        MySqlValue::UInt(u) => {
            let mut itoa_buf = itoa::Buffer::new();
            buf.extend_from_slice(itoa_buf.format(*u).as_bytes());
        }
        MySqlValue::Float(f) => {
            let mut ryu_buf = ryu::Buffer::new();
            buf.extend_from_slice(ryu_buf.format(*f).as_bytes());
        }
        MySqlValue::Double(d) => {
            let mut ryu_buf = ryu::Buffer::new();
            buf.extend_from_slice(ryu_buf.format(*d).as_bytes());
        }
        MySqlValue::Date(y, m, d, h, mi, s, us) => {
            use std::io::Write;
            if *h == 0 && *mi == 0 && *s == 0 && *us == 0 {
                let _ = write!(buf, "{:04}-{:02}-{:02}", y, m, d);
            } else if *us == 0 {
                let _ = write!(buf, "{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, m, d, h, mi, s);
            } else {
                let _ = write!(
                    buf,
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
                    y, m, d, h, mi, s, us
                );
            }
        }
        MySqlValue::Time(neg, d, h, m, s, us) => {
            use std::io::Write;
            let total_hours = (*d as u32) * 24 + (*h as u32);
            if *neg {
                buf.push(b'-');
            }
            if *us == 0 {
                let _ = write!(buf, "{:02}:{:02}:{:02}", total_hours, m, s);
            } else {
                let _ = write!(buf, "{:02}:{:02}:{:02}.{:06}", total_hours, m, s, us);
            }
        }
    }
}

/// Escape bytes for TSV format, writing directly to output buffer (zero-allocation)
///
/// Only ASCII special characters need escaping: \t, \n, \r, \\, \0
/// We scan for clean segments and copy them in bulk.
pub fn escape_tsv_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let replacement = match b {
            b'\\' => &b"\\\\"[..],
            b'\t' => &b"\\t"[..],
            b'\n' => &b"\\n"[..],
            b'\r' => &b"\\r"[..],
            b'\0' => &b"\\0"[..],
            _ => continue,
        };
        // Flush the clean segment before this special byte
        if start < i {
            buf.extend_from_slice(&bytes[start..i]);
        }
        buf.extend_from_slice(replacement);
        start = i + 1;
    }
    // Flush remaining clean segment
    if start < bytes.len() {
        buf.extend_from_slice(&bytes[start..]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_auto_increment_table_option() {
        let ddl = "CREATE TABLE `products` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `note` varchar(9) DEFAULT ')',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=1000 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci\n/*!50100 PARTITION BY HASH (`id`)\nPARTITIONS 4 */";
        assert_eq!(super::auto_increment_from_ddl(ddl), Some(1000));
    }

    #[test]
    fn reads_column_definitions() {
        // MySQL 8, with a comment holding a comma, a quote and a backquote, and
        // a backquote in a column name.
        let ddl = "CREATE TABLE `store` (\n  `store_id` smallint unsigned NOT NULL AUTO_INCREMENT COMMENT 'Store ID',\n  `website_id` smallint unsigned NOT NULL DEFAULT '0' COMMENT 'Website, it''s `id`',\n  `odd``name` varchar(9) DEFAULT NULL,\n  `updated_at` timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP\n  PRIMARY KEY (`store_id`),\n  KEY `STORE_WEBSITE_ID` (`website_id`),\n  CONSTRAINT `FK` FOREIGN KEY (`website_id`) REFERENCES `store_website` (`website_id`)\n) ENGINE=InnoDB COMMENT='Stores'";
        let defs = super::column_definitions_from_ddl(ddl);
        assert_eq!(defs.len(), 4);
        assert_eq!(
            defs["store_id"],
            "`store_id` smallint unsigned NOT NULL AUTO_INCREMENT COMMENT 'Store ID'"
        );
        assert_eq!(
            defs["website_id"],
            "`website_id` smallint unsigned NOT NULL DEFAULT '0' COMMENT 'Website, it''s `id`'"
        );
        assert_eq!(defs["odd`name"], "`odd``name` varchar(9) DEFAULT NULL");
        assert_eq!(
            defs["updated_at"],
            "`updated_at` timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"
        );
    }

    #[test]
    fn reads_mariadb_column_definitions() {
        let ddl = "CREATE TABLE `t` (\n  `id` int(10) unsigned NOT NULL AUTO_INCREMENT,\n  `created_at` timestamp NOT NULL DEFAULT current_timestamp(),\n  `data` longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DEFAULT NULL CHECK (json_valid(`data`)),\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb3 COLLATE=utf8mb3_general_ci";
        let defs = super::column_definitions_from_ddl(ddl);
        assert_eq!(defs.len(), 3);
        assert_eq!(
            defs["created_at"],
            "`created_at` timestamp NOT NULL DEFAULT current_timestamp()"
        );
        assert_eq!(
            defs["data"],
            "`data` longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DEFAULT NULL CHECK (json_valid(`data`))"
        );
    }

    #[test]
    fn no_auto_increment_table_option() {
        let ddl = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4";
        assert_eq!(super::auto_increment_from_ddl(ddl), None);
    }

    use super::*;

    fn escape_to_string(input: &[u8]) -> String {
        let mut buf = Vec::new();
        escape_tsv_bytes(&mut buf, input);
        String::from_utf8(buf).unwrap()
    }

    fn value_to_string(value: &MySqlValue) -> String {
        let mut buf = Vec::new();
        write_tsv_value(&mut buf, value);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn test_escape_tsv_bytes() {
        assert_eq!(escape_to_string(b"hello"), "hello");
        assert_eq!(escape_to_string(b"hello\tworld"), "hello\\tworld");
        assert_eq!(escape_to_string(b"line1\nline2"), "line1\\nline2");
        assert_eq!(escape_to_string(b"back\\slash"), "back\\\\slash");
        assert_eq!(escape_to_string(b"a\tb\nc\\d"), "a\\tb\\nc\\\\d");
    }

    #[test]
    fn test_write_tsv_value() {
        assert_eq!(value_to_string(&MySqlValue::NULL), "\\N");
        assert_eq!(value_to_string(&MySqlValue::Int(42)), "42");
        assert_eq!(value_to_string(&MySqlValue::UInt(100)), "100");
        assert_eq!(
            value_to_string(&MySqlValue::Bytes(b"hello".to_vec())),
            "hello"
        );
        assert_eq!(
            value_to_string(&MySqlValue::Bytes(b"hello\tworld".to_vec())),
            "hello\\tworld"
        );
    }
}

//! Create the source schema's views on the local database.
//!
//! Views carry no data: the server sends their definitions, and they are
//! created once the tables they read from are loaded, before post-processing
//! (so `after` statements can use them).

use anyhow::Result;
use mysql::prelude::*;
use mysql::Conn;
use tracing::{info, warn};

use jibs_protocol::ViewDef;

use crate::sql::{local_object_type, quote_identifier};

/// MySQL's "Table doesn't exist" error, which a view over a view that isn't
/// created yet gets.
const ER_NO_SUCH_TABLE: u16 = 1146;

/// Create `views`. With `replace`, a local view or table of the same name is
/// dropped first (the import mirrors the source); without (`--keep-tables`),
/// an existing one is kept. A view that reads from a view not created yet is
/// retried after the others. Failures are warned about with the statement to
/// run by hand, like triggers and foreign keys.
pub(crate) fn apply_views(conn: &mut Conn, views: &[ViewDef], replace: bool) -> Result<()> {
    if views.is_empty() {
        return Ok(());
    }
    let (charset, collation): (String, String) = conn
        .query_first("SELECT @@SESSION.character_set_client, @@SESSION.collation_connection")?
        .unwrap_or_default();

    let mut created = 0usize;
    let mut failed = 0usize;
    let mut pending: Vec<&ViewDef> = Vec::new();
    for view in views {
        match local_object_type(conn, &view.name)?.as_deref() {
            None => {}
            Some(_) if !replace => {
                info!("Keeping the local `{}` (--keep-tables)", view.name);
                continue;
            }
            Some("VIEW") => conn.query_drop(format!("DROP VIEW {}", quote_identifier(&view.name)))?,
            Some(_) => {
                info!(
                    "Dropping the local table `{}`: it is a view in the source",
                    view.name
                );
                conn.query_drop(format!("DROP TABLE {}", quote_identifier(&view.name)))?;
            }
        }
        pending.push(view);
    }

    // Views over views: create what can be created, then retry the rest
    // while that makes progress.
    loop {
        let mut retry: Vec<(&ViewDef, mysql::Error)> = Vec::new();
        let before = pending.len();
        for view in pending {
            match create_view(conn, view, &charset, &collation) {
                Ok(()) => created += 1,
                Err(mysql::Error::MySqlError(e)) if e.code == ER_NO_SUCH_TABLE => {
                    retry.push((view, mysql::Error::MySqlError(e)));
                }
                Err(e) => {
                    failed += 1;
                    warn_failed(view, &e);
                }
            }
        }
        if retry.is_empty() {
            break;
        }
        if retry.len() == before {
            for (view, e) in &retry {
                failed += 1;
                warn_failed(view, e);
            }
            break;
        }
        pending = retry.into_iter().map(|(view, _)| view).collect();
    }

    info!("Created {} views from the source schema", created);
    if failed > 0 {
        warn!("{} views could not be created (statements printed above)", failed);
    }
    Ok(())
}

/// Create one view under the character set and collation it had at the
/// source, then put the session's back.
fn create_view(
    conn: &mut Conn,
    view: &ViewDef,
    charset: &str,
    collation: &str,
) -> std::result::Result<(), mysql::Error> {
    if !view.character_set_client.is_empty() {
        conn.exec_drop("SET SESSION character_set_client = ?", (&view.character_set_client,))?;
    }
    if !view.collation_connection.is_empty() {
        conn.exec_drop("SET SESSION collation_connection = ?", (&view.collation_connection,))?;
    }
    let result = conn.query_drop(&view.statement);
    if !charset.is_empty() {
        conn.exec_drop("SET SESSION character_set_client = ?", (charset,))?;
    }
    if !collation.is_empty() {
        conn.exec_drop("SET SESSION collation_connection = ?", (collation,))?;
    }
    result
}

fn warn_failed(view: &ViewDef, e: &mysql::Error) {
    warn!(
        "Could not create view `{}`: {}\n  To create it manually: {}",
        view.name, e, view.statement
    );
}

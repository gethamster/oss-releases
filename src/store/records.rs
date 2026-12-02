//! Stored records are JSON text. The schema refuses any other value, and a
//! reader that still meets one names that record instead of failing a request
//! about any other record.
use rusqlite::{Connection, OptionalExtension, types::Value};
use serde::de::DeserializeOwned;
use std::{error::Error, fmt};

/// Tables whose `record_json` column holds one JSON record per row.
const RECORD_TABLES: [&str; 7] = [
    "source_revisions",
    "managed_projects",
    "managed_builds",
    "managed_actions",
    "managed_action_attempts",
    "managed_build_results",
    "managed_publications",
];
const RECORD_CHECK: &str = "CHECK(json_valid(record_json) AND typeof(record_json)='text')";

/// A stored record that this binary cannot read. Other records stay readable.
#[derive(Debug)]
pub struct InvalidRecord {
    pub table: &'static str,
    pub key: String,
    pub reason: String,
}

impl fmt::Display for InvalidRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {} record {} cannot be read: {}",
            self.table, self.key, self.reason
        )
    }
}

impl Error for InvalidRecord {}

impl InvalidRecord {
    /// One log line an operator alert can match.
    pub fn alert(&self) {
        eprintln!("ALERT releases invalid record: {self}");
    }
}

/// Decode one stored record. A value that is not JSON text, or JSON that is
/// not this record, is an [`InvalidRecord`] that names the row.
pub fn decode<T: DeserializeOwned>(
    table: &'static str,
    key: impl Into<String>,
    value: Value,
) -> Result<T, InvalidRecord> {
    let invalid = |reason: String| InvalidRecord {
        table,
        key: key.into(),
        reason,
    };
    match value {
        Value::Text(json) => {
            serde_json::from_str(&json).map_err(|error| invalid(error.to_string()))
        }
        Value::Blob(_) => Err(invalid("it is stored as a BLOB, not JSON text".into())),
        Value::Null => Err(invalid("it is stored as NULL, not JSON text".into())),
        Value::Integer(_) | Value::Real(_) => {
            Err(invalid("it is stored as a number, not JSON text".into()))
        }
    }
}

/// Add the JSON text check to each record table that does not have it yet.
///
/// SQLite adds a CHECK only by rebuilding the table. A BLOB that holds valid
/// JSON text is stored again as that text. A row that is still not JSON text
/// moves to `<table>_invalid` and is logged with an alert line, so the table
/// accepts the check and the rest of the rows stay readable.
pub(super) fn require_json_text(conn: &Connection) -> Result<(), Box<dyn Error>> {
    let mut pending = Vec::new();
    for table in RECORD_TABLES {
        if unchecked(conn, table)? {
            pending.push(table);
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    // Other tables reference record tables (managed_build_leases -> managed_builds),
    // and DROP TABLE on a referenced table fails while foreign keys are enforced.
    // SQLite's table rebuild procedure turns enforcement off around the
    // transaction (the pragma is a no-op inside one), checks every reference
    // before committing, then turns enforcement back on.
    let enforced: bool = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys=OFF")?;
    let rebuilt = rebuild_pending(conn, &pending);
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys=ON")?;
    }
    rebuilt
}

fn rebuild_pending(conn: &Connection, pending: &[&str]) -> Result<(), Box<dyn Error>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    for table in pending {
        // Another process may have added the check while this one waited.
        if unchecked(&tx, table)? {
            rebuild(&tx, table)?;
        }
    }
    let broken: i64 = tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
        row.get(0)
    })?;
    if broken > 0 {
        // Dropping the transaction rolls every rebuild back.
        return Err(format!(
            "record table rebuild would leave {broken} rows referencing missing records; nothing was changed"
        )
        .into());
    }
    tx.commit()?;
    Ok(())
}

fn unchecked(conn: &Connection, table: &str) -> Result<bool, Box<dyn Error>> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(sql.is_some_and(|sql| !sql.contains(RECORD_CHECK)))
}

fn rebuild(conn: &Connection, table: &str) -> Result<(), Box<dyn Error>> {
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |row| row.get(0),
    )?;
    let open = sql.find('(').ok_or("table definition has no columns")?;
    let close = sql.rfind(')').ok_or("table definition has no columns")?;
    let checked = format!("{table}__checked");
    conn.execute_batch(&format!(
        "CREATE TABLE \"{checked}\" {},{RECORD_CHECK})",
        &sql[open..close]
    ))?;
    let mut columns = Vec::new();
    let mut statement = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    for name in statement.query_map([], |row| row.get::<_, String>(1))? {
        columns.push(format!("\"{}\"", name?));
    }
    drop(statement);
    let names = columns.join(",");
    let repaired =
        "CASE WHEN typeof(record_json)='blob' THEN CAST(record_json AS TEXT) ELSE record_json END";
    let selected = columns
        .iter()
        .map(|name| {
            if name == "\"record_json\"" {
                repaired.to_string()
            } else {
                name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let valid = format!("typeof({repaired})='text' AND json_valid({repaired})");
    let invalid: i64 = conn.query_row(
        &format!("SELECT count(*) FROM \"{table}\" WHERE NOT coalesce({valid},0)"),
        [],
        |row| row.get(0),
    )?;
    if invalid > 0 {
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS \"{table}_invalid\" AS SELECT * FROM \"{table}\" WHERE 0;
             INSERT INTO \"{table}_invalid\" SELECT * FROM \"{table}\" WHERE NOT coalesce({valid},0);"
        ))?;
        eprintln!(
            "ALERT releases invalid record: moved {invalid} {table} rows that are not JSON text to {table}_invalid"
        );
    }
    let mut dependents = conn.prepare(
        "SELECT sql FROM sqlite_master WHERE tbl_name=?1 AND type IN ('index','trigger') AND sql IS NOT NULL",
    )?;
    let dependents = dependents
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    conn.execute_batch(&format!(
        "INSERT INTO \"{checked}\"({names}) SELECT {selected} FROM \"{table}\" WHERE coalesce({valid},0);
         DROP TABLE \"{table}\";
         ALTER TABLE \"{checked}\" RENAME TO \"{table}\";"
    ))?;
    for sql in dependents {
        conn.execute_batch(&sql)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn record_tables_refuse_values_that_are_not_json_text() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("releases.db")).unwrap();
        let refused = |sql: &str| {
            let error = store.conn.execute_batch(sql).unwrap_err().to_string();
            assert!(error.contains("CHECK constraint failed"), "{sql}: {error}");
        };
        for value in ["CAST('{}' AS BLOB)", "'not json'"] {
            refused(&format!(
                "INSERT INTO managed_projects VALUES('t','p',1,{value})"
            ));
            refused(&format!(
                "INSERT INTO managed_builds VALUES('b','t','p',{value})"
            ));
            refused(&format!(
                "INSERT INTO source_revisions VALUES('s','t','p',{value})"
            ));
        }
        store
            .conn
            .execute_batch("INSERT INTO managed_projects VALUES('t','p',1,'{}')")
            .unwrap();
        refused("UPDATE managed_projects SET record_json=CAST(record_json AS BLOB)");
    }

    #[test]
    fn opening_an_older_database_repairs_or_sets_aside_unreadable_records() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("releases.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE managed_projects (tenant_id TEXT NOT NULL, project_id TEXT NOT NULL,
                    revision INTEGER NOT NULL, record_json TEXT NOT NULL, PRIMARY KEY(tenant_id,project_id));
                 CREATE TABLE managed_builds (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL,
                    project_id TEXT NOT NULL, record_json TEXT NOT NULL);
                 CREATE INDEX managed_builds_revision_state ON managed_builds(
                    tenant_id, project_id, json_extract(record_json,'$.configuration.revision'),
                    json_extract(record_json,'$.state'));
                 INSERT INTO managed_projects VALUES('t','text',1,'{\"mode\":\"publish\"}');
                 INSERT INTO managed_projects VALUES('t','blob',2,CAST('{\"mode\":\"deploy\"}' AS BLOB));
                 INSERT INTO managed_projects VALUES('t','broken',3,CAST('{\"mode\":' AS BLOB));
                 INSERT INTO managed_builds VALUES('b','t','text','{\"state\":\"queued\"}');",
            )
            .unwrap();
        }
        Store::check(&path).unwrap();
        let store = Store::open(&path).unwrap();
        let rows: Vec<(String, String, String)> = store
            .conn
            .prepare("SELECT project_id,typeof(record_json),record_json FROM managed_projects ORDER BY project_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("blob".into(), "text".into(), "{\"mode\":\"deploy\"}".into()),
                (
                    "text".into(),
                    "text".into(),
                    "{\"mode\":\"publish\"}".into()
                ),
            ]
        );
        let set_aside: (String, i64) = store
            .conn
            .query_row(
                "SELECT project_id,revision FROM managed_projects_invalid",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(set_aside, ("broken".into(), 3));
        let index: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='managed_builds_revision_state'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);
        assert!(
            store
                .conn
                .execute_batch("INSERT INTO managed_projects VALUES('t','x',1,CAST('{}' AS BLOB))")
                .is_err()
        );
        drop(store);
        // The next open finds every check in place and changes nothing.
        Store::open(&path).unwrap();
    }

    /// An older database whose record tables are referenced by other tables, as
    /// Foundry's is: managed_build_leases and managed_build_results point at
    /// managed_builds, managed_action_leases at managed_actions.
    fn referenced_record_tables(path: &std::path::Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE managed_builds (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL,
                project_id TEXT NOT NULL, record_json TEXT NOT NULL);
             CREATE TABLE managed_build_leases (build_id TEXT PRIMARY KEY REFERENCES managed_builds(id),
                worker TEXT NOT NULL, token TEXT NOT NULL, expires_at INTEGER NOT NULL);
             CREATE TABLE managed_build_results (build_id TEXT PRIMARY KEY REFERENCES managed_builds(id),
                token TEXT NOT NULL, record_json TEXT NOT NULL);
             CREATE TABLE managed_actions(id TEXT PRIMARY KEY,tenant_id TEXT NOT NULL,
                project_id TEXT NOT NULL,record_json TEXT NOT NULL);
             CREATE TABLE managed_action_leases(action_id TEXT PRIMARY KEY REFERENCES managed_actions(id),
                worker TEXT NOT NULL,token TEXT NOT NULL,expires_at INTEGER NOT NULL);
             INSERT INTO managed_builds VALUES('b1','t','p','{\"state\":\"running\"}');
             INSERT INTO managed_builds VALUES('b2','t','p',CAST('{\"state\":\"succeeded\"}' AS BLOB));
             INSERT INTO managed_build_leases VALUES('b1','w','token',1);
             INSERT INTO managed_build_results VALUES('b2','token','{}');
             INSERT INTO managed_actions VALUES('a','t','p','{}');
             INSERT INTO managed_action_leases VALUES('a','w','token',1);",
        )
        .unwrap();
    }

    #[test]
    fn referenced_record_tables_are_rebuilt_and_keep_their_references() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("releases.db");
        referenced_record_tables(&path);
        let store = Store::open(&path).unwrap();
        let count = |sql: &str| -> i64 { store.conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM managed_builds"), 2);
        assert_eq!(count("SELECT count(*) FROM managed_build_leases"), 1);
        assert_eq!(count("SELECT count(*) FROM managed_build_results"), 1);
        assert_eq!(count("SELECT count(*) FROM managed_action_leases"), 1);
        assert_eq!(
            count("SELECT count(*) FROM managed_builds WHERE typeof(record_json)='text'"),
            2
        );
        assert_eq!(count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
        assert_eq!(
            count("SELECT count(*) FROM sqlite_master WHERE name LIKE '%_invalid'"),
            0
        );
        assert!(!unchecked(&store.conn, "managed_builds").unwrap());
        // Enforcement is back on: a lease for a missing build is refused.
        assert_eq!(count("PRAGMA foreign_keys"), 1);
        assert!(
            store
                .conn
                .execute_batch("INSERT INTO managed_build_leases VALUES('missing','w','token',1)")
                .is_err()
        );
    }

    #[test]
    fn a_rebuild_that_would_orphan_references_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("releases.db");
        referenced_record_tables(&path);
        {
            // Action x cannot be read, so it would move to managed_actions_invalid
            // and leave its lease pointing at nothing.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO managed_actions VALUES('x','t','p',CAST('{\"state\":' AS BLOB));
                 INSERT INTO managed_action_leases VALUES('x','w','token',1);",
            )
            .unwrap();
        }
        let error = Store::open(&path)
            .err()
            .expect("rebuild must refuse")
            .to_string();
        assert!(error.contains("referencing missing records"), "{error}");
        let conn = Connection::open(&path).unwrap();
        assert!(unchecked(&conn, "managed_builds").unwrap());
        assert!(unchecked(&conn, "managed_actions").unwrap());
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM managed_actions"), 2);
        assert_eq!(
            count("SELECT count(*) FROM managed_builds WHERE typeof(record_json)='blob'"),
            1
        );
        assert_eq!(
            count("SELECT count(*) FROM sqlite_master WHERE name LIKE '%_invalid'"),
            0
        );
    }

    #[test]
    fn an_unreadable_project_is_named_and_others_stay_readable() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("releases.db")).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO managed_projects VALUES('t','shape',1,'{\"mode\":\"unknown\"}');
                 PRAGMA ignore_check_constraints=ON;
                 INSERT INTO managed_projects VALUES('t','blob',1,CAST('{}' AS BLOB));
                 PRAGMA ignore_check_constraints=OFF;",
            )
            .unwrap();
        for project in ["shape", "blob"] {
            let error = store.managed_project("t", project).unwrap_err();
            let invalid = error.downcast::<InvalidRecord>().unwrap();
            assert_eq!(invalid.key, format!("t/{project}"));
        }
        assert_eq!(
            store.managed_project_revision("t", "blob").unwrap(),
            Some(1)
        );
        assert!(store.managed_project("t", "missing").unwrap().is_none());
        assert!(
            crate::managed::readable_projects(&store.conn, "t")
                .unwrap()
                .is_empty()
        );
        assert!(crate::managed::all_projects(&store.conn, "t").is_err());
    }
}

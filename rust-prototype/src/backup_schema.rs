//! Validate structural compatibility against the same migrations used on first boot.
use rusqlite::Connection;
use std::collections::HashSet;

type Names = HashSet<String>;

fn names(conn: &Connection, sql: &str, table: &str) -> rusqlite::Result<Names> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([table], |r| r.get(0))?;
    rows.collect()
}

fn compatible(expected: &Connection, actual: &Connection, table: &str) -> rusqlite::Result<bool> {
    // Compare ordered column names, not SQLite's generated index names or FK IDs.
    let primary = "SELECT json_array(pk,name) FROM pragma_table_info(?) WHERE pk>0";
    if names(expected, primary, table)? != names(actual, primary, table)? {
        return Ok(false);
    }
    for sql in [
        "SELECT name FROM pragma_table_info(?)",
        "SELECT name FROM pragma_table_info(?) WHERE [notnull]",
        "SELECT json_group_array(c.name ORDER BY c.seqno)
         FROM pragma_index_list(?) i JOIN pragma_index_info(i.name) c
         WHERE i.[unique] AND NOT i.partial GROUP BY i.name",
        "SELECT json_group_array(json_array([table],[from],[to],on_update,on_delete,[match]) ORDER BY seq)
         FROM pragma_foreign_key_list(?) GROUP BY id",
    ] {
        if !names(expected, sql, table)?.is_subset(&names(actual, sql, table)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn validate(conn: &Connection) -> Result<(), Box<dyn std::error::Error>> {
    let mut expected = Connection::open_in_memory()?;
    crate::db_init::migrate(&mut expected)?;
    let mut tables = expected.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    for name in tables.query_map([], |r| r.get::<_, String>(0))? {
        let table = name?;
        if !compatible(&expected, conn, &table)? {
            return Err(format!("В резервной копии повреждена структура таблицы {table}").into());
        }
    }
    if conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("Резервная копия содержит нарушенные связи между таблицами".into());
    }
    Ok(())
}

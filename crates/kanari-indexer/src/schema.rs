// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Database schema definitions and initialization

use rusqlite::{Connection, Result as SqliteResult};

fn table_has_column(conn: &Connection, table: &str, column: &str) -> SqliteResult<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let columns = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for entry in columns {
        if entry? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn table_column_is_not_null(conn: &Connection, table: &str, column: &str) -> SqliteResult<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            let not_null: i64 = row.get(3)?;
            return Ok(not_null != 0);
        }
    }
    Ok(false)
}

fn drop_transactions_nonce_column(conn: &Connection) -> SqliteResult<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(transactions)")?;
    let columns =
        stmt.query_map([], |row| row.get::<_, String>(1))?.collect::<SqliteResult<Vec<_>>>()?;
    drop(stmt);

    if !columns.iter().any(|c| c == "nonce" || c == "sequence_number") {
        return Ok(());
    }

    let canonical = [
        "id",
        "tx_hash",
        "block_height",
        "sender",
        "tx_type",
        "gas_limit",
        "gas_price",
        "gas_used",
        "status",
        "signature",
        "raw_data",
        "timestamp",
        "created_at",
    ];
    let selected = canonical
        .iter()
        .filter(|column| columns.iter().any(|c| c == **column))
        .copied()
        .collect::<Vec<_>>()
        .join(", ");

    // Dropping the legacy parent table must not cascade-delete indexed events,
    // and child tables must keep pointing at the canonical `transactions` name.
    let foreign_keys_enabled =
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))? != 0;
    conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE;")?;
    let migration = conn.execute_batch(&format!(
        "
        DROP INDEX IF EXISTS idx_transactions_hash;
        DROP INDEX IF EXISTS idx_transactions_sender;
        DROP INDEX IF EXISTS idx_transactions_block;
        DROP INDEX IF EXISTS idx_transactions_type;

        CREATE TABLE transactions_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT NOT NULL UNIQUE,
            block_height INTEGER NOT NULL,
            sender TEXT NOT NULL,
            tx_type TEXT NOT NULL,
            gas_limit INTEGER NOT NULL,
            gas_price INTEGER NOT NULL,
            gas_used INTEGER DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'success',
            signature TEXT NOT NULL,
            raw_data BLOB,
            timestamp INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        INSERT INTO transactions_new ({selected})
        SELECT {selected} FROM transactions;

        DROP TABLE transactions;
        ALTER TABLE transactions_new RENAME TO transactions;

        CREATE INDEX IF NOT EXISTS idx_transactions_hash ON transactions(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_transactions_sender ON transactions(sender);
        CREATE INDEX IF NOT EXISTS idx_transactions_block ON transactions(block_height);
        CREATE INDEX IF NOT EXISTS idx_transactions_type ON transactions(tx_type);
        "
    ));
    match migration {
        Ok(()) => conn.execute_batch("COMMIT;")?,
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK;");
            if foreign_keys_enabled {
                conn.execute_batch("PRAGMA foreign_keys = ON;")?;
            }
            return Err(error);
        }
    }
    if foreign_keys_enabled {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    }
    Ok(())
}

fn migrate_events_tx_hash_schema(conn: &Connection) -> SqliteResult<()> {
    if !table_has_column(conn, "events", "tx_hash")?
        || !table_column_is_not_null(conn, "events", "tx_hash")?
    {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let migration = conn.execute_batch(
        "
        DROP INDEX IF EXISTS idx_events_key;
        DROP INDEX IF EXISTS idx_events_tx;
        DROP INDEX IF EXISTS idx_events_block;
        DROP INDEX IF EXISTS idx_events_type;

        ALTER TABLE events RENAME TO events_legacy_tx_hash_migration;

        CREATE TABLE events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            event_key TEXT NOT NULL,
            sequence_number INTEGER NOT NULL,
            type_tag TEXT NOT NULL,
            event_data BLOB,
            tx_hash TEXT,
            block_height INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        INSERT INTO events (
            id, event_key, sequence_number, type_tag, event_data, tx_hash, block_height, created_at
        )
        SELECT
            id, event_key, sequence_number, type_tag, event_data, tx_hash, block_height, created_at
        FROM events_legacy_tx_hash_migration;

        DROP TABLE events_legacy_tx_hash_migration;

        CREATE INDEX IF NOT EXISTS idx_events_key ON events(event_key);
        CREATE INDEX IF NOT EXISTS idx_events_tx ON events(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_events_block ON events(block_height);
        CREATE INDEX IF NOT EXISTS idx_events_type ON events(type_tag);
        ",
    );
    match migration {
        Ok(()) => conn.execute_batch("COMMIT;")?,
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK;");
            return Err(error);
        }
    }

    Ok(())
}

/// Initialize the database schema
pub fn initialize_schema(conn: &Connection) -> SqliteResult<()> {
    // Create blocks table
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS blocks (
            height INTEGER PRIMARY KEY,
            hash TEXT NOT NULL UNIQUE,
            prev_hash TEXT NOT NULL,
            state_root TEXT NOT NULL,
            merkle_root TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            tx_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT DEFAULT (datetime('now'))
        );

        CREATE INDEX IF NOT EXISTS idx_blocks_hash ON blocks(hash);
        CREATE INDEX IF NOT EXISTS idx_blocks_timestamp ON blocks(timestamp);

        -- Create transactions table
        CREATE TABLE IF NOT EXISTS transactions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT NOT NULL UNIQUE,
            block_height INTEGER NOT NULL,
            sender TEXT NOT NULL,
            tx_type TEXT NOT NULL,
            gas_limit INTEGER NOT NULL,
            gas_price INTEGER NOT NULL,
            gas_used INTEGER DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'success',
            signature TEXT NOT NULL,
            raw_data BLOB,
            timestamp INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_transactions_hash ON transactions(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_transactions_sender ON transactions(sender);
        CREATE INDEX IF NOT EXISTS idx_transactions_block ON transactions(block_height);
        CREATE INDEX IF NOT EXISTS idx_transactions_type ON transactions(tx_type);

        -- Create transaction arguments table (for ExecuteFunction args)
        CREATE TABLE IF NOT EXISTS transaction_args (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT NOT NULL,
            arg_index INTEGER NOT NULL,
            arg_value BLOB,
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_transaction_args_tx ON transaction_args(tx_hash);

        -- Create events table
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            event_key TEXT NOT NULL,
            sequence_number INTEGER NOT NULL,
            type_tag TEXT NOT NULL,
            event_data BLOB,
            tx_hash TEXT,
            block_height INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_events_key ON events(event_key);
        CREATE INDEX IF NOT EXISTS idx_events_tx ON events(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_events_block ON events(block_height);
        CREATE INDEX IF NOT EXISTS idx_events_type ON events(type_tag);

        -- Create coins table
        CREATE TABLE IF NOT EXISTS coins (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            coin_type TEXT NOT NULL,
            balance INTEGER NOT NULL DEFAULT 0,
            is_frozen INTEGER NOT NULL DEFAULT 0,
            created_tx_hash TEXT,
            last_updated_tx_hash TEXT,
            created_at TEXT DEFAULT (datetime('now')),
            updated_at TEXT DEFAULT (datetime('now'))
        );

        CREATE INDEX IF NOT EXISTS idx_coins_owner ON coins(owner);
        CREATE INDEX IF NOT EXISTS idx_coins_type ON coins(coin_type);

        -- Create owner balances table (aggregated view)
        CREATE TABLE IF NOT EXISTS owner_balances (
            address TEXT NOT NULL,
            coin_type TEXT NOT NULL,
            total_balance INTEGER NOT NULL DEFAULT 0,
            coin_count INTEGER NOT NULL DEFAULT 0,
            last_updated TEXT DEFAULT (datetime('now')),
            PRIMARY KEY (address, coin_type)
        );

        CREATE INDEX IF NOT EXISTS idx_owner_balances_address ON owner_balances(address);
        CREATE INDEX IF NOT EXISTS idx_owner_balances_coin_type ON owner_balances(coin_type);

        -- Create object locked supply change events table (structured escrow events)
        CREATE TABLE IF NOT EXISTS object_locked_supply_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT,
            block_height INTEGER NOT NULL,
            object_id TEXT NOT NULL,
            token_type TEXT NOT NULL,
            amount INTEGER NOT NULL DEFAULT 0,
            action INTEGER NOT NULL DEFAULT 0,
            action_label TEXT NOT NULL,
            actor TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_tx ON object_locked_supply_events(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_block ON object_locked_supply_events(block_height);
        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_object ON object_locked_supply_events(object_id);
        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_type ON object_locked_supply_events(token_type);
        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_action ON object_locked_supply_events(action);
        CREATE INDEX IF NOT EXISTS idx_object_locked_supply_actor ON object_locked_supply_events(actor);

        -- Create KRC-1155 semi-fungible token events table
        CREATE TABLE IF NOT EXISTS krc_1155_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT,
            block_height INTEGER NOT NULL,
            token_type TEXT NOT NULL,
            action TEXT NOT NULL,
            amount INTEGER NOT NULL DEFAULT 0,
            sender TEXT,
            recipient TEXT,
            owner TEXT,
            timestamp INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_krc_1155_tx ON krc_1155_events(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_krc_1155_block ON krc_1155_events(block_height);
        CREATE INDEX IF NOT EXISTS idx_krc_1155_token ON krc_1155_events(token_type);
        CREATE INDEX IF NOT EXISTS idx_krc_1155_action ON krc_1155_events(action);
        CREATE INDEX IF NOT EXISTS idx_krc_1155_sender ON krc_1155_events(sender);
        CREATE INDEX IF NOT EXISTS idx_krc_1155_recipient ON krc_1155_events(recipient);

        -- Create KRC-721 NFT events table
        CREATE TABLE IF NOT EXISTS krc_721_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT,
            block_height INTEGER NOT NULL,
            object_id TEXT NOT NULL,
            creator TEXT NOT NULL,
            collection_id TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            created_at TEXT DEFAULT (datetime('now')),
            FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
            FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_krc_721_tx ON krc_721_events(tx_hash);
        CREATE INDEX IF NOT EXISTS idx_krc_721_block ON krc_721_events(block_height);
        CREATE INDEX IF NOT EXISTS idx_krc_721_object ON krc_721_events(object_id);
        CREATE INDEX IF NOT EXISTS idx_krc_721_creator ON krc_721_events(creator);
        CREATE INDEX IF NOT EXISTS idx_krc_721_collection ON krc_721_events(collection_id);

        -- Create indexer metadata table
        CREATE TABLE IF NOT EXISTS indexer_metadata (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at TEXT DEFAULT (datetime('now'))
        );

        -- Insert initial metadata
        INSERT OR IGNORE INTO indexer_metadata (key, value) VALUES ('version', '1');
        INSERT OR IGNORE INTO indexer_metadata (key, value) VALUES ('last_indexed_height', '0');
        ",
    )?;

    drop_transactions_nonce_column(conn)?;
    migrate_events_tx_hash_schema(conn)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_legacy_transaction_nonce_without_losing_events() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            "
            PRAGMA foreign_keys=ON;
            CREATE TABLE blocks (
                height INTEGER PRIMARY KEY,
                hash TEXT NOT NULL,
                prev_hash TEXT NOT NULL,
                state_root TEXT NOT NULL,
                merkle_root TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                tx_count INTEGER NOT NULL,
                created_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE transactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tx_hash TEXT NOT NULL UNIQUE,
                block_height INTEGER NOT NULL,
                sender TEXT NOT NULL,
                tx_type TEXT NOT NULL,
                nonce INTEGER NOT NULL,
                gas_limit INTEGER NOT NULL,
                gas_price INTEGER NOT NULL,
                gas_used INTEGER DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'success',
                signature TEXT NOT NULL,
                raw_data BLOB,
                timestamp INTEGER NOT NULL,
                created_at TEXT DEFAULT (datetime('now')),
                FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_key TEXT NOT NULL,
                sequence_number INTEGER NOT NULL,
                type_tag TEXT NOT NULL,
                event_data BLOB,
                tx_hash TEXT,
                block_height INTEGER NOT NULL,
                created_at TEXT DEFAULT (datetime('now')),
                FOREIGN KEY (tx_hash) REFERENCES transactions(tx_hash) ON DELETE CASCADE,
                FOREIGN KEY (block_height) REFERENCES blocks(height) ON DELETE CASCADE
            );
            INSERT INTO blocks (height, hash, prev_hash, state_root, merkle_root, timestamp, tx_count)
            VALUES (1, 'block', 'genesis', 'state', 'merkle', 1, 1);
            INSERT INTO transactions
                (tx_hash, block_height, sender, tx_type, nonce, gas_limit, gas_price, signature, timestamp)
            VALUES ('0xabc', 1, '0x1', 'transfer', 7, 100, 1, 'sig', 1);
            INSERT INTO events (event_key, sequence_number, type_tag, tx_hash, block_height)
            VALUES ('key', 1, 'T', '0xabc', 1);
            ",
        )
        .expect("legacy schema");

        drop_transactions_nonce_column(&conn).expect("nonce migration");

        let columns = {
            let mut stmt = conn.prepare("PRAGMA table_info(transactions)").expect("pragma");
            stmt.query_map([], |row| row.get::<_, String>(1))
                .expect("columns")
                .collect::<SqliteResult<Vec<_>>>()
                .expect("columns")
        };
        assert!(!columns.iter().any(|column| column == "nonce" || column == "sequence_number"));
        assert_eq!(
            conn.query_row(
                "SELECT gas_limit FROM transactions WHERE tx_hash = '0xabc'",
                [],
                |row| { row.get::<_, i64>(0) }
            )
            .expect("migrated transaction"),
            100
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get::<_, i64>(0))
                .expect("events preserved"),
            1
        );
        let event_fk = conn
            .prepare("PRAGMA foreign_key_list(events)")
            .expect("fk pragma")
            .query_map([], |row| row.get::<_, String>(2))
            .expect("fk rows")
            .collect::<SqliteResult<Vec<_>>>()
            .expect("fk rows");
        assert!(event_fk.iter().any(|table| table == "transactions"));
        let mut fk_check = conn.prepare("PRAGMA foreign_key_check").expect("fk check");
        let violations = fk_check.query_map([], |_| Ok(())).expect("fk check rows").count();
        assert_eq!(violations, 0);
    }
}

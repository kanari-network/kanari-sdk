// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Database schema definitions and initialization

use rusqlite::{Connection, Result as SqliteResult};

fn table_has_column(conn: &Connection, table: &str, column: &str) -> SqliteResult<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    stmt.query_map([], |row| row.get::<_, String>(1))?
        .try_fold(false, |found, name| Ok(found || name? == column))
}

fn schema_rebuild_error(details: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        details.into(),
    )))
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

    // Legacy indexer schemas are not migrated: the indexer database is
    // derived data and an old database must be rebuilt from the chain.
    // Detect the known incompatible layouts here so startup reports the
    // repair action instead of failing later on an unrelated query.
    if table_has_column(conn, "transactions", "nonce")?
        || table_has_column(conn, "transactions", "sequence_number")?
    {
        return Err(schema_rebuild_error(
            "legacy indexer schema detected; delete the indexer database and rebuild it from the chain",
        ));
    }

    Ok(())
}

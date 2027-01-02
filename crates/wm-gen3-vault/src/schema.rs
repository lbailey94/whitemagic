use rusqlite::{Connection, Result};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// HKDF info string for the SQLCipher Tacit Vault DEK.
pub const VAULT_DEK_INFO: &str = "wm/vault-dek/v1/tacit_vault";

/// HKDF info string for the Codex (high-integrity engineering) vault domain.
pub const VAULT_DEK_INFO_CODEX: &str = "wm/vault-dek/v1/codex";

/// HKDF info string for the CreativeLore (exploratory mythos/echo) vault domain.
pub const VAULT_DEK_INFO_CREATIVE_LORE: &str = "wm/vault-dek/v1/creative_lore";

/// Cryptographically isolated vault domains backed by distinct HKDF-SHA256 DEKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VaultDomain {
    Codex,
    CreativeLore,
}

impl VaultDomain {
    /// Distinct HKDF-SHA256 domain-separation info label.
    #[must_use]
    pub const fn hkdf_info(self) -> &'static str {
        match self {
            Self::Codex => VAULT_DEK_INFO_CODEX,
            Self::CreativeLore => VAULT_DEK_INFO_CREATIVE_LORE,
        }
    }

    /// Derive a 256-bit domain-scoped SQLCipher DEK from raw root key material.
    #[must_use]
    pub fn derive_dek(self, root_key: &[u8]) -> [u8; 32] {
        wm_gen3_core::kdf::hkdf32(root_key, self.hkdf_info())
    }

    /// Derive a 256-bit domain-scoped SQLCipher DEK from canonical env/config material.
    #[must_use]
    pub fn derive_dek_from_material(self, material: &str) -> [u8; 32] {
        let root = wm_gen3_core::kdf::root_bytes(material);
        self.derive_dek(&root)
    }

    /// Derive a 256-bit domain-scoped SQLCipher DEK from an unlocked `AtRestState` scope DEK.
    #[must_use]
    pub fn derive_dek_from_at_rest(
        self,
        state: &wm_gen3_core::at_rest::AtRestState,
    ) -> Option<[u8; 32]> {
        state
            .galaxy_dek(wm_gen3_core::at_rest::RECORD_SCOPE)
            .map(|scope_dek| self.derive_dek(scope_dek))
    }
}

/// Derive a 256-bit SQLCipher DEK from raw root key material via HKDF-SHA256.
#[must_use]
pub fn derive_vault_dek(root_key: &[u8]) -> [u8; 32] {
    wm_gen3_core::kdf::hkdf32(root_key, VAULT_DEK_INFO)
}

/// Derive a 256-bit SQLCipher DEK from canonical env/config key material.
#[must_use]
pub fn derive_vault_dek_from_material(material: &str) -> [u8; 32] {
    let root = wm_gen3_core::kdf::root_bytes(material);
    derive_vault_dek(&root)
}

/// Derive a 256-bit SQLCipher DEK from an unlocked `AtRestState` record-scope DEK.
#[must_use]
pub fn derive_vault_dek_from_at_rest(
    state: &wm_gen3_core::at_rest::AtRestState,
) -> Option<[u8; 32]> {
    state
        .galaxy_dek(wm_gen3_core::at_rest::RECORD_SCOPE)
        .map(|scope_dek| derive_vault_dek(scope_dek))
}

/// Apply a raw 256-bit SQLCipher key, enforce `cipher_memory_security = ON`,
/// and fail closed if the database cannot be decrypted.
pub fn apply_sqlcipher_key(conn: &Connection, dek: &[u8; 32]) -> Result<()> {
    let mut hex = String::with_capacity(64);
    for b in dek {
        let _ = write!(&mut hex, "{b:02x}");
    }
    conn.execute_batch(&format!(
        "PRAGMA cipher_memory_security = ON;\nPRAGMA key = \"x'{hex}'\";"
    ))?;
    conn.query_row("SELECT count(*) FROM sqlite_master;", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(())
}

/// Query the active `PRAGMA cipher_memory_security` state (`1` = ON, `0` = OFF).
pub fn query_cipher_memory_security(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA cipher_memory_security;", [], |r| {
        match r.get_ref(0)? {
            rusqlite::types::ValueRef::Integer(v) => Ok(v),
            rusqlite::types::ValueRef::Text(bytes) => {
                let s = std::str::from_utf8(bytes).unwrap_or("").trim();
                if s == "1" || s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true") {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            _ => Ok(0),
        }
    })
}

/// Execute `PRAGMA wal_checkpoint(TRUNCATE);` to flush and truncate WAL frames on domain switch/purge.
pub fn wal_checkpoint_truncate(conn: &Connection) -> Result<(i64, i64, i64)> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })
}

/// Checkpoint-truncate the WAL and close the SQLCipher connection cleanly.
pub fn checkpoint_truncate_and_close(conn: Connection) -> Result<()> {
    let _ = wal_checkpoint_truncate(&conn)?;
    drop(conn);
    Ok(())
}

/// Open or initialize an encrypted companion tacit vault SQLCipher database.
pub fn open_encrypted_vault_db<P: AsRef<Path>>(path: P, dek: &[u8; 32]) -> Result<Connection> {
    let conn = Connection::open(path)?;
    apply_sqlcipher_key(&conn, dek)?;
    configure_vault_pragmas(&conn)?;
    init_vault_schema(&conn)?;
    Ok(conn)
}

/// Open or initialize a domain-isolated encrypted SQLCipher vault database.
pub fn open_domain_vault_db<P: AsRef<Path>>(
    path: P,
    _domain: VaultDomain,
    dek: &[u8; 32],
) -> Result<Connection> {
    open_encrypted_vault_db(path, dek)
}

type DomainConnMap = HashMap<(VaultDomain, PathBuf), Arc<Mutex<Connection>>>;

/// Persistent singleton/pool-safe registry of domain-scoped SQLCipher connections.
///
/// Reuses one opened connection per `(VaultDomain, path)` so SQLCipher key derivation
/// is never re-executed per query, and checkpoints/truncates WAL on domain purge/eviction.
#[derive(Default)]
pub struct DomainVaultPool {
    conns: Mutex<DomainConnMap>,
}

impl DomainVaultPool {
    /// Create a new empty domain vault connection pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the persistent connection for `(domain, path)`, opening and keying it once.
    pub fn get_or_open<P: AsRef<Path>>(
        &self,
        path: P,
        domain: VaultDomain,
        dek: &[u8; 32],
    ) -> Result<Arc<Mutex<Connection>>> {
        let key = (domain, path.as_ref().to_path_buf());
        let mut guard = self.conns.lock().expect("DomainVaultPool mutex poisoned");
        if let Some(existing) = guard.get(&key) {
            return Ok(Arc::clone(existing));
        }
        let conn = open_domain_vault_db(&key.1, domain, dek)?;
        let handle = Arc::new(Mutex::new(conn));
        guard.insert(key, Arc::clone(&handle));
        Ok(handle)
    }

    /// Checkpoint-truncate WAL and evict a domain's connection(s) on domain switch or purge.
    pub fn purge_domain(&self, domain: VaultDomain) -> Result<usize> {
        let removed: Vec<Arc<Mutex<Connection>>> = {
            let mut guard = self.conns.lock().expect("DomainVaultPool mutex poisoned");
            let keys: Vec<(VaultDomain, PathBuf)> = guard
                .keys()
                .filter(|(d, _)| *d == domain)
                .cloned()
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(c) = guard.remove(&k) {
                    out.push(c);
                }
            }
            out
        };
        let count = removed.len();
        for handle in removed {
            let conn = handle.lock().expect("Domain connection mutex poisoned");
            let _ = wal_checkpoint_truncate(&conn)?;
        }
        Ok(count)
    }
}

fn configure_vault_pragmas(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA mmap_size = 268435456;
        PRAGMA temp_store = MEMORY;
        PRAGMA secure_delete = ON;
        PRAGMA cache_size = -65536;
        PRAGMA foreign_keys = ON;
        "#,
    )
}

/// Open or initialize the companion tacit vault SQLite database.
pub fn open_vault_db<P: AsRef<Path>>(path: P) -> Result<Connection> {
    let conn = Connection::open(path)?;
    configure_vault_pragmas(&conn)?;
    init_vault_schema(&conn)?;
    Ok(conn)
}

/// Initialize the complete relational, graph, and FTS5 schema for the tacit vault.
pub fn init_vault_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        -- Core Session Registry
        CREATE TABLE IF NOT EXISTS vault_sessions (
            session_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            project_id TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            total_messages INTEGER NOT NULL,
            total_turns INTEGER NOT NULL,
            total_cost REAL,
            primary_domain TEXT,
            gestalt_digest TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_v_sessions_ts ON vault_sessions(time_created);
        CREATE INDEX IF NOT EXISTS idx_v_sessions_dom ON vault_sessions(primary_domain);

        -- Cleansed Normalized Turns
        CREATE TABLE IF NOT EXISTS vault_turns (
            turn_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,          -- 'user' | 'assistant' | 'system'
            turn_type TEXT NOT NULL,      -- 9 types: message, decision, breakthrough, question, answer, code_change, error, summary, context
            clean_text TEXT NOT NULL,
            importance REAL NOT NULL,     -- 0.0 to 1.0
            valence REAL DEFAULT 0.0,    -- -1.0 to 1.0
            time_created INTEGER NOT NULL,
            raw_message_id TEXT,
            FOREIGN KEY(session_id) REFERENCES vault_sessions(session_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_v_turns_sess_seq ON vault_turns(session_id, seq);
        CREATE INDEX IF NOT EXISTS idx_v_turns_type ON vault_turns(turn_type);
        CREATE INDEX IF NOT EXISTS idx_v_turns_importance ON vault_turns(importance);

        -- Multi-Resolution Indexable Chunks
        CREATE TABLE IF NOT EXISTS vault_chunks (
            chunk_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tier INTEGER NOT NULL,        -- 0: Turn, 1: Dyad, 2: Episode, 3: Gestalt
            start_seq INTEGER NOT NULL,
            end_seq INTEGER NOT NULL,
            token_count INTEGER NOT NULL,
            content_hash TEXT NOT NULL,   -- SHA256 hex
            chunk_text TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            FOREIGN KEY(session_id) REFERENCES vault_sessions(session_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_v_chunks_sess ON vault_chunks(session_id);
        CREATE INDEX IF NOT EXISTS idx_v_chunks_tier ON vault_chunks(tier);

        -- SQLite FTS5 Full-Text Search Virtual Table
        CREATE VIRTUAL TABLE IF NOT EXISTS vault_fts USING fts5(
            chunk_id UNINDEXED,
            session_id UNINDEXED,
            tier UNINDEXED,
            chunk_text,
            tokenize='unicode61 remove_diacritics 2'
        );

        -- Dense Static Embeddings metadata table
        CREATE TABLE IF NOT EXISTS vault_embeddings (
            chunk_id TEXT PRIMARY KEY,
            model_id TEXT NOT NULL,
            dimension INTEGER NOT NULL,
            embedding BLOB NOT NULL,
            created_at INTEGER NOT NULL,
            FOREIGN KEY(chunk_id) REFERENCES vault_chunks(chunk_id) ON DELETE CASCADE
        );

        -- Associative Graph Nodes
        CREATE TABLE IF NOT EXISTS vault_nodes (
            node_id TEXT PRIMARY KEY,
            node_type TEXT NOT NULL,      -- 'directive' | 'problem' | 'breakthrough' | 'artifact' | 'concept'
            label TEXT NOT NULL,
            summary TEXT NOT NULL,
            session_id TEXT NOT NULL,
            chunk_id TEXT,
            time_created INTEGER NOT NULL,
            metadata TEXT,                -- JSON string
            FOREIGN KEY(session_id) REFERENCES vault_sessions(session_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_v_nodes_type ON vault_nodes(node_type);
        CREATE INDEX IF NOT EXISTS idx_v_nodes_sess ON vault_nodes(session_id);

        -- Associative Graph Edges
        CREATE TABLE IF NOT EXISTS vault_edges (
            edge_id TEXT PRIMARY KEY,
            src_id TEXT NOT NULL,
            dst_id TEXT NOT NULL,
            relation_kind TEXT NOT NULL,  -- 'causal' | 'supersedes' | 'associates'
            weight REAL NOT NULL DEFAULT 1.0,
            sign INTEGER NOT NULL DEFAULT 1,
            cost REAL NOT NULL DEFAULT 0.1,
            trust REAL NOT NULL DEFAULT 1.0,
            rule_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            FOREIGN KEY(src_id) REFERENCES vault_nodes(node_id) ON DELETE CASCADE,
            FOREIGN KEY(dst_id) REFERENCES vault_nodes(node_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_v_edges_src ON vault_edges(src_id);
        CREATE INDEX IF NOT EXISTS idx_v_edges_dst ON vault_edges(dst_id);
        CREATE INDEX IF NOT EXISTS idx_v_edges_kind ON vault_edges(relation_kind);
        "#,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ErrorCode;

    const TEST_ROOT_MATERIAL: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn test_vault_domain_hkdf_labels_and_distinct_deks() {
        assert_eq!(VaultDomain::Codex.hkdf_info(), "wm/vault-dek/v1/codex");
        assert_eq!(
            VaultDomain::CreativeLore.hkdf_info(),
            "wm/vault-dek/v1/creative_lore"
        );
        let codex_dek = VaultDomain::Codex.derive_dek_from_material(TEST_ROOT_MATERIAL);
        let lore_dek = VaultDomain::CreativeLore.derive_dek_from_material(TEST_ROOT_MATERIAL);
        let legacy_dek = derive_vault_dek_from_material(TEST_ROOT_MATERIAL);
        assert_ne!(codex_dek, lore_dek);
        assert_ne!(codex_dek, legacy_dek);
        assert_ne!(lore_dek, legacy_dek);
    }

    #[test]
    fn test_d1_cipher_memory_security_is_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("codex_memsec.db");
        let dek = VaultDomain::Codex.derive_dek_from_material(TEST_ROOT_MATERIAL);
        let conn =
            open_domain_vault_db(&db_path, VaultDomain::Codex, &dek).expect("open codex vault");
        let sec = query_cipher_memory_security(&conn).expect("query cipher_memory_security");
        assert_eq!(sec, 1, "PRAGMA cipher_memory_security must be ON (1)");
        checkpoint_truncate_and_close(conn).expect("checkpoint_truncate_and_close");
    }

    #[test]
    fn test_d1_cross_dek_fails_closed_with_notadb() {
        let dir = tempfile::tempdir().expect("tempdir");
        let codex_path = dir.path().join("codex.db");
        let lore_path = dir.path().join("creative_lore.db");
        let codex_dek = VaultDomain::Codex.derive_dek_from_material(TEST_ROOT_MATERIAL);
        let lore_dek = VaultDomain::CreativeLore.derive_dek_from_material(TEST_ROOT_MATERIAL);

        {
            let c1 = open_domain_vault_db(&codex_path, VaultDomain::Codex, &codex_dek)
                .expect("init codex db");
            checkpoint_truncate_and_close(c1).expect("close codex");
            let c2 = open_domain_vault_db(&lore_path, VaultDomain::CreativeLore, &lore_dek)
                .expect("init lore db");
            checkpoint_truncate_and_close(c2).expect("close lore");
        }

        let err_lore_on_codex =
            open_domain_vault_db(&codex_path, VaultDomain::CreativeLore, &lore_dek)
                .expect_err("CreativeLore DEK must not open Codex DB");
        match err_lore_on_codex {
            rusqlite::Error::SqliteFailure(e, _) => {
                assert_eq!(e.code, ErrorCode::NotADatabase, "expected SQLITE_NOTADB");
            }
            other => panic!("expected SqliteFailure(NotADatabase), got {other:?}"),
        }

        let err_codex_on_lore = open_domain_vault_db(&lore_path, VaultDomain::Codex, &codex_dek)
            .expect_err("Codex DEK must not open CreativeLore DB");
        match err_codex_on_lore {
            rusqlite::Error::SqliteFailure(e, _) => {
                assert_eq!(e.code, ErrorCode::NotADatabase, "expected SQLITE_NOTADB");
            }
            other => panic!("expected SqliteFailure(NotADatabase), got {other:?}"),
        }
    }

    #[test]
    fn test_d1_canary_wal_truncate_zero_plaintext_on_disk_and_pool() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("canary_codex.db");
        let dek = VaultDomain::Codex.derive_dek_from_material(TEST_ROOT_MATERIAL);
        let canary = "CANARY_W2_D1_ZERO_PLAINTEXT_RESIDUE_9F8E7D6C";

        let pool = DomainVaultPool::new();
        {
            let h1 = pool
                .get_or_open(&db_path, VaultDomain::Codex, &dek)
                .expect("pool open");
            let h2 = pool
                .get_or_open(&db_path, VaultDomain::Codex, &dek)
                .expect("pool reuse");
            assert!(
                Arc::ptr_eq(&h1, &h2),
                "pool must reuse singleton connection"
            );

            let conn = h1.lock().expect("lock conn");
            conn.execute(
                "INSERT INTO vault_sessions (session_id, title, time_created, time_updated, total_messages, total_turns)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params!["s_canary", canary, 1000, 1000, 1, 1],
            )
            .expect("insert canary session");
        }

        let purged = pool.purge_domain(VaultDomain::Codex).expect("purge domain");
        assert_eq!(purged, 1);

        // Verify 0 plaintext canary bytes in .db, -wal, and -shm files
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{}", db_path.display(), suffix));
            if p.exists() {
                let bytes = std::fs::read(&p).expect("read db/sidecar file");
                assert!(
                    !contains_subslice(&bytes, canary.as_bytes()),
                    "plaintext canary leaked into {}",
                    p.display()
                );
            }
        }
    }
}
